use crate::decode::AuditReport;
use crate::format::{BandGeometry, ErrorKind, Fault, Rect, Stage};
use crate::meter::Limits;

use super::{capacity_fault, validate_depth, Raster, SampleRows};

/// Bit mask over the sample bits of a raster of the archive depth. Bit `b` is
/// set exactly when sample bit `b` (weight `1 << b`) was reconstructed from a
/// plane that passed every independent check. A clear bit means the value is
/// unknown: it must never be read as a verified zero.
pub type KnownBitMask = u8;

/// Concise alias for [`KnownBitMask`].
pub type BitMask = KnownBitMask;

/// One pixel's delivered value together with the mask of bits that were
/// independently verified. Unknown bits of [`PixelEvidence::sample`] carry the
/// canvas fill policy (zero by default), not evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelEvidence {
    pub sample: u8,
    pub known: KnownBitMask,
}

impl PixelEvidence {
    pub const fn is_bit_known(self, bit: u8) -> bool {
        self.known & (1u8 << bit) != 0
    }

    /// The value formed only from verified bits; unknown bits read as zero.
    pub const fn known_value(self) -> u8 {
        self.sample & self.known
    }
}

pub trait RasterSink {
    fn verified(&mut self, band: BandGeometry, rect: Rect, samples: &[u8]) -> Result<(), Fault>;

    fn rejected(&mut self, band: BandGeometry, rect: Rect, fault: &Fault) -> Result<(), Fault>;

    /// Delivers a region whose sample bits carry per-plane verification
    /// evidence. `known_bits` is constant for the whole region (every plane is
    /// rebuilt and validated over all of its band rows before it contributes):
    /// bit `b` set means that plane's bit is verified for every pixel in
    /// `rect`. `faults` lists the non-fatal verification failures behind any
    /// missing bits.
    ///
    /// The default implementation preserves the v1 sink contract: a region whose
    /// mask covers every depth bit is published as fully [`RasterSink::verified`],
    /// while a partial region is reported through [`RasterSink::rejected`] so
    /// third-party sinks keep their old semantics. Sinks that understand
    /// bit-level recovery override this method.
    fn verified_partial(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        samples: &[u8],
        known_bits: KnownBitMask,
        depth: u8,
        faults: &[Fault],
    ) -> Result<(), Fault> {
        let full_mask = validate_depth(depth)?;
        if known_bits == full_mask {
            self.verified(band, rect, samples)
        } else {
            let fault = faults.first().cloned().unwrap_or_else(|| {
                Fault::new(
                    ErrorKind::IncompleteRaster,
                    Stage::Assemble,
                    "band delivered only its independently verified bit planes",
                )
                .in_band(band.ordinal)
            });
            self.rejected(band, rect, &fault)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowCoverage {
    Unknown,
    Verified(u32),
    /// The row was delivered from a salvageable band but only the bit planes in
    /// `known` (a mask over sample bits) are independently verified.
    Partial { band: u32, known: KnownBitMask },
    Rejected(u32),
}

impl RowCoverage {
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Verified(_))
    }

    /// True when every sample bit of the row was delivered and verified.
    pub const fn is_complete(self, depth: u8) -> bool {
        match self {
            Self::Verified(_) => true,
            Self::Partial { known, .. } => known == ((1u16 << depth) - 1) as u8,
            Self::Unknown | Self::Rejected(_) => false,
        }
    }

    pub const fn band(self) -> Option<u32> {
        match self {
            Self::Unknown => None,
            Self::Verified(band) | Self::Rejected(band) | Self::Partial { band, .. } => Some(band),
        }
    }

    /// The row-wide known-bit mask, when the row was delivered at all.
    pub const fn known_mask(self) -> Option<KnownBitMask> {
        match self {
            Self::Unknown | Self::Rejected(_) => None,
            Self::Verified(_) => None,
            Self::Partial { known, .. } => Some(known),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Canvas {
    window: Rect,
    depth: u8,
    fill: u8,
    pixels: Vec<u8>,
    /// One known-bit mask per pixel, in the same row-major order as [`Canvas::pixels`].
    /// A zero mask means no sample bit was independently verified for that pixel.
    known: Vec<KnownBitMask>,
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
        let mut known = Vec::new();
        known.try_reserve_exact(count).map_err(|_| capacity_fault::<KnownBitMask>(Stage::Assemble, count))?;
        known.resize(count, 0);
        let rows = window.height() as usize;
        let mut coverage = Vec::new();
        coverage.try_reserve_exact(rows).map_err(|_| capacity_fault::<RowCoverage>(Stage::Assemble, rows))?;
        coverage.resize(rows, RowCoverage::Unknown);
        Ok(Self { window, depth, fill, pixels, known, coverage })
    }

    pub fn window(&self) -> Rect {
        self.window
    }

    pub fn depth(&self) -> u8 {
        self.depth
    }

    pub fn fill(&self) -> u8 {
        self.fill
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Per-pixel known-bit masks in row-major window order. Each byte is a mask
    /// over sample bits: bit `b` set means that bit was independently verified.
    pub fn known_bits(&self) -> &[KnownBitMask] {
        &self.known
    }

    /// Short alias for [`Canvas::known_bits`].
    pub fn known(&self) -> &[KnownBitMask] {
        &self.known
    }

    /// Alias for [`Canvas::known_bits`], emphasizing the per-pixel mask array.
    pub fn known_masks(&self) -> &[KnownBitMask] {
        &self.known
    }

    /// Alias for [`Canvas::known_bits`] as a per-pixel bit-coverage map.
    pub fn bit_coverage(&self) -> &[KnownBitMask] {
        &self.known
    }

    pub fn coverage(&self) -> &[RowCoverage] {
        &self.coverage
    }

    pub fn coverage_at(&self, y: u32) -> Option<RowCoverage> {
        let offset = y.checked_sub(self.window.y())?;
        self.coverage.get(offset as usize).copied()
    }

    /// Known-bit mask for the pixel at absolute coordinates `(x, y)`, or
    /// `None` when the coordinates are outside the canvas window.
    pub fn known_mask(&self, x: u32, y: u32) -> Option<KnownBitMask> {
        let offset = self.window.sample_offset(x, y)?;
        self.known.get(offset).copied()
    }

    /// Alias for [`Canvas::known_mask`].
    pub fn known_bit_mask(&self, x: u32, y: u32) -> Option<KnownBitMask> {
        self.known_mask(x, y)
    }

    /// Whether sample bit `bit` at `(x, y)` was independently verified.
    pub fn is_bit_known(&self, x: u32, y: u32, bit: u8) -> Option<bool> {
        Some(self.known_mask(x, y)? & (1u8 << bit) != 0)
    }

    /// Full per-pixel evidence (assembled sample plus known-bit mask).
    pub fn evidence(&self, x: u32, y: u32) -> Option<PixelEvidence> {
        let offset = self.window.sample_offset(x, y)?;
        Some(PixelEvidence { sample: self.pixels.get(offset).copied()?, known: self.known.get(offset).copied()? })
    }

    /// Known-bit mask slice for the window-relative row `row` (0-based).
    pub fn known_mask_row(&self, row: u32) -> Option<&[KnownBitMask]> {
        let width = self.window.width() as usize;
        let start = row as usize * width;
        self.known.get(start..start + width)
    }

    /// The assembled sample at `(x, y)` when its row was delivered (fully or
    /// partially). For a partially recovered pixel the unknown bits follow the
    /// canvas fill policy and must be interpreted through [`Canvas::known_mask`].
    /// Returns `None` for rows that were never delivered or were rejected.
    pub fn sample(&self, x: u32, y: u32) -> Option<u8> {
        match self.coverage_at(y)? {
            RowCoverage::Unknown | RowCoverage::Rejected(_) => return None,
            RowCoverage::Verified(_) | RowCoverage::Partial { .. } => {}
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

    /// Rows delivered with at least one unverified bit plane.
    pub fn partial_rows(&self) -> usize {
        self.coverage.iter().filter(|entry| matches!(entry, RowCoverage::Partial { .. })).count()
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
        let pixel_range = rows.start * width..rows.end * width;
        self.pixels[pixel_range.clone()].copy_from_slice(samples);
        // A plain verified delivery certifies every bit of every pixel.
        self.known[pixel_range].fill(max_sample);
        self.coverage[rows].fill(RowCoverage::Verified(band.ordinal));
        Ok(())
    }

    fn verified_partial(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        samples: &[u8],
        known_bits: KnownBitMask,
        depth: u8,
        _faults: &[Fault],
    ) -> Result<(), Fault> {
        let rows = self.pending(band, rect)?;
        let width = self.window.width() as usize;
        if depth != self.depth {
            return Err(Fault::new(ErrorKind::Dimensions, Stage::Assemble, "delivery depth disagrees with canvas depth")
                .in_band(band.ordinal));
        }
        let max_sample = validate_depth(depth)?;
        if known_bits & max_sample != known_bits {
            return Err(Fault::new(ErrorKind::PlaneIdentity, Stage::Assemble, "known-bit mask contains bits outside the sample depth")
                .in_band(band.ordinal));
        }
        if samples.len() != rows.len() * width {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Assemble, "published sample count disagrees with window")
                .in_band(band.ordinal));
        }
        if samples.iter().any(|&sample| sample > max_sample) {
            return Err(Fault::new(ErrorKind::PixelRange, Stage::Assemble, "published sample exceeds depth")
                .in_band(band.ordinal));
        }
        // Unknown bits are not evidence: keep only verified bits from the
        // delivery and let the caller's fill value occupy the missing bits so
        // the published byte is deterministic while the mask stays truthful.
        let fill_unknown = self.fill & (max_sample ^ known_bits);
        let base = rows.start * width;
        for (index, &sample) in samples.iter().enumerate() {
            self.pixels[base + index] = (sample & known_bits) | fill_unknown;
            self.known[base + index] = known_bits;
        }
        let coverage = if known_bits == max_sample {
            RowCoverage::Verified(band.ordinal)
        } else {
            RowCoverage::Partial { band: band.ordinal, known: known_bits }
        };
        self.coverage[rows].fill(coverage);
        Ok(())
    }

    fn rejected(&mut self, band: BandGeometry, rect: Rect, _fault: &Fault) -> Result<(), Fault> {
        let rows = self.pending(band, rect)?;
        self.coverage[rows].fill(RowCoverage::Rejected(band.ordinal));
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

impl Recovered {
    /// Per-pixel known-bit masks for the recovered window (see [`Canvas::known_bits`]).
    pub fn known_bits(&self) -> &[KnownBitMask] {
        self.image.known_bits()
    }

    /// Known-bit mask of the pixel at absolute coordinates `(x, y)`.
    pub fn known_mask(&self, x: u32, y: u32) -> Option<KnownBitMask> {
        self.image.known_mask(x, y)
    }
}
