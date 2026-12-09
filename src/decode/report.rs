use std::io::Write;

use crate::format::{BandGeometry, Codec, Entry, ErrorKind, Fault, Geometry, Rect};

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
    depth: u8,
    /// Union of the bit weights of every plane that passed all verification.
    known_bits: u8,
    planes: [Option<PlaneReport>; 8],
    /// Non-fatal faults isolated while recovering this band: the outer band
    /// checksum mismatch (if any), table/layout ambiguity and failed planes.
    faults: Vec<Fault>,
}

impl BandReport {
    pub(super) fn new(entry: Entry, depth: u8) -> Self {
        Self {
            entry,
            depth,
            known_bits: 0,
            planes: [None; 8],
            faults: Vec::new(),
        }
    }

    pub(super) fn record_plane(&mut self, plane: PlaneReport) {
        self.known_bits |= 1u8 << plane.bit;
        self.planes[usize::from(plane.bit)] = Some(plane);
    }

    pub(super) fn record_fault(&mut self, fault: Fault) {
        self.faults.push(fault);
    }

    /// Sample depth declared by the band prefix.
    pub fn depth(&self) -> u8 {
        self.depth
    }

    /// Bit mask of sample bits delivered from independently verified planes.
    /// Bit `b` set means plane `b` verified for every row of the band.
    pub fn known_mask(&self) -> u8 {
        self.known_bits
    }

    /// True when every depth plane was recovered without any isolated fault.
    pub fn is_complete(&self) -> bool {
        self.faults.is_empty()
            && (0..self.depth).all(|bit| self.planes[usize::from(bit)].is_some())
    }

    /// All non-fatal verification faults encountered while recovering the band,
    /// in encounter order. Each failed plane fault carries its plane index.
    pub fn faults(&self) -> impl Iterator<Item = &Fault> {
        self.faults.iter()
    }

    /// Faults attributable to a single bit plane (checksum, syntax, padding…).
    pub fn plane_faults(&self) -> impl Iterator<Item = &Fault> {
        self.faults.iter().filter(|fault| fault.plane.is_some())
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
            Self::Verified(report) => report.faults().next(),
            Self::Rejected { fault, .. } => Some(fault),
        }
    }

    /// The band report for an event that delivered (possibly partially) verified
    /// intersections. A `Verified` event may still carry isolated plane faults
    /// and a [`BandReport::known_mask`] narrower than the full depth mask.
    pub fn report(&self) -> Option<&BandReport> {
        match self {
            Self::Verified(report) => Some(report),
            Self::Rejected { .. } => None,
        }
    }

    /// Non-fatal faults isolated inside a delivered (partially recovered) band.
    pub fn recovered_faults(&self) -> &[Fault] {
        match self {
            Self::Verified(report) => &report.faults,
            Self::Rejected { .. } => &[],
        }
    }

    /// True when the event delivered at least one independently verified bit
    /// plane but not the complete band.
    pub fn is_partial(&self) -> bool {
        matches!(self, Self::Verified(report) if !report.is_complete())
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

    /// Bands that could not contribute any attributable intersection.
    pub fn rejected(&self) -> usize {
        self.events.iter().filter(|event| matches!(event, BandEvent::Rejected { .. })).count()
    }

    /// Bands that contributed salvaged bits while one or more verification units
    /// failed (the middle band of a three-band crop with one dead plane).
    pub fn partial(&self) -> usize {
        self.events.iter().filter(|event| event.is_partial()).count()
    }

    /// Bands that delivered at least some verified intersections.
    pub fn delivered(&self) -> usize {
        self.events.iter().filter(|event| event.report().is_some()).count()
    }

    /// True when every selected band was fully verified with no isolated fault.
    pub fn is_clean(&self) -> bool {
        self.events.iter().all(|event| event.fault().is_none())
    }

    /// Clean in the strong sense that no band was rejected AND no delivered
    /// band carried an isolated plane/checksum fault.
    pub fn is_fully_clean(&self) -> bool {
        self.is_clean()
    }

    pub fn faults(&self) -> impl Iterator<Item = &Fault> {
        self.events.iter().filter_map(BandEvent::fault)
    }

    /// Every fault recorded anywhere in the audit, including the per-plane
    /// faults isolated inside partially recovered bands.
    pub fn all_faults(&self) -> impl Iterator<Item = &Fault> {
        self.events.iter().flat_map(|event| match event {
            BandEvent::Verified(report) => report.faults().collect::<Vec<_>>(),
            BandEvent::Rejected { fault, .. } => vec![fault],
        })
    }

    pub fn faults_of_kind(&self, kind: ErrorKind) -> impl Iterator<Item = &Fault> {
        self.faults().filter(move |fault| fault.kind == kind)
    }

    pub fn write_report(&self, mut writer: impl Write, include_planes: bool) -> std::io::Result<()> {
        writeln!(
            writer,
            "size={}x{} depth={} band_rows={} window={} verified={} partial={} rejected={}",
            self.geometry.width(),
            self.geometry.height(),
            self.geometry.depth(),
            self.geometry.band_rows(),
            self.window,
            self.verified(),
            self.partial(),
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
    let complete = report.is_complete();
    let status = if complete { "verified" } else { "partial" };
    writeln!(
        writer,
        "band={} rows={}..{} {} offset={} bytes={} known_bits=0x{:02x}/0x{:02x}",
        band.ordinal,
        band.y,
        band.end(),
        status,
        report.entry.offset,
        report.entry.length,
        report.known_mask(),
        ((1u16 << report.depth()) - 1) as u8,
    )?;
    for fault in report.faults() {
        writeln!(writer, "band={} recovered-fault {}", band.ordinal, fault)?;
    }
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
