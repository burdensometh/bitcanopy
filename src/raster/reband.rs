use std::io::{Seek, Write};
use std::marker::PhantomData;

use crate::decode::{Archive, AuditReport};
use crate::encode::{EncodeOptions, EncodeReport, LayoutOrder, RowEncoder};
use crate::format::{BandGeometry, ErrorKind, Fault, Geometry, Rect, Stage};
use crate::meter::Limits;

use super::{capacity_fault, validate_depth, RasterSink, RecoveryPolicy};

/// High-water marks of the two pixel staging areas used while re-banding.
///
/// `source_peak` measures the largest verified band intersection handed out by
/// the decoder; `output_peak` measures the rows buffered inside the
/// [`RowEncoder`] waiting for the next output band boundary. Neither grows with
/// the total image height: each is bounded by one source or output band.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepackStaging {
    pub source_peak: u64,
    pub output_peak: u64,
    pub verified_rows: u32,
    pub filled_rows: u32,
}

/// Result of a streaming re-band: the encode report plus the staging record.
#[derive(Debug)]
pub struct StreamRepackReport {
    pub encoded: EncodeReport,
    pub audit: AuditReport,
    pub staging: RepackStaging,
}

struct CoverageSidecar<M> {
    writer: M,
    valid: Vec<u8>,
    invalid: Vec<u8>,
}

/// No-op writer used while no coverage sidecar is attached.
#[derive(Debug)]
pub struct NoCoverage;

impl Write for NoCoverage {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// [`RasterSink`] that turns ascending source-band events into output bands.
///
/// Verified rows are pushed straight into a [`RowEncoder`]; rejected rows are
/// either refused outright (`RequireComplete`, so no archive is ever
/// published) or replaced by a constant fill row (`FillHoles`). The sink only
/// ever holds one source intersection and one partially assembled output band.
///
/// The type parameter `M` is [`NoCoverage`] until
/// [`RepackSink::with_coverage`] attaches a P5 coverage sidecar.
pub struct RepackSink<'a, W, M = NoCoverage> {
    encoder: RowEncoder<'a, W>,
    window: Rect,
    width: usize,
    max_sample: u8,
    policy: RecoveryPolicy,
    fill_row: Vec<u8>,
    coverage: Option<CoverageSidecar<M>>,
    next_row: u32,
    staging: RepackStaging,
    failed: bool,
    marker: PhantomData<&'a ()>,
}

impl<'a, W: Write + Seek> RepackSink<'a, W, NoCoverage> {
    pub fn new(
        destination: &'a mut W,
        window: Rect,
        depth: u8,
        fill: u8,
        policy: RecoveryPolicy,
        options: EncodeOptions,
        limits: Limits,
    ) -> Result<Self, Fault> {
        if options.band_order != LayoutOrder::Forward {
            return Err(Fault::new(
                ErrorKind::InvalidRaster,
                Stage::Encode,
                "streaming re-band requires forward band order",
            ));
        }
        let max_sample = validate_depth(depth)?;
        if fill > max_sample {
            return Err(Fault::new(
                ErrorKind::PixelRange,
                Stage::Assemble,
                "fill sample exceeds archive depth",
            ));
        }
        limits.check_output(window.pixels())?;
        let width = window.width() as usize;
        let mut fill_row = Vec::new();
        fill_row
            .try_reserve_exact(width)
            .map_err(|_| capacity_fault::<u8>(Stage::Assemble, width))?;
        fill_row.resize(width, fill);
        let encoder =
            RowEncoder::new(destination, window.width(), window.height(), depth, options)?;
        Ok(Self {
            encoder,
            window,
            width,
            max_sample,
            policy,
            fill_row,
            coverage: None,
            next_row: window.y(),
            staging: RepackStaging::default(),
            failed: false,
            marker: PhantomData,
        })
    }
}

impl<'a, W: Write + Seek, M> RepackSink<'a, W, M> {
    /// Attach a P5 coverage sidecar: one row of ones per verified source row,
    /// zeros for rows replaced by the fill value.
    pub fn with_coverage<N: Write>(self, mut mask: N) -> Result<RepackSink<'a, W, N>, Fault> {
        let width = self.width;
        write!(mask, "P5\n{} {}\n1\n", self.window.width(), self.window.height())
            .map_err(|error| Fault::io(Stage::Output, error))?;
        let mut valid = Vec::new();
        valid
            .try_reserve_exact(width)
            .map_err(|_| capacity_fault::<u8>(Stage::Output, width))?;
        valid.resize(width, 1);
        let mut invalid = Vec::new();
        invalid
            .try_reserve_exact(width)
            .map_err(|_| capacity_fault::<u8>(Stage::Output, width))?;
        invalid.resize(width, 0);
        Ok(RepackSink {
            encoder: self.encoder,
            window: self.window,
            width: self.width,
            max_sample: self.max_sample,
            policy: self.policy,
            fill_row: self.fill_row,
            coverage: Some(CoverageSidecar { writer: mask, valid, invalid }),
            next_row: self.next_row,
            staging: self.staging,
            failed: self.failed,
            marker: PhantomData,
        })
    }

    pub fn geometry(&self) -> Geometry {
        self.encoder.geometry()
    }

    pub fn staging(&self) -> RepackStaging {
        self.staging
    }

    /// Consume the sink and return the coverage writer, if one was attached.
    pub fn into_coverage(mut self) -> Option<M> {
        self.coverage.take().map(|sidecar| sidecar.writer)
    }

    fn position(&self, band: BandGeometry, region: Rect) -> Result<(), Fault> {
        if self.failed {
            return Err(Fault::new(
                ErrorKind::IncompleteRaster,
                Stage::Output,
                "cannot resume re-band after an earlier failure",
            )
            .in_band(band.ordinal)
            .in_row(self.next_row));
        }
        if self.next_row != region.y() || band.intersect(self.window) != Some(region) {
            return Err(Fault::new(
                ErrorKind::Bounds,
                Stage::Output,
                "events must cover the requested rows in ascending order",
            )
            .in_band(band.ordinal)
            .in_row(self.next_row));
        }
        Ok(())
    }

    fn note_output_peak(&mut self) {
        let peak = self.encoder.pending_bytes() as u64;
        self.staging.output_peak = self.staging.output_peak.max(peak);
    }
}

impl<'a, W: Write + Seek, M: Write> RepackSink<'a, W, M> {
    pub fn finish(mut self) -> Result<EncodeReport, Fault> {
        if self.failed || self.next_row != self.window.bottom() {
            return Err(Fault::new(
                ErrorKind::IncompleteRaster,
                Stage::Output,
                "re-band did not receive every row of the window",
            )
            .in_row(self.next_row));
        }
        let report = self.encoder.finish()?;
        if let Some(sidecar) = self.coverage.as_mut() {
            sidecar
                .writer
                .flush()
                .map_err(|error| Fault::io(Stage::Output, error))?;
        }
        Ok(report)
    }

    fn mark_coverage(&mut self, rows: u32, verified: bool) -> Result<(), Fault> {
        if let Some(sidecar) = self.coverage.as_mut() {
            let row = if verified { &sidecar.valid } else { &sidecar.invalid };
            for _ in 0..rows {
                sidecar
                    .writer
                    .write_all(row)
                    .map_err(|error| Fault::io(Stage::Output, error))?;
            }
        }
        Ok(())
    }
}

impl<W: Write + Seek, M: Write> RasterSink for RepackSink<'_, W, M> {
    fn verified(&mut self, band: BandGeometry, rect: Rect, samples: &[u8]) -> Result<(), Fault> {
        self.position(band, rect)?;
        if samples.len() as u64 != rect.pixels() {
            self.failed = true;
            return Err(Fault::new(
                ErrorKind::InvalidRaster,
                Stage::Assemble,
                "verified sample count disagrees with the band intersection",
            )
            .in_band(band.ordinal));
        }
        if let Some(offset) = samples.iter().position(|&sample| sample > self.max_sample) {
            self.failed = true;
            return Err(Fault::new(
                ErrorKind::PixelRange,
                Stage::Assemble,
                "verified sample exceeds image depth",
            )
            .in_band(band.ordinal)
            .in_row(self.next_row + (offset / self.width) as u32));
        }
        self.staging.source_peak = self.staging.source_peak.max(samples.len() as u64);
        for row in samples.chunks_exact(self.width) {
            self.encoder.push(row).map_err(|fault| {
                self.failed = true;
                fault
            })?;
            self.staging.verified_rows += 1;
            self.next_row += 1;
            self.note_output_peak();
        }
        self.mark_coverage(rect.height(), true)?;
        Ok(())
    }

    fn rejected(&mut self, band: BandGeometry, rect: Rect, fault: &Fault) -> Result<(), Fault> {
        self.position(band, rect)?;
        if self.policy == RecoveryPolicy::RequireComplete {
            self.failed = true;
            return Err(fault.clone());
        }
        for _ in 0..rect.height() {
            self.encoder.push(&self.fill_row).map_err(|error| {
                self.failed = true;
                error
            })?;
            self.staging.filled_rows += 1;
            self.next_row += 1;
            self.note_output_peak();
        }
        self.mark_coverage(rect.height(), false)?;
        Ok(())
    }
}

/// Re-band an archive in one streaming pass, never holding the whole image.
///
/// Rows are read through [`Archive::visit_window`] in ascending logical order
/// and written through a [`RepackSink`]. With [`RecoveryPolicy::RequireComplete`]
/// the first rejected band ends the operation with an error and the
/// destination stays unpublished; with [`RecoveryPolicy::FillHoles`] only the
/// rows covered by rejected bands are replaced by the fill value.
pub fn reband_streaming<R: std::io::Read + Seek, W: Write + Seek>(
    archive: &mut Archive<R>,
    window: Rect,
    destination: &mut W,
    fill: u8,
    policy: RecoveryPolicy,
    options: EncodeOptions,
) -> Result<StreamRepackReport, Fault> {
    archive.geometry().validate_rect(window)?;
    let mut sink = RepackSink::new(
        destination,
        window,
        archive.geometry().depth(),
        fill,
        policy,
        options,
        archive.limits(),
    )?;
    let audit = archive.visit_window(window, &mut sink)?;
    let staging = sink.staging();
    let encoded = sink.finish()?;
    Ok(StreamRepackReport { encoded, audit, staging })
}
