use std::io::{BufRead, Write};

use crate::format::{BandGeometry, ErrorKind, Fault, Geometry, Rect, Stage};
use crate::meter::Limits;

use super::{
    capacity_fault, CoverageLog, CoverageRun, PgmReader, RasterSink,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceExtent {
    Window,
    FullRaster,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleMismatch {
    pub x: u32,
    pub y: u32,
    pub band: u32,
    pub expected: u8,
    pub actual: u8,
}

#[derive(Debug)]
pub struct CompareReport {
    pub window: Rect,
    pub compared: u64,
    pub different: u64,
    pub unavailable: u64,
    /// Pixels delivered through a partially recovered band (some bits unknown).
    pub partial: u64,
    pub details: Vec<SampleMismatch>,
    coverage: CoverageLog,
}

impl CompareReport {
    pub fn exact(&self) -> bool {
        self.different == 0
            && self.unavailable == 0
            && self.partial == 0
            && self.compared == self.window.pixels()
    }

    pub fn matches_where_available(&self) -> bool {
        self.different == 0
    }

    pub fn coverage(&self) -> &[CoverageRun] {
        self.coverage.runs()
    }

    pub fn write_report(&self, mut writer: impl Write) -> std::io::Result<()> {
        writeln!(
            writer,
            "window={} compared={} mismatches={} unavailable_samples={} partial_samples={} shown_mismatches={}",
            self.window, self.compared, self.different, self.unavailable, self.partial, self.details.len()
        )?;
        for sample in &self.details {
            writeln!(
                writer,
                "mismatch x={} y={} band={} expected={} actual={}",
                sample.x, sample.y, sample.band, sample.expected, sample.actual,
            )?;
        }
        self.coverage.write_report(&mut writer)
    }
}

pub struct CompareSink<R> {
    original: PgmReader<R>,
    reference: ReferenceExtent,
    window: Rect,
    scratch: Vec<u8>,
    next_reference: u32,
    next_output: u32,
    max_details: usize,
    report: CompareReport,
}

impl<R: BufRead> CompareSink<R> {
    pub fn open(
        reference: R,
        geometry: Geometry,
        window: Rect,
        max_details: usize,
        limits: Limits,
    ) -> Result<Self, Fault> {
        geometry.validate_rect(window)?;
        limits.check_output(window.pixels())?;
        let original = PgmReader::open(reference)?;
        let heading = original.header();
        let reference = if heading.width == window.width() && heading.height == window.height() {
            ReferenceExtent::Window
        } else if heading.width == geometry.width() && heading.height == geometry.height() {
            ReferenceExtent::FullRaster
        } else {
            return Err(Fault::new(
                ErrorKind::Dimensions,
                Stage::SourceRaster,
                "reference dimensions must match the requested window or the complete archive",
            ));
        };
        if heading.depth() != geometry.depth() {
            return Err(Fault::new(ErrorKind::Dimensions, Stage::SourceRaster, "reference depth differs from archive depth"));
        }
        let width = heading.width as usize;
        let cache_requested = width as u64;
        if cache_requested > limits.max_stage_bytes {
            return Err(Fault::limit("comparison-row-bytes", cache_requested, limits.max_stage_bytes));
        }
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(width).map_err(|_| capacity_fault::<u8>(Stage::SourceRaster, width))?;
        scratch.resize(width, 0);
        let count = max_details.min(window.pixels() as usize);
        let mut details = Vec::new();
        details.try_reserve_exact(count).map_err(|_| capacity_fault::<SampleMismatch>(Stage::Assemble, count))?;
        Ok(Self {
            original,
            reference,
            window,
            scratch,
            next_reference: 0,
            next_output: window.y(),
            max_details: count,
            report: CompareReport {
                window,
                compared: 0,
                different: 0,
                unavailable: 0,
                partial: 0,
                details,
                coverage: CoverageLog::new(window),
            },
        })
    }

    pub fn extent(&self) -> ReferenceExtent {
        self.reference
    }

    pub fn finish(mut self) -> Result<CompareReport, Fault> {
        if self.next_output != self.window.bottom() || !self.report.coverage.is_complete() {
            return Err(Fault::new(ErrorKind::IncompleteRaster, Stage::Assemble, "comparison did not receive the full window")
                .in_row(self.next_output));
        }
        let rows = self.original.header().height;
        while self.next_reference < rows {
            self.read_next()?;
        }
        self.original.finish()?;
        Ok(self.report)
    }

    fn read_next(&mut self) -> Result<(), Fault> {
        if !self.original.next_row(&mut self.scratch)? {
            return Err(Fault::new(ErrorKind::IncompleteRaster, Stage::SourceRaster, "reference did not provide required row")
                .in_row(self.next_reference));
        }
        self.next_reference += 1;
        Ok(())
    }

    fn align(&mut self, window_y: u32) -> Result<(), Fault> {
        let source_y = match self.reference {
            ReferenceExtent::Window => window_y - self.window.y(),
            ReferenceExtent::FullRaster => window_y,
        };
        while self.next_reference <= source_y {
            self.read_next()?;
        }
        Ok(())
    }

    fn check_region(&self, band: BandGeometry, rect: Rect) -> Result<(), Fault> {
        if rect.y() == self.next_output && band.intersect(self.window) == Some(rect) {
            return Ok(());
        }
        Err(Fault::new(ErrorKind::Bounds, Stage::Assemble, "comparison received an out-of-order or misaligned band")
            .in_band(band.ordinal)
            .in_row(self.next_output))
    }

    fn compare_row(&mut self, y: u32, band: u32, row: &[u8]) -> Result<(), Fault> {
        self.compare_masked_row(y, band, row, u8::MAX)
    }

    /// Compares one delivered row against the reference. When `known_mask` is
    /// narrower than the depth mask, only the verified bits are compared; the
    /// unknown bits are ignored rather than counted as differences.
    fn compare_masked_row(
        &mut self,
        y: u32,
        band: u32,
        row: &[u8],
        known_mask: u8,
    ) -> Result<(), Fault> {
        self.align(y)?;
        let left = match self.reference {
            ReferenceExtent::Window => 0,
            ReferenceExtent::FullRaster => self.window.x() as usize,
        };
        let expected = &self.scratch[left..left + row.len()];
        self.report.compared += row.len() as u64;
        for (index, (&actual, &expected)) in row.iter().zip(expected).enumerate() {
            let actual_known = actual & known_mask;
            let expected_known = expected & known_mask;
            if actual_known == expected_known {
                continue;
            }
            self.report.different += 1;
            if self.report.details.len() < self.max_details {
                self.report.details.push(SampleMismatch {
                    x: self.window.x() + index as u32,
                    y,
                    band,
                    expected: expected_known,
                    actual: actual_known,
                });
            }
        }
        Ok(())
    }
}

impl<R: BufRead> RasterSink for CompareSink<R> {
    fn verified(&mut self, band: BandGeometry, rect: Rect, samples: &[u8]) -> Result<(), Fault> {
        self.check_region(band, rect)?;
        if samples.len() as u64 != rect.pixels() {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Assemble, "sample region length is incorrect")
                .in_band(band.ordinal));
        }
        for (offset, row) in samples.chunks_exact(rect.width() as usize).enumerate() {
            self.compare_row(rect.y() + offset as u32, band.ordinal, row)?;
        }
        self.report.coverage.verified(band, rect, samples)?;
        self.next_output = rect.bottom();
        Ok(())
    }

    fn verified_partial(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        samples: &[u8],
        known_bits: u8,
        depth: u8,
        _faults: &[Fault],
    ) -> Result<(), Fault> {
        self.check_region(band, rect)?;
        if samples.len() as u64 != rect.pixels() {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Assemble, "sample region length is incorrect")
                .in_band(band.ordinal));
        }
        let full_mask = crate::raster::validate_depth(depth)?;
        for (offset, row) in samples.chunks_exact(rect.width() as usize).enumerate() {
            self.compare_masked_row(rect.y() + offset as u32, band.ordinal, row, known_bits)?;
        }
        if known_bits != full_mask {
            self.report.partial += rect.pixels();
        }
        // The row was delivered; the coverage log tracks row ordering only.
        self.report.coverage.verified(band, rect, samples)?;
        self.next_output = rect.bottom();
        Ok(())
    }

    fn rejected(&mut self, band: BandGeometry, rect: Rect, fault: &Fault) -> Result<(), Fault> {
        self.check_region(band, rect)?;
        self.align(rect.bottom() - 1)?;
        self.report.coverage.rejected(band, rect, fault)?;
        self.report.unavailable += rect.pixels();
        self.next_output = rect.bottom();
        Ok(())
    }
}
