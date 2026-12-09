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

/// Per-row verification state for a windowed (format 2 anchor) band. The
/// vector is aligned with the requested band intersection rows.
pub(super) struct RowState {
    pub(super) y: u32,
    pub(super) ok: bool,
    pub(super) fault: Option<Fault>,
}

pub(super) struct DecodedBand<'a> {
    pub(super) report: BandReport,
    raster: Option<BandRaster<'a>>,
    outcomes: Option<Vec<RowState>>,
}

impl<'a> DecodedBand<'a> {
    pub(super) fn new_legacy(report: BandReport, raster: Option<BandRaster<'a>>) -> Self {
        Self { report, raster, outcomes: None }
    }

    pub(super) fn new_windowed(
        report: BandReport,
        raster: Option<BandRaster<'a>>,
        outcomes: Vec<RowState>,
    ) -> Self {
        Self { report, raster, outcomes: Some(outcomes) }
    }

    pub(super) fn into_parts(
        self,
    ) -> (BandReport, Option<(Rect, Buffer<'a>)>, Option<Vec<RowState>>) {
        (self.report, self.raster.map(|raster| (raster.zone, raster.data)), self.outcomes)
    }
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
    verify_band_checksum(source, meter, entry)?;
    let plane_table = read_plane_table(source, meter, geometry, entry)?;
    decode_legacy_band(source, meter, geometry, entry, plane_table, region)
}

/// Decode a plane table with the original per-plane full-row path. Shared by
/// version 1 archives and version 2 bands whose planes all use legacy codecs.
pub(super) fn decode_legacy_band<'a, R: Read + Seek>(
    source: &mut Source<R>,
    meter: &'a Meter,
    geometry: Geometry,
    entry: Entry,
    plane_table: [Option<PlaneDescriptor>; 8],
    region: Option<Rect>,
) -> Result<DecodedBand<'a>, Fault> {
    let mut raster = match region {
        Some(zone) => Some(BandRaster::new(meter, zone).map_err(|fault| fault.in_band(entry.band.ordinal))?),
        None => None,
    };
    let mut report = BandReport::new(entry);
    for plane in plane_table.into_iter().flatten() {
        let stats = read_plane(source, meter, geometry, entry, plane, raster.as_mut())?;
        report.record_plane(stats);
    }
    Ok(DecodedBand::new_legacy(report, raster))
}

pub(super) struct BandRaster<'a> {
    zone: Rect,
    data: Buffer<'a>,
}

impl<'a> BandRaster<'a> {
    pub(super) fn new(meter: &'a Meter, zone: Rect) -> Result<Self, Fault> {
        let length = usize::try_from(zone.pixels())
            .map_err(|_| Fault::new(ErrorKind::Overflow, Stage::Assemble, "band intersection exceeds address space"))?;
        let data = meter.buffer(length, BufferKind::Staging, Stage::Assemble)?;
        Ok(Self { zone, data })
    }

    pub(super) fn insert(&mut self, meter: &Meter, y: u32, bit: u8, row: &[u8]) {
        if let Some(start) = self.zone.row_offset(y) {
            let width = self.zone.width() as usize;
            let output = &mut self.data[start..start + width];
            apply_plane_row(output, row, self.zone.x() as usize, bit);
            meter.assemble(width);
        }
    }
}

pub(super) fn verify_band_checksum<R: Read + Seek>(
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

pub(super) fn read_plane_table<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    geometry: Geometry,
    entry: Entry,
) -> Result<[Option<PlaneDescriptor>; 8], Fault> {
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
    for (index, bytes) in descriptions.chunks_exact(PLANE_DESCRIPTOR_BYTES).enumerate() {
        let position = start + (index * PLANE_DESCRIPTOR_BYTES) as u64;
        let descriptor = PlaneDescriptor::parse(bytes.try_into().expect("plane record size"), entry, geometry, position)?;
        let slot = &mut planes[usize::from(descriptor.bit)];
        if slot.is_some() {
            return Err(decorate(Fault::new(ErrorKind::PlaneIdentity, Stage::PlaneDescriptor, "duplicate plane bit"))
                .at(position)
                .in_plane(descriptor.bit));
        }
        *slot = Some(descriptor);
    }
    verify_disjoint(entry, &planes)?;
    Ok(planes)
}

fn verify_disjoint(entry: Entry, planes: &[Option<PlaneDescriptor>; 8]) -> Result<(), Fault> {
    for (index, &left) in planes.iter().enumerate() {
        let Some(left) = left else { continue; };
        for &right in planes[index + 1..].iter().flatten() {
            if u64::from(left.offset) < right.end() && u64::from(right.offset) < left.end() {
                return Err(Fault::new(ErrorKind::PlaneLayout, Stage::PlaneDescriptor, "plane byte ranges overlap")
                    .at(entry.offset + u64::from(left.offset.max(right.offset)))
                    .in_band(entry.band.ordinal)
                    .in_plane(right.bit));
            }
        }
    }
    Ok(())
}

pub(super) fn read_plane<R: Read + Seek>(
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
