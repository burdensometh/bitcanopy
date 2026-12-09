use std::io::Write;

use crate::format::{BandGeometry, Codec, CoverageFault, Entry, ErrorKind, Fault, Geometry, Rect};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneReport {
    pub bit: u8,
    pub codec: Codec,
    pub start: u64,
    pub bytes: u32,
    pub rows: u32,
    pub packets: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BandReport {
    pub entry: Entry,
    planes: [Option<PlaneReport>; 8],
}

impl BandReport {
    pub(super) fn new(entry: Entry) -> Self {
        Self { entry, planes: [None; 8] }
    }

    pub(super) fn record_plane(&mut self, plane: PlaneReport) {
        self.planes[usize::from(plane.bit)] = Some(plane);
    }

    pub fn planes(&self) -> impl Iterator<Item = &PlaneReport> {
        self.planes.iter().flatten()
    }

    pub fn plane(&self, bit: u8) -> Option<&PlaneReport> {
        self.planes.get(usize::from(bit)).and_then(Option::as_ref)
    }

    pub fn payload_bytes(&self) -> u64 {
        self.planes().map(|plane| u64::from(plane.bytes)).sum()
    }

    pub fn packets(&self) -> u64 {
        self.planes().map(|plane| u64::from(plane.packets)).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BandEvent {
    Verified(BandReport),
    Rejected { band: BandGeometry, fault: Fault },
}

impl BandEvent {
    pub fn band(&self) -> BandGeometry {
        match self {
            Self::Verified(report) => report.entry.band,
            Self::Rejected { band, .. } => *band,
        }
    }

    pub fn fault(&self) -> Option<&Fault> {
        match self {
            Self::Verified(_) => None,
            Self::Rejected { fault, .. } => Some(fault),
        }
    }
}

#[derive(Debug)]
pub struct AuditReport {
    pub geometry: Geometry,
    pub window: Rect,
    pub events: Vec<BandEvent>,
    /// Coverage records overlapping the window that could not be validated.
    /// Pixels on those rows stay readable but cannot be confirmed as original.
    pub coverage_faults: Vec<CoverageFault>,
}

impl AuditReport {
    pub fn verified(&self) -> usize {
        self.events.iter().filter(|event| event.fault().is_none()).count()
    }

    pub fn rejected(&self) -> usize {
        self.events.len() - self.verified()
    }

    pub fn is_clean(&self) -> bool {
        self.events.iter().all(|event| event.fault().is_none()) && self.coverage_faults.is_empty()
    }

    pub fn faults(&self) -> impl Iterator<Item = &Fault> {
        self.events.iter().filter_map(BandEvent::fault)
    }

    pub fn faults_of_kind(&self, kind: ErrorKind) -> impl Iterator<Item = &Fault> {
        self.faults().filter(move |fault| fault.kind == kind)
    }

    /// Total rows on which the archive cannot confirm whether bytes are
    /// original samples.
    pub fn unconfirmed_rows(&self) -> u32 {
        self.coverage_faults.iter().map(CoverageFault::rows).sum()
    }

    pub fn write_report(&self, mut writer: impl Write, include_planes: bool) -> std::io::Result<()> {
        writeln!(
            writer,
            "size={}x{} depth={} band_rows={} window={} verified={} rejected={}",
            self.geometry.width(),
            self.geometry.height(),
            self.geometry.depth(),
            self.geometry.band_rows(),
            self.window,
            self.verified(),
            self.rejected(),
        )?;
        for event in &self.events {
            match event {
                BandEvent::Verified(report) => write_verified(&mut writer, report, include_planes)?,
                BandEvent::Rejected { band, fault } => {
                    writeln!(writer, "band={} rows={}..{} rejected {}", band.ordinal, band.y, band.end(), fault)?;
                }
            }
        }
        for fault in &self.coverage_faults {
            writeln!(
                writer,
                "rows={}..{} coverage-unconfirmed {}",
                fault.start, fault.end, fault.fault,
            )?;
        }
        Ok(())
    }
}

fn write_verified(writer: &mut impl Write, report: &BandReport, show_planes: bool) -> std::io::Result<()> {
    let band = report.entry.band;
    writeln!(
        writer,
        "band={} rows={}..{} verified offset={} bytes={}",
        band.ordinal,
        band.y,
        band.end(),
        report.entry.offset,
        report.entry.length,
    )?;
    if show_planes {
        for plane in report.planes() {
            writeln!(
                writer,
                "band={} plane={} codec={} offset={} bytes={} rows={} packets={}",
                band.ordinal, plane.bit, plane.codec.name(), plane.start, plane.bytes, plane.rows, plane.packets,
            )?;
        }
    }
    Ok(())
}
