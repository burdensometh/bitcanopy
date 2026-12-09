use crate::decode::AuditReport;
use crate::format::{BandGeometry, ErrorKind, Fault, Rect, Stage};
use crate::meter::Limits;

use super::{capacity_fault, validate_depth, Raster, SampleRows};

/// One row of a band intersection delivered with row-local verification.
///
/// `samples` is the window-width assembled plane bits for a confirmed row;
/// `None` means the row's dependency records were damaged and the row must be
/// rejected. `fault` carries the first cause for a rejected row.
#[derive(Debug, Clone, Copy)]
pub struct RowDelivery<'a> {
    pub y: u32,
    pub samples: Option<&'a [u8]>,
    pub fault: Option<&'a Fault>,
}

pub trait RasterSink {
    fn verified(&mut self, band: BandGeometry, rect: Rect, samples: &[u8]) -> Result<(), Fault>;

    fn rejected(&mut self, band: BandGeometry, rect: Rect, fault: &Fault) -> Result<(), Fault>;

    /// Deliver a band intersection one row at a time, allowing some rows to
    /// be confirmed while others are rejected by localized record damage.
    ///
    /// The default adapts the uniform cases to [`RasterSink::verified`] and
    /// [`RasterSink::rejected`]; sinks that track per-row coverage override it
    /// to preserve the healthy rows of a partially damaged band.
    fn deliver_rows(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        rows: &[RowDelivery<'_>],
    ) -> Result<(), Fault> {
        if rows.is_empty() {
            return Ok(());
        }
        if rows.iter().all(|row| row.samples.is_some()) {
            let mut samples = Vec::with_capacity(rect.pixels() as usize);
            for row in rows {
                samples.extend_from_slice(row.samples.expect("verified delivery carries samples"));
            }
            self.verified(band, rect, &samples)
        } else if rows.iter().all(|row| row.samples.is_none()) {
            let fault = rows
                .iter()
                .find_map(|row| row.fault)
                .ok_or_else(|| Fault::new(ErrorKind::Bounds, Stage::Assemble, "rejected row delivery lacks a fault"))?;
            self.rejected(band, rect, fault)
        } else {
            Err(Fault::new(
                ErrorKind::Bounds,
                Stage::Assemble,
                "sink does not support row-granular delivery of a partially verified band",
            )
            .in_band(band.ordinal))
        }
    }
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
        Ok(Self { window, depth, fill, pixels, coverage })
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

    pub fn sample(&self, x: u32, y: u32) -> Option<u8> {
        if !self.coverage_at(y)?.is_verified() {
            return None;
        }
        let offset = self.window.sample_offset(x, y)?;
        self.pixels.get(offset).copied()
    }

    pub fn has_holes(&self) -> bool {
        self.coverage.iter().any(|entry| !entry.is_verified())
    }

    pub fn verified_rows(&self) -> usize {
        self.coverage.iter().filter(|entry| entry.is_verified()).count()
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
    fn verified(&mut self, band: BandGeometry, rect: Rect, samples: &[u8]) -> Result<(), Fault> {
        let rows = self.pending(band, rect)?;
        let width = self.window.width() as usize;
        if samples.len() != rows.len() * width {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Assemble, "published sample count disagrees with window")
                .in_band(band.ordinal));
        }
        let max_sample = validate_depth(self.depth)?;
        if samples.iter().any(|&sample| sample > max_sample) {
            return Err(Fault::new(ErrorKind::PixelRange, Stage::Assemble, "published sample exceeds depth")
                .in_band(band.ordinal));
        }
        self.pixels[rows.start * width..rows.end * width].copy_from_slice(samples);
        self.coverage[rows].fill(RowCoverage::Verified(band.ordinal));
        Ok(())
    }

    fn rejected(&mut self, band: BandGeometry, rect: Rect, _fault: &Fault) -> Result<(), Fault> {
        let rows = self.pending(band, rect)?;
        self.coverage[rows].fill(RowCoverage::Rejected(band.ordinal));
        Ok(())
    }

    fn deliver_rows(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        rows: &[RowDelivery<'_>],
    ) -> Result<(), Fault> {
        let range = self.pending(band, rect)?;
        let width = self.window.width() as usize;
        if rows.len() != range.len() {
            return Err(Fault::new(
                ErrorKind::InvalidRaster,
                Stage::Assemble,
                "row delivery count disagrees with the band intersection",
            )
            .in_band(band.ordinal));
        }
        let max_sample = validate_depth(self.depth)?;
        for (index, delivery) in rows.iter().enumerate() {
            let row_index = range.start + index;
            match delivery.samples {
                Some(samples) => {
                    if samples.len() != width {
                        return Err(Fault::new(
                            ErrorKind::InvalidRaster,
                            Stage::Assemble,
                            "delivered row sample count disagrees with window width",
                        )
                        .in_band(band.ordinal)
                        .in_row(delivery.y));
                    }
                    if samples.iter().any(|&sample| sample > max_sample) {
                        return Err(Fault::new(
                            ErrorKind::PixelRange,
                            Stage::Assemble,
                            "published sample exceeds archive depth",
                        )
                        .in_band(band.ordinal)
                        .in_row(delivery.y));
                    }
                    let offset = row_index * width;
                    self.pixels[offset..offset + width].copy_from_slice(samples);
                    self.coverage[row_index] = RowCoverage::Verified(band.ordinal);
                }
                None => {
                    self.coverage[row_index] = RowCoverage::Rejected(band.ordinal);
                }
            }
        }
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
