use std::fmt;
use std::io::Write;

use crate::format::{BandGeometry, ErrorKind, Fault, Rect, Stage};

use super::{RasterSink, RowCoverage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageRun {
    pub start: u32,
    pub end: u32,
    pub status: RowCoverage,
}

impl CoverageRun {
    pub fn rows(self) -> u32 {
        self.end - self.start
    }

    pub fn contains(self, y: u32) -> bool {
        (self.start..self.end).contains(&y)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CoverageTotals {
    pub verified: u32,
    pub unavailable: u32,
    pub pending: u32,
}

impl CoverageTotals {
    pub fn rows(&self) -> u32 {
        self.verified + self.unavailable + self.pending
    }
}

#[derive(Debug, Clone)]
pub struct CoverageLog {
    window: Rect,
    runs: Vec<CoverageRun>,
    cursor: u32,
    totals: CoverageTotals,
}

impl CoverageLog {
    pub fn new(window: Rect) -> Self {
        Self {
            window,
            runs: Vec::new(),
            cursor: window.y(),
            totals: CoverageTotals { pending: window.height(), ..CoverageTotals::default() },
        }
    }

    pub fn window(&self) -> Rect {
        self.window
    }

    pub fn totals(&self) -> &CoverageTotals {
        &self.totals
    }

    pub fn is_complete(&self) -> bool {
        self.cursor == self.window.bottom()
    }

    pub fn runs(&self) -> &[CoverageRun] {
        &self.runs
    }

    pub fn row(&self, y: u32) -> Option<RowCoverage> {
        if y < self.window.y() || y >= self.window.bottom() {
            return None;
        }
        if y >= self.cursor {
            return Some(RowCoverage::Unknown);
        }
        let next = self.runs.partition_point(|region| region.end <= y);
        self.runs.get(next).map(|region| region.status)
    }

    pub fn write_report(&self, mut writer: impl Write) -> std::io::Result<()> {
        writeln!(
            writer,
            "window={} verified_rows={} unavailable_rows={} pending_rows={}",
            self.window, self.totals.verified, self.totals.unavailable, self.totals.pending,
        )?;
        for run in self.runs() {
            writeln!(writer, "{run}")?;
        }
        if self.totals.pending != 0 {
            let run = CoverageRun {
                start: self.cursor,
                end: self.window.bottom(),
                status: RowCoverage::Unknown,
            };
            writeln!(writer, "{run}")?;
        }
        Ok(())
    }

    fn record(&mut self, band: BandGeometry, region: Rect, status: RowCoverage) -> Result<(), Fault> {
        if self.cursor != region.y() || band.intersect(self.window) != Some(region) {
            return Err(Fault::new(ErrorKind::Bounds, Stage::Assemble, "coverage event is outside the next expected range")
                .in_band(band.ordinal)
                .in_row(self.cursor));
        }
        let run = CoverageRun { start: region.y(), end: region.bottom(), status };
        self.runs.try_reserve(1).map_err(|_| {
            Fault::allocation(Stage::Assemble, std::mem::size_of::<CoverageRun>())
        })?;
        self.runs.push(run);
        if status.is_verified() {
            self.totals.verified += run.rows();
        } else {
            self.totals.unavailable += run.rows();
        }
        self.totals.pending -= run.rows();
        self.cursor = run.end;
        Ok(())
    }

    /// Record a single row in ascending order, coalescing adjacent rows with
    /// the same coverage status into one run.
    pub(crate) fn record_row(
        &mut self,
        band: BandGeometry,
        y: u32,
        status: RowCoverage,
    ) -> Result<(), Fault> {
        if self.cursor != y {
            return Err(Fault::new(
                ErrorKind::Bounds,
                Stage::Assemble,
                "row coverage event is outside the next expected row",
            )
            .in_band(band.ordinal)
            .in_row(self.cursor));
        }
        if let Some(last) = self.runs.last_mut() {
            if last.end == y && last.status == status {
                last.end = y + 1;
            } else {
                self.runs.push(CoverageRun { start: y, end: y + 1, status });
            }
        } else {
            self.runs.push(CoverageRun { start: y, end: y + 1, status });
        }
        if status.is_verified() {
            self.totals.verified += 1;
        } else {
            self.totals.unavailable += 1;
        }
        self.totals.pending -= 1;
        self.cursor = y + 1;
        Ok(())
    }
}

impl RasterSink for CoverageLog {
    fn verified(&mut self, band: BandGeometry, rect: Rect, samples: &[u8]) -> Result<(), Fault> {
        if samples.len() as u64 != rect.pixels() {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Assemble, "coverage event has a short sample region")
                .in_band(band.ordinal));
        }
        self.record(band, rect, RowCoverage::Verified(band.ordinal))
    }

    fn rejected(&mut self, band: BandGeometry, rect: Rect, _fault: &Fault) -> Result<(), Fault> {
        self.record(band, rect, RowCoverage::Rejected(band.ordinal))
    }

    fn deliver_rows(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        rows: &[super::RowDelivery<'_>],
    ) -> Result<(), Fault> {
        if rows.len() != rect.height() as usize {
            return Err(Fault::new(
                ErrorKind::InvalidRaster,
                Stage::Assemble,
                "coverage delivery row count disagrees with the intersection",
            )
            .in_band(band.ordinal));
        }
        for row in rows {
            let status = if row.samples.is_some() {
                RowCoverage::Verified(band.ordinal)
            } else {
                RowCoverage::Rejected(band.ordinal)
            };
            self.record_row(band, row.y, status)?;
        }
        Ok(())
    }
}

impl fmt::Display for CoverageRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rows={}..{}", self.start, self.end)?;
        match self.status {
            RowCoverage::Unknown => write!(f, " pending"),
            RowCoverage::Verified(band) => write!(f, " verified band={band}"),
            RowCoverage::Rejected(band) => write!(f, " unavailable band={band}"),
        }
    }
}
