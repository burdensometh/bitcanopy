use std::io::Write;

use crate::format::{BandGeometry, Codec, Entry, ErrorKind, Fault, Geometry, Rect};

/// A single raster row that could not be confirmed by a windowed band decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowFault {
    /// Absolute logical y coordinate of the rejected row.
    pub row: u32,
    /// Plane whose records made the row unconfirmable, when known.
    pub plane: Option<u8>,
    pub fault: Fault,
}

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
    row_failures: Vec<RowFault>,
}

impl BandReport {
    pub(super) fn new(entry: Entry) -> Self {
        Self { entry, planes: [None; 8], row_failures: Vec::new() }
    }

    pub(super) fn record_plane(&mut self, plane: PlaneReport) {
        self.planes[usize::from(plane.bit)] = Some(plane);
    }

    pub(super) fn record_row_failures(&mut self, failures: Vec<RowFault>) {
        self.row_failures.extend(failures);
    }

    /// Row-local rejection events from a windowed (format 2 anchor) band.
    /// Empty for version 1 bands and for fully healthy windowed bands.
    pub fn row_failures(&self) -> &[RowFault] {
        &self.row_failures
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
}

impl AuditReport {
    pub fn verified(&self) -> usize {
        self.events.iter().filter(|event| event.fault().is_none()).count()
    }

    pub fn rejected(&self) -> usize {
        self.events.len() - self.verified()
    }

    pub fn is_clean(&self) -> bool {
        self.events.iter().all(|event| match event {
            BandEvent::Rejected { .. } => false,
            BandEvent::Verified(report) => report.row_failures().is_empty(),
        })
    }

    /// Every band-level fault plus the row-local faults of partially verified
    /// windowed bands, in event (ascending logical band) order.
    pub fn faults(&self) -> impl Iterator<Item = &Fault> {
        self.events.iter().flat_map(|event| match event {
            BandEvent::Rejected { fault, .. } => vec![fault],
            BandEvent::Verified(report) => {
                report.row_failures().iter().map(|row_fault| &row_fault.fault).collect()
            }
        })
    }

    /// Row-local rejection events across all partially verified bands.
    pub fn row_faults(&self) -> impl Iterator<Item = &RowFault> {
        self.events.iter().filter_map(|event| match event {
            BandEvent::Verified(report) => Some(report.row_failures().iter()),
            BandEvent::Rejected { .. } => None,
        }).flatten()
    }

    pub fn faults_of_kind(&self, kind: ErrorKind) -> impl Iterator<Item = &Fault> {
        self.faults().filter(move |fault| fault.kind == kind)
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
    for row_fault in report.row_failures() {
        writeln!(
            writer,
            "band={} row={} plane={} rejected {}",
            band.ordinal,
            row_fault.row,
            row_fault.plane.map(|bit| bit.to_string()).unwrap_or_else(|| "-".to_owned()),
            row_fault.fault,
        )?;
    }
    Ok(())
}
