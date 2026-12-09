use std::io::{Read, Seek};

use crate::directory::Source;
use crate::format::{
    checksum, BandHeader, Checksum, Codec, Entry, ErrorKind, Fault, Geometry, PlaneDescriptor,
    Rect, Stage, BAND_HEADER_BYTES, PLANE_DESCRIPTOR_BYTES,
};
use crate::meter::{Buffer, BufferKind, InputKind, Meter};
use crate::raster::apply_plane_row;

use super::packet::PlaneReader;
use super::report::{BandReport, PlaneReport};

const CHECK_BLOCK: usize = 8192;

pub(super) struct DecodedBand<'a> {
    pub(super) report: BandReport,
    /// Union of the bit weights of the planes that verified independently.
    pub(super) known_bits: u8,
    raster: Option<BandRaster<'a>>,
}

impl<'a> DecodedBand<'a> {
    pub(super) fn into_parts(self) -> (BandReport, Option<(Rect, Buffer<'a>)>, u8) {
        (self.report, self.raster.map(|raster| (raster.zone, raster.data)), self.known_bits)
    }
}

struct PlaneTable {
    planes: [Option<PlaneDescriptor>; 8],
    /// Non-fatal problems attributing individual descriptors (bad bit weight,
    /// duplicate bit, overlapping ranges). Affected planes are omitted.
    faults: Vec<Fault>,
}

pub(super) fn read_band<'a, R: Read + Seek>(
    source: &mut Source<R>,
    meter: &'a Meter,
    geometry: Geometry,
    entry: Entry,
    region: Option<Rect>,
) -> Result<DecodedBand<'a>, Fault> {
    meter.limits().check_band(entry.length)
        .map_err(|fault| fault.in_band(entry.band.ordinal))?;
    let mut report = BandReport::new(entry, geometry.depth());

    // The outer band checksum is a coarse first gate. A mismatch is recorded but
    // does not by itself discard the band: every plane carries its own table
    // checksum, descriptor identity and payload checksum, so planes that still
    // verify independently remain deliverable. A transport failure while
    // reading the extent means the bytes cannot be relied upon at all.
    match verify_band_checksum(source, meter, entry) {
        Ok(()) => {}
        Err(fault) if is_band_unreachable(&fault) => return Err(fault),
        Err(fault) => report.record_fault(fault),
    }

    let table = read_plane_table(source, meter, geometry, entry)?;
    for fault in table.faults {
        report.record_fault(fault);
    }

    let mut raster = match region {
        Some(zone) => Some(BandRaster::new(meter, zone).map_err(|fault| fault.in_band(entry.band.ordinal))?),
        None => None,
    };

    for plane in table.planes.into_iter().flatten() {
        match read_plane(source, meter, geometry, entry, plane, raster.as_mut()) {
            Ok(stats) => report.record_plane(stats),
            // Resource budgets and allocation failures terminate the whole call,
            // matching the decoder's resource-error contract.
            Err(fault) if fault.terminal_for_band() => return Err(fault),
            Err(fault) => {
                // The failed plane may already have published completed rows into
                // the staging canvas; remove every trace of its bit so the
                // delivered samples contain only verified plane bits.
                if let Some(raster) = raster.as_mut() {
                    raster.clear_plane_bit(plane.bit);
                }
                report.record_fault(fault);
            }
        }
    }

    let known_bits = report.known_mask();
    Ok(DecodedBand { report, known_bits, raster })
}

fn is_band_unreachable(fault: &Fault) -> bool {
    matches!(fault.kind, ErrorKind::InputIo | ErrorKind::UnexpectedEnd)
}

struct BandRaster<'a> {
    zone: Rect,
    data: Buffer<'a>,
}

impl<'a> BandRaster<'a> {
    fn new(meter: &'a Meter, zone: Rect) -> Result<Self, Fault> {
        let length = usize::try_from(zone.pixels())
            .map_err(|_| Fault::new(ErrorKind::Overflow, Stage::Assemble, "band intersection exceeds address space"))?;
        let data = meter.buffer(length, BufferKind::Staging, Stage::Assemble)?;
        Ok(Self { zone, data })
    }

    fn insert(&mut self, meter: &Meter, y: u32, bit: u8, row: &[u8]) {
        if let Some(start) = self.zone.row_offset(y) {
            let width = self.zone.width() as usize;
            let output = &mut self.data[start..start + width];
            apply_plane_row(output, row, self.zone.x() as usize, bit);
            meter.assemble(width);
        }
    }

    /// Erases all contributions of one (possibly partially inserted) plane bit.
    /// Bit indices are unique per plane, so no verified plane is affected.
    fn clear_plane_bit(&mut self, bit: u8) {
        let clear = !(1u8 << bit);
        for sample in self.data.iter_mut() {
            *sample &= clear;
        }
    }
}

fn verify_band_checksum<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    entry: Entry,
) -> Result<(), Fault> {
    let mut scratch = [0; CHECK_BLOCK];
    let mut digest = Checksum::new();
    let right = entry.end().expect("catalog bounds verified");
    let mut cursor = entry.offset;
    while cursor < right {
        let amount = (right - cursor).min(scratch.len() as u64) as usize;
        let bytes = &mut scratch[..amount];
        source.read_at(cursor, bytes, meter, InputKind::BandChecksum, Stage::BandChecksum)
            .map_err(|fault| fault.in_band(entry.band.ordinal))?;
        digest.update(bytes);
        cursor += amount as u64;
    }
    if digest.finish() != entry.digest {
        return Err(Fault::new(ErrorKind::Checksum, Stage::BandChecksum, "band payload checksum differs")
            .at(entry.offset)
            .in_band(entry.band.ordinal));
    }
    Ok(())
}

fn read_plane_table<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    geometry: Geometry,
    entry: Entry,
) -> Result<PlaneTable, Fault> {
    let mut prefix = [0; BAND_HEADER_BYTES];
    let decorate = |fault: Fault| fault.in_band(entry.band.ordinal);
    source.read_at(entry.offset, &mut prefix, meter, InputKind::Descriptors, Stage::BandHeader)
        .map_err(decorate)?;
    let band_header = BandHeader::parse(&prefix, entry, geometry)?;
    let start = entry.offset + BAND_HEADER_BYTES as u64;
    let mut descriptions = [0; PLANE_DESCRIPTOR_BYTES * 8];
    let size = usize::from(band_header.planes) * PLANE_DESCRIPTOR_BYTES;
    let descriptions = &mut descriptions[..size];
    source.read_at(start, descriptions, meter, InputKind::Descriptors, Stage::PlaneDescriptor)
        .map_err(decorate)?;
    if checksum(descriptions) != band_header.descriptors_digest {
        return Err(decorate(Fault::new(
            ErrorKind::Checksum,
            Stage::PlaneDescriptor,
            "plane table checksum differs",
        ).at(start)));
    }

    let mut planes = [None; 8];
    let mut faults = Vec::new();
    for (index, bytes) in descriptions.chunks_exact(PLANE_DESCRIPTOR_BYTES).enumerate() {
        let position = start + (index * PLANE_DESCRIPTOR_BYTES) as u64;
        match PlaneDescriptor::parse(bytes.try_into().expect("plane record size"), entry, geometry, position) {
            Ok(descriptor) => {
                let slot = &mut planes[usize::from(descriptor.bit)];
                if slot.is_some() {
                    // Two descriptors claim the same bit weight: the weight is
                    // not attributable to a unique payload, so the whole bit
                    // stays unknown rather than guessing which plane is right.
                    faults.push(decorate(
                        Fault::new(ErrorKind::PlaneIdentity, Stage::PlaneDescriptor, "duplicate plane bit")
                            .at(position)
                            .in_plane(descriptor.bit),
                    ));
                    *slot = None;
                } else {
                    *slot = Some(descriptor);
                }
            }
            Err(fault) => faults.push(fault),
        }
    }

    isolate_overlapping(entry, &mut planes, &mut faults);
    Ok(PlaneTable { planes, faults })
}

/// Payload ranges that overlap make spatial ownership ambiguous for every
/// descriptor involved. Those planes are withheld; disjoint planes survive.
fn isolate_overlapping(entry: Entry, planes: &mut [Option<PlaneDescriptor>; 8], faults: &mut Vec<Fault>) {
    let mut excluded = [false; 8];
    for (index, &left) in planes.iter().enumerate() {
        let Some(left) = left else { continue };
        for (right_index, &right) in planes.iter().enumerate().skip(index + 1) {
            let Some(right) = right else { continue };
            if u64::from(left.offset) < right.end() && u64::from(right.offset) < left.end() {
                excluded[index] = true;
                excluded[right_index] = true;
                let at = entry.offset + u64::from(left.offset.max(right.offset));
                faults.push(
                    Fault::new(ErrorKind::PlaneLayout, Stage::PlaneDescriptor, "plane byte ranges overlap")
                        .at(at)
                        .in_band(entry.band.ordinal)
                        .in_plane(right.bit),
                );
            }
        }
    }
    for (bit, &excluded_plane) in excluded.iter().enumerate() {
        if excluded_plane {
            planes[bit] = None;
        }
    }
}

fn read_plane<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    geometry: Geometry,
    entry: Entry,
    plane: PlaneDescriptor,
    mut target: Option<&mut BandRaster<'_>>,
) -> Result<PlaneReport, Fault> {
    let stride = geometry.stride();
    let context = |fault: Fault| fault.in_band(entry.band.ordinal).in_plane(plane.bit);
    let mut row = meter.buffer(stride, BufferKind::Row, Stage::PlaneRows).map_err(context)?;
    let mut history = if plane.codec == Codec::XorRuns {
        Some(meter.buffer(stride, BufferKind::Row, Stage::PlaneRows).map_err(context)?)
    } else {
        None
    };
    let mut input = PlaneReader::new(source, meter, entry, plane);
    for y in entry.band.y..entry.band.end() {
        input.read_row(&mut row, history.as_deref_mut(), geometry.padding_mask())?;
        if let Some(target) = target.as_deref_mut() {
            target.insert(meter, y, plane.bit, &row);
        }
    }
    input.finish()?;
    Ok(PlaneReport {
        bit: plane.bit,
        codec: plane.codec,
        start: entry.offset + u64::from(plane.offset),
        bytes: plane.length,
        rows: input.rows(),
        packets: input.packets(),
    })
}
