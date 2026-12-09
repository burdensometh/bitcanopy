use std::io::{Read, Seek};

use crate::format::{
    fixed_geometry, parse_wire, slot_identity, variable_geometry, BandGeometry, BandRange, Entry,
    ErrorKind, Fault, Geometry, Header, Rect, SlotEntry, Stage,
    BAND_HEADER_BYTES, DIRECTORY_ENTRY_BYTES, HEADER_BYTES, PLANE_DESCRIPTOR_BYTES,
};
use crate::meter::{InputKind, Meter};

use super::layout::Layout;
use super::{CoverageSummary, DirectorySummary, LayoutGap, PhysicalSpan, Source, WindowPlan};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotStatus {
    Addressable(Entry),
    Unavailable(Fault),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectorySlot {
    pub band: BandGeometry,
    pub directory_offset: u64,
    pub status: SlotStatus,
}

impl DirectorySlot {
    pub fn entry(&self) -> Option<Entry> {
        match &self.status {
            SlotStatus::Addressable(entry) => Some(*entry),
            SlotStatus::Unavailable(_) => None,
        }
    }

    pub fn fault(&self) -> Option<&Fault> {
        match &self.status {
            SlotStatus::Addressable(_) => None,
            SlotStatus::Unavailable(fault) => Some(fault),
        }
    }
}

#[derive(Debug)]
pub struct Catalog {
    header: Header,
    slots: Vec<DirectorySlot>,
    spans: Vec<PhysicalSpan>,
    gaps: Vec<LayoutGap>,
    coverage: CoverageSummary,
    source_length: u64,
}

impl Catalog {
    pub(crate) fn read<R: Read + Seek>(source: &mut Source<R>, meter: &Meter) -> Result<Self, Fault> {
        let mut bytes = [0; HEADER_BYTES];
        source.read_at(0, &mut bytes, meter, InputKind::Header, Stage::Header)?;
        let wire = parse_wire(&bytes)?;
        let source_length = source.len();
        let count = wire.band_count;
        meter.limits().check_directory(count)?;

        // First pass: every slot's spatial identity is read without a checksum so a
        // damaged entry still identifies the row interval it owns.
        let mut raw_slots = Vec::new();
        raw_slots.try_reserve_exact(count as usize).map_err(|_| {
            Fault::allocation(Stage::Directory, count as usize * std::mem::size_of::<RawSlot>())
        })?;
        for ordinal in 0..count {
            raw_slots.push(read_raw_slot(source, meter, ordinal)?);
        }
        let identities: Vec<SlotEntry> = raw_slots.iter().map(|slot| slot.identity).collect();
        let geometry = if wire.variable() {
            variable_geometry(&wire, &identities)?
        } else {
            fixed_geometry(&wire)?
        };
        let header = Header::from_wire(wire, geometry)?;

        // Second pass: validate each slot against the assembled geometry.
        let mut slots = Vec::new();
        slots.try_reserve_exact(count as usize).map_err(|_| {
            Fault::allocation(Stage::Directory, count as usize * std::mem::size_of::<DirectorySlot>())
        })?;
        for raw in raw_slots {
            let band = header.geometry.band(raw.identity.ordinal)
                .expect("geometry covers every directory ordinal");
            slots.push(validate_slot(source, &header, raw, band)?);
        }
        let layout = Layout::from_entries(
            slots.iter().filter_map(DirectorySlot::entry),
            slots.len(),
            header.payload_start(),
            source_length,
        )?;
        let (mut spans, gaps, conflicts, coverage) = layout.into_parts();
        for (ordinal, fault) in conflicts {
            slots[ordinal as usize].status = SlotStatus::Unavailable(fault);
        }
        spans.retain(|span| slots[span.ordinal as usize].entry().is_some());
        Ok(Self { header, slots, spans, gaps, coverage, source_length })
    }

    pub fn geometry(&self) -> &Geometry {
        &self.header.geometry
    }

    pub fn directory_size(&self) -> u64 {
        self.header.directory_size
    }

    pub fn payload_start(&self) -> u64 {
        self.header.payload_start()
    }

    pub fn archive_size(&self) -> u64 {
        self.source_length
    }

    pub fn slots(&self) -> &[DirectorySlot] {
        &self.slots
    }

    pub fn slot(&self, ordinal: u32) -> Option<&DirectorySlot> {
        self.slots.get(ordinal as usize)
    }

    pub fn window(&self, rect: Rect) -> Result<BandRange, Fault> {
        self.header.geometry.bands_for(rect)
    }

    pub fn physical_spans(&self) -> &[PhysicalSpan] {
        &self.spans
    }

    pub fn gaps(&self) -> &[LayoutGap] {
        &self.gaps
    }

    pub fn coverage(&self) -> CoverageSummary {
        self.coverage
    }

    pub fn summary(&self) -> DirectorySummary {
        DirectorySummary::from_catalog(self)
    }

    pub fn plan(&self, window: Rect) -> Result<WindowPlan<'_>, Fault> {
        WindowPlan::new(self, window)
    }

    pub fn owner_at(&self, offset: u64) -> Option<&DirectorySlot> {
        let candidate = self.spans.partition_point(|span| span.offset <= offset).checked_sub(1)?;
        let span = &self.spans[candidate];
        if offset < span.end { self.slot(span.ordinal) } else { None }
    }

    pub fn slots_for_rect(&self, rect: Rect) -> Result<&[DirectorySlot], Fault> {
        let range = self.window(rect)?;
        Ok(&self.slots[range.start as usize..range.end as usize])
    }
}

struct RawSlot {
    identity: SlotEntry,
    position: u64,
    bytes: [u8; DIRECTORY_ENTRY_BYTES],
}

fn read_raw_slot<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    ordinal: u32,
) -> Result<RawSlot, Fault> {
    let position = HEADER_BYTES as u64 + u64::from(ordinal) * DIRECTORY_ENTRY_BYTES as u64;
    let mut bytes = [0; DIRECTORY_ENTRY_BYTES];
    source.read_at(position, &mut bytes, meter, InputKind::Directory, Stage::Directory)?;
    let identity = slot_identity(&bytes, ordinal);
    Ok(RawSlot { identity, position, bytes })
}

fn validate_slot<R: Read + Seek>(
    source: &mut Source<R>,
    header: &Header,
    raw: RawSlot,
    band: BandGeometry,
) -> Result<DirectorySlot, Fault> {
    let result = Entry::parse(&raw.bytes, raw.position, band)
        .and_then(|entry| verify_span(entry, header, source.len(), raw.position));
    let status = match result {
        Ok(entry) => SlotStatus::Addressable(entry),
        Err(fault) if fault.terminal_for_band() => return Err(fault.in_band(band.ordinal)),
        Err(fault) => SlotStatus::Unavailable(fault.in_band(band.ordinal)),
    };
    Ok(DirectorySlot { band, directory_offset: raw.position, status })
}

fn verify_span(entry: Entry, header: &Header, file_length: u64, position: u64) -> Result<Entry, Fault> {
    let complaint = |kind, message| {
        Fault::new(kind, Stage::Directory, message).at(position + 8).in_band(entry.band.ordinal)
    };
    let minimum = BAND_HEADER_BYTES + usize::from(header.geometry.depth()) * (PLANE_DESCRIPTOR_BYTES + 1);
    if entry.offset < header.payload_start() || entry.length < minimum as u64 {
        return Err(complaint(ErrorKind::Bounds, "band overlaps metadata or is shorter than its descriptors"));
    }
    let end = entry.end().ok_or_else(|| complaint(ErrorKind::Overflow, "band offset plus length overflows"))?;
    if end > file_length {
        return Err(complaint(ErrorKind::UnexpectedEnd, "band extends beyond the archive"));
    }
    Ok(entry)
}
