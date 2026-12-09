use crate::format::{ErrorKind, Fault, Geometry, Rect, RowProvenance, Stage};

pub trait SampleRows {
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn depth(&self) -> u8;
    fn row(&self, y: u32) -> Result<&[u8], Fault>;

    /// Provenance of the stored sample bytes on row `y`. Plain in-memory
    /// rasters are original data, so the default is `Known`. A `Canvas` built
    /// from a partially unavailable archive overrides this per row.
    fn provenance(&self, _y: u32) -> RowProvenance {
        RowProvenance::Known
    }

    fn geometry(&self, band_rows: u16) -> Result<Geometry, Fault> {
        Geometry::new(self.width(), self.height(), self.depth(), band_rows)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Raster {
    geometry: Geometry,
    pixels: Vec<u8>,
}

impl Raster {
    pub fn new(width: u32, height: u32, depth: u8, pixels: Vec<u8>) -> Result<Self, Fault> {
        let geometry = Geometry::new(width, height, depth, 1)?;
        if pixels.len() as u64 != geometry.pixels() {
            return Err(Fault::new(
                ErrorKind::InvalidRaster,
                Stage::SourceRaster,
                format!("received {} samples for {}x{} raster", pixels.len(), width, height),
            ));
        }
        for (position, &sample) in pixels.iter().enumerate() {
            if sample > geometry.sample_mask() {
                return Err(Fault::new(
                    ErrorKind::PixelRange,
                    Stage::SourceRaster,
                    format!("sample at x={} exceeds depth {}", position % width as usize, depth),
                ).in_row((position / width as usize) as u32));
            }
        }
        Ok(Self { geometry, pixels })
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn into_pixels(self) -> Vec<u8> {
        self.pixels
    }

    pub fn pixel(&self, x: u32, y: u32) -> Option<u8> {
        let offset = self.geometry.full_rect().sample_offset(x, y)?;
        self.pixels.get(offset).copied()
    }

    pub fn view(&self, window: Rect) -> Result<RasterView<'_, Self>, Fault> {
        RasterView::new(self, window)
    }
}

impl SampleRows for Raster {
    fn width(&self) -> u32 {
        self.geometry.width()
    }

    fn height(&self) -> u32 {
        self.geometry.height()
    }

    fn depth(&self) -> u8 {
        self.geometry.depth()
    }

    fn row(&self, y: u32) -> Result<&[u8], Fault> {
        let Some(offset) = self.geometry.full_rect().row_offset(y) else {
            return Err(Fault::new(ErrorKind::Bounds, Stage::SourceRaster, "row is outside the raster").in_row(y));
        };
        Ok(&self.pixels[offset..offset + self.width() as usize])
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RasterView<'a, S> {
    source: &'a S,
    window: Rect,
}

impl<'a, S: SampleRows> RasterView<'a, S> {
    pub fn new(source: &'a S, window: Rect) -> Result<Self, Fault> {
        source.geometry(1)?.validate_rect(window)?;
        Ok(Self { source, window })
    }

    pub fn window(&self) -> Rect {
        self.window
    }

    pub fn source(&self) -> &'a S {
        self.source
    }
}

impl<S: SampleRows> SampleRows for RasterView<'_, S> {
    fn width(&self) -> u32 {
        self.window.width()
    }

    fn height(&self) -> u32 {
        self.window.height()
    }

    fn depth(&self) -> u8 {
        self.source.depth()
    }

    fn row(&self, y: u32) -> Result<&[u8], Fault> {
        if y >= self.height() {
            return Err(Fault::new(ErrorKind::Bounds, Stage::SourceRaster, "view row is outside the window").in_row(y));
        }
        let row = self.source.row(self.window.y() + y)?;
        row.get(self.window.x() as usize..self.window.right() as usize).ok_or_else(|| {
            Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, "source provided a short row").in_row(y)
        })
    }

    fn provenance(&self, y: u32) -> RowProvenance {
        self.source.provenance(self.window.y() + y)
    }
}

pub(crate) fn validate_depth(depth: u8) -> Result<u8, Fault> {
    if !(1..=8).contains(&depth) {
        return Err(Fault::new(ErrorKind::Dimensions, Stage::SourceRaster, "sample depth must be between 1 and 8"));
    }
    Ok(((1u16 << depth) - 1) as u8)
}

pub(crate) fn capacity_fault<T>(stage: Stage, count: usize) -> Fault {
    Fault::allocation(stage, count.saturating_mul(std::mem::size_of::<T>()))
}
