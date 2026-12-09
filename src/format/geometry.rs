use super::{ErrorKind, Fault, Stage};

pub const MAX_AXIS: u32 = 65_535;
pub const MAX_BAND_ROWS: u16 = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Geometry {
    width: u32,
    height: u32,
    depth: u8,
    /// Nominal band height for a fixed-height layout, or zero for a variable layout.
    band_rows: u16,
    /// Per-band row counts in ordinal order; absent when the layout is fixed height.
    band_heights: Option<Vec<u16>>,
}

impl Geometry {
    pub fn new(width: u32, height: u32, depth: u8, band_rows: u16) -> Result<Self, Fault> {
        validate_axes(width, height, depth)?;
        if !(1..=MAX_BAND_ROWS).contains(&band_rows) {
            return Err(Fault::new(
                ErrorKind::Dimensions,
                Stage::Header,
                "band height must be between 1 and 1024",
            ));
        }
        Ok(Self { width, height, depth, band_rows, band_heights: None })
    }

    /// Build a variable-height layout. Every band owns between 1 and 1024 rows and the
    /// supplied heights must partition the full raster height without gaps or overlap.
    pub fn from_heights(width: u32, height: u32, depth: u8, heights: &[u16]) -> Result<Self, Fault> {
        validate_axes(width, height, depth)?;
        if heights.is_empty() {
            return Err(Fault::new(
                ErrorKind::Dimensions,
                Stage::Header,
                "variable layout requires at least one band",
            ));
        }
        let mut total: u32 = 0;
        for (ordinal, rows) in heights.iter().copied().enumerate() {
            if !(1..=MAX_BAND_ROWS).contains(&rows) {
                return Err(Fault::new(
                    ErrorKind::Dimensions,
                    Stage::Header,
                    format!("band {ordinal} height must be between 1 and 1024"),
                ));
            }
            total = total.checked_add(u32::from(rows)).ok_or_else(|| {
                Fault::new(ErrorKind::Overflow, Stage::Header, "band heights overflow the address space")
            })?;
        }
        if total != height {
            return Err(Fault::new(
                ErrorKind::Dimensions,
                Stage::Header,
                format!("band heights cover {total} rows but the raster is {height} rows tall"),
            ));
        }
        u32::try_from(heights.len()).map_err(|_| {
            Fault::new(ErrorKind::Overflow, Stage::Header, "the band count exceeds the address space")
        })?;
        Ok(Self {
            width,
            height,
            depth,
            band_rows: 0,
            band_heights: Some(heights.to_vec()),
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn depth(&self) -> u8 {
        self.depth
    }

    /// Nominal rows per band. Zero identifies a variable-height layout; use
    /// [`Geometry::variable`] and [`Geometry::band_height`] for those.
    pub fn band_rows(&self) -> u16 {
        self.band_rows
    }

    pub fn variable(&self) -> bool {
        self.band_heights.is_some()
    }

    pub fn band_height(&self, ordinal: u32) -> Option<u16> {
        match &self.band_heights {
            Some(heights) => heights.get(ordinal as usize).copied(),
            None if ordinal < self.band_count() => {
                let y = ordinal * u32::from(self.band_rows);
                Some((self.height - y).min(u32::from(self.band_rows)) as u16)
            }
            None => None,
        }
    }

    pub fn band_heights(&self) -> Option<Vec<u16>> {
        self.band_heights.clone()
    }

    pub fn band_count(&self) -> u32 {
        match &self.band_heights {
            Some(heights) => heights.len() as u32,
            None => self.height.div_ceil(u32::from(self.band_rows)),
        }
    }

    pub fn stride(&self) -> usize {
        self.width.div_ceil(8) as usize
    }

    pub fn sample_mask(&self) -> u8 {
        sample_mask(self.depth)
    }

    pub fn padding_mask(&self) -> u8 {
        let bits = self.width % 8;
        if bits == 0 { 0 } else { (1u8 << (8 - bits)) - 1 }
    }

    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    pub fn full_rect(&self) -> Rect {
        Rect { x: 0, y: 0, width: self.width, height: self.height }
    }

    pub fn band(&self, ordinal: u32) -> Option<BandGeometry> {
        if ordinal >= self.band_count() {
            return None;
        }
        match &self.band_heights {
            Some(heights) => {
                let y = heights[..ordinal as usize].iter().map(|rows| u32::from(*rows)).sum();
                Some(BandGeometry { ordinal, y, rows: heights[ordinal as usize] })
            }
            None => {
                let y = ordinal * u32::from(self.band_rows);
                let rows = (self.height - y).min(u32::from(self.band_rows));
                Some(BandGeometry { ordinal, y, rows: rows as u16 })
            }
        }
    }

    pub fn bands_for(&self, rect: Rect) -> Result<BandRange, Fault> {
        self.validate_rect(rect)?;
        let start = self.band_owning(rect.y)?;
        let end = self.band_owning(rect.bottom() - 1)? + 1;
        Ok(BandRange { start, end })
    }

    /// Ordinal of the band whose vertical extent contains logical row `y`.
    fn band_owning(&self, y: u32) -> Result<u32, Fault> {
        match &self.band_heights {
            Some(heights) => {
                let mut cursor = 0u32;
                for (ordinal, rows) in heights.iter().enumerate() {
                    let next = cursor + u32::from(*rows);
                    if y < next {
                        return Ok(ordinal as u32);
                    }
                    cursor = next;
                }
                Err(Fault::new(
                    ErrorKind::Bounds,
                    Stage::Assemble,
                    format!("row {y} is outside the declared band extents"),
                ))
            }
            None => Ok(y / u32::from(self.band_rows)),
        }
    }

    pub fn validate_rect(&self, rect: Rect) -> Result<(), Fault> {
        if rect.right() > self.width || rect.bottom() > self.height {
            return Err(Fault::new(
                ErrorKind::Bounds,
                Stage::Assemble,
                format!("window {rect} is outside {}x{}", self.width, self.height),
            ));
        }
        Ok(())
    }
}

fn validate_axes(width: u32, height: u32, depth: u8) -> Result<(), Fault> {
    if !(1..=MAX_AXIS).contains(&width) || !(1..=MAX_AXIS).contains(&height) {
        return Err(Fault::new(
            ErrorKind::Dimensions,
            Stage::Header,
            "width and height must be between 1 and 65535",
        ));
    }
    if !(1..=8).contains(&depth) {
        return Err(Fault::new(
            ErrorKind::Dimensions,
            Stage::Header,
            "sample depth must be between 1 and 8",
        ));
    }
    Ok(())
}

pub(crate) fn sample_mask(depth: u8) -> u8 {
    ((1u16 << depth) - 1) as u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BandGeometry {
    pub ordinal: u32,
    pub y: u32,
    pub rows: u16,
}

impl BandGeometry {
    pub fn end(self) -> u32 {
        self.y + u32::from(self.rows)
    }

    pub fn intersect(self, rect: Rect) -> Option<Rect> {
        let top = self.y.max(rect.y);
        let bottom = self.end().min(rect.bottom());
        if top >= bottom {
            return None;
        }
        Some(Rect { x: rect.x, y: top, width: rect.width, height: bottom - top })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BandRange {
    pub start: u32,
    pub end: u32,
}

impl BandRange {
    pub fn contains(self, ordinal: u32) -> bool {
        (self.start..self.end).contains(&ordinal)
    }

    pub fn len(self) -> usize {
        (self.end - self.start) as usize
    }

    pub fn is_empty(self) -> bool {
        self.start == self.end
    }
}

impl IntoIterator for BandRange {
    type Item = u32;
    type IntoIter = std::ops::Range<u32>;

    fn into_iter(self) -> Self::IntoIter {
        self.start..self.end
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Rect {
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Result<Self, Fault> {
        if width == 0 || height == 0 || x.checked_add(width).is_none() || y.checked_add(height).is_none() {
            return Err(Fault::new(
                ErrorKind::Dimensions,
                Stage::Assemble,
                "window must have positive, representable dimensions",
            ));
        }
        Ok(Self { x, y, width, height })
    }

    pub const fn x(self) -> u32 {
        self.x
    }

    pub const fn y(self) -> u32 {
        self.y
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub fn right(self) -> u32 {
        self.x + self.width
    }

    pub fn bottom(self) -> u32 {
        self.y + self.height
    }

    pub fn contains(self, x: u32, y: u32) -> bool {
        (self.x..self.right()).contains(&x) && (self.y..self.bottom()).contains(&y)
    }

    pub fn contains_rect(self, other: Rect) -> bool {
        self.contains(other.x, other.y) && self.right() >= other.right() && self.bottom() >= other.bottom()
    }

    pub fn pixels(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    pub fn row_offset(self, y: u32) -> Option<usize> {
        if !(self.y..self.bottom()).contains(&y) {
            return None;
        }
        usize::try_from(u64::from(y - self.y) * u64::from(self.width)).ok()
    }

    pub fn sample_offset(self, x: u32, y: u32) -> Option<usize> {
        if !self.contains(x, y) {
            return None;
        }
        self.row_offset(y)?.checked_add((x - self.x) as usize)
    }
}

impl std::fmt::Display for Rect {
    fn fmt(&self, format: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(format, "{},{}+{}x{}", self.x, self.y, self.width, self.height)
    }
}
