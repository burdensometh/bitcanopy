use crate::decode::AuditReport;
use crate::format::{BandGeometry, ErrorKind, Fault, Rect, RowProvenance, Stage};
use crate::meter::Limits;

use super::{capacity_fault, validate_depth, Raster, SampleRows};

pub trait RasterSink {
    /// A band whose pixels and integrity passed. `samples` covers `rect`;
    /// `provenance` has one entry for each row of `rect` and says whether the
    /// corresponding stored bytes are original samples.
    fn verified(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        samples: &[u8],
        provenance: &[RowProvenance],
    ) -> Result<(), Fault>;

    /// A band that could not be verified. All rows in `rect` are unavailable
    /// and their decoded bytes must not be treated as original samples.
    fn rejected(&mut self, band: BandGeometry, rect: Rect, fault: &Fault) -> Result<(), Fault>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowCoverage {
    Unknown,
    Verified(u32),
    Rejected(u32),
}

impl RowCoverage {
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Verified(_))
    }

    pub const fn band(self) -> Option<u32> {
        match self {
            Self::Unknown => None,
            Self::Verified(band) | Self::Rejected(band) => Some(band),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Canvas {
    window: Rect,
    depth: u8,
    fill: u8,
    pixels: Vec<u8>,
    coverage: Vec<RowCoverage>,
    provenance: Vec<RowProvenance>,
}

impl Canvas {
    pub fn new(window: Rect, depth: u8, fill: u8, limits: Limits) -> Result<Self, Fault> {
        let mask = validate_depth(depth)?;
        if fill > mask {
            return Err(Fault::new(ErrorKind::PixelRange, Stage::Assemble, "fill sample exceeds archive depth"));
        }
        limits.check_output(window.pixels())?;
        let count = usize::try_from(window.pixels()).map_err(|_| {
            Fault::new(ErrorKind::Overflow, Stage::Assemble, "window exceeds address space")
        })?;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(count).map_err(|_| capacity_fault::<u8>(Stage::Assemble, count))?;
        pixels.resize(count, fill);
        let rows = window.height() as usize;
        let mut coverage = Vec::new();
        coverage.try_reserve_exact(rows).map_err(|_| capacity_fault::<RowCoverage>(Stage::Assemble, rows))?;
        coverage.resize(rows, RowCoverage::Unknown);
        let mut provenance = Vec::new();
        provenance.try_reserve_exact(rows).map_err(|_| capacity_fault::<RowProvenance>(Stage::Assemble, rows))?;
        provenance.resize(rows, RowProvenance::Unknown);
        Ok(Self { window, depth, fill, pixels, coverage, provenance })
    }

    pub fn window(&self) -> Rect {
        self.window
    }

    pub fn fill(&self) -> u8 {
        self.fill
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn coverage(&self) -> &[RowCoverage] {
        &self.coverage
    }

    pub fn coverage_at(&self, y: u32) -> Option<RowCoverage> {
        let offset = y.checked_sub(self.window.y())?;
        self.coverage.get(offset as usize).copied()
    }

    /// Provenance recorded for window row `y` (zero-based within the canvas).
    pub fn provenance_at(&self, y: u32) -> Option<RowProvenance> {
        let offset = y.checked_sub(self.window.y())?;
        self.provenance.get(offset as usize).copied()
    }

    pub fn provenance(&self) -> &[RowProvenance] {
        &self.provenance
    }

    /// Pixel value only when the row is verified *and* its bytes are saved
    /// original samples. Placeholders and unconfirmed rows yield `None`.
    pub fn sample(&self, x: u32, y: u32) -> Option<u8> {
        if !self.coverage_at(y)?.is_verified() {
            return None;
        }
        if !self.provenance_at(y)?.is_known() {
            return None;
        }
        let offset = self.window.sample_offset(x, y)?;
        self.pixels.get(offset).copied()
    }

    /// The row's sample bytes are trustworthy original values.
    pub fn is_original_row(&self, y: u32) -> bool {
        self.coverage_at(y).is_some_and(RowCoverage::is_verified)
            && self.provenance_at(y).is_some_and(RowProvenance::is_known)
    }

    pub fn has_holes(&self) -> bool {
        self.coverage.iter().any(|entry| !entry.is_verified())
    }

    pub fn verified_rows(&self) -> usize {
        self.coverage.iter().filter(|entry| entry.is_verified()).count()
    }

    pub fn unknown_rows(&self) -> usize {
        self.provenance.iter().filter(|state| !state.is_known()).count()
    }

    pub fn into_raster(self, policy: RecoveryPolicy) -> Result<Raster, Fault> {
        if policy == RecoveryPolicy::RequireComplete {
            self.require_complete()?;
        }
        Raster::new(self.window.width(), self.window.height(), self.depth, self.pixels)
    }

    pub fn require_complete(&self) -> Result<(), Fault> {
        if let Some((index, entry)) = self.coverage.iter().enumerate().find(|(_, entry)| !entry.is_verified()) {
            let fault = Fault::new(ErrorKind::IncompleteRaster, Stage::Assemble, "window contains an unverified row")
                .in_row(self.window.y() + index as u32);
            return Err(match entry.band() {
                Some(band) => fault.in_band(band),
                None => fault,
            });
        }
        Ok(())
    }

    /// Every row is verified and its bytes are original samples. This is the
    /// condition for reusing the canvas as a faithful sample source.
    pub fn require_original(&self) -> Result<(), Fault> {
        self.require_complete()?;
        if let Some((index, _)) = self.provenance.iter().enumerate().find(|(_, state)| !state.is_known()) {
            return Err(Fault::new(
                ErrorKind::Coverage,
                Stage::Assemble,
                "window contains a row whose samples are not original",
            )
            .in_row(self.window.y() + index as u32));
        }
        Ok(())
    }

    fn pending(&self, band: BandGeometry, rect: Rect) -> Result<std::ops::Range<usize>, Fault> {
        let error = |detail| Fault::new(ErrorKind::Bounds, Stage::Assemble, detail).in_band(band.ordinal);
        if band.intersect(self.window) != Some(rect) {
            return Err(error("band publication is not the full intersection with the destination window"));
        }
        let start = (rect.y() - self.window.y()) as usize;
        let end = start + rect.height() as usize;
        if self.coverage[start..end].iter().any(|coverage| *coverage != RowCoverage::Unknown) {
            return Err(error("destination rows have already been resolved"));
        }
        Ok(start..end)
    }
}

impl RasterSink for Canvas {
    fn verified(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        samples: &[u8],
        provenance: &[RowProvenance],
    ) -> Result<(), Fault> {
        let rows = self.pending(band, rect)?;
        let width = self.window.width() as usize;
        if samples.len() != rows.len() * width {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Assemble, "published sample count disagrees with window")
                .in_band(band.ordinal));
        }
        if provenance.len() != rows.len() {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Assemble, "published provenance count disagrees with window")
                .in_band(band.ordinal));
        }
        let max_sample = validate_depth(self.depth)?;
        if samples.iter().any(|&sample| sample > max_sample) {
            return Err(Fault::new(ErrorKind::PixelRange, Stage::Assemble, "published sample exceeds depth")
                .in_band(band.ordinal));
        }
        self.pixels[rows.start * width..rows.end * width].copy_from_slice(samples);
        self.provenance[rows.clone()].copy_from_slice(provenance);
        self.coverage[rows].fill(RowCoverage::Verified(band.ordinal));
        Ok(())
    }

    fn rejected(&mut self, band: BandGeometry, rect: Rect, _fault: &Fault) -> Result<(), Fault> {
        let rows = self.pending(band, rect)?;
        self.coverage[rows.clone()].fill(RowCoverage::Rejected(band.ordinal));
        self.provenance[rows].fill(RowProvenance::Unknown);
        Ok(())
    }
}

impl SampleRows for Canvas {
    fn width(&self) -> u32 {
        self.window.width()
    }

    fn height(&self) -> u32 {
        self.window.height()
    }

    fn depth(&self) -> u8 {
        self.depth
    }

    fn row(&self, y: u32) -> Result<&[u8], Fault> {
        if y >= self.window.height() {
            return Err(Fault::new(ErrorKind::Bounds, Stage::Assemble, "row lies outside destination window").in_row(y));
        }
        let width = self.window.width() as usize;
        let offset = y as usize * width;
        Ok(&self.pixels[offset..offset + width])
    }

    fn provenance(&self, y: u32) -> RowProvenance {
        self.provenance.get(y as usize).copied().unwrap_or(RowProvenance::Unknown)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryPolicy {
    RequireComplete,
    FillHoles,
}

#[derive(Debug)]
pub struct Recovered {
    pub image: Canvas,
    pub audit: AuditReport,
}
