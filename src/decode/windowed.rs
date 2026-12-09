use std::io::{Read, Seek};

use crate::directory::Source;
use crate::format::{
    Checksum, Codec, Entry, ErrorKind, Fault, Geometry, PlaneDescriptor, Rect, Stage,
};
use crate::meter::{BufferKind, InputKind, Meter};

use super::band::{
    decode_legacy_band, read_plane, read_plane_table, verify_band_checksum, BandRaster,
    DecodedBand, RowState,
};
use super::report::{BandReport, PlaneReport, RowFault};

/// Decode a format version 2 band.
///
/// A band without [`Codec::XorAnchor`] planes follows the original validation
/// and full-row path exactly (whole-band checksum preflight included). A band
/// containing anchor planes skips the whole-band gate and instead decodes the
/// bounded dependency neighborhood of the requested region; every anchor record
/// carries its own CRC so damage outside the neighborhood is never read and
/// damage inside the dependency cone only rejects the rows that depend on it.
pub(super) fn read_band_v2<'a, R: Read + Seek>(
    source: &mut Source<R>,
    meter: &'a Meter,
    geometry: Geometry,
    entry: Entry,
    region: Option<Rect>,
) -> Result<DecodedBand<'a>, Fault> {
    meter
        .limits()
        .check_band(entry.length)
        .map_err(|fault| fault.in_band(entry.band.ordinal))?;
    let plane_table = read_plane_table(source, meter, geometry, entry)?;
    let has_anchor = plane_table.iter().flatten().any(|plane| plane.codec == Codec::XorAnchor);
    if !has_anchor {
        verify_band_checksum(source, meter, entry)?;
        return decode_legacy_band(source, meter, geometry, entry, plane_table, region);
    }

    let mut raster = match region {
        Some(zone) => Some(
            BandRaster::new(meter, zone).map_err(|fault| fault.in_band(entry.band.ordinal))?,
        ),
        None => None,
    };
    let zone_height = region.map(|rect| rect.height() as usize).unwrap_or(0);
    let mut states: Vec<RowState> = (0..zone_height)
        .map(|index| RowState {
            y: region.expect("a region backs the state vector").y() + index as u32,
            ok: true,
            fault: None,
        })
        .collect();
    let mut failures = Vec::new();
    let mut report = BandReport::new(entry);
    for plane in plane_table.into_iter().flatten() {
        if plane.codec == Codec::XorAnchor {
            let stats = read_anchor_plane(
                source,
                meter,
                geometry,
                entry,
                plane,
                region,
                raster.as_mut(),
                Some(&mut states),
                &mut failures,
            )?;
            report.record_plane(stats);
        } else {
            let stats = read_plane(source, meter, geometry, entry, plane, raster.as_mut())?;
            report.record_plane(stats);
        }
    }
    report.record_row_failures(failures);
    Ok(DecodedBand::new_windowed(report, raster, states))
}

struct AnchorRecord {
    /// Total on-wire length including the two length bytes and four CRC bytes.
    total: u64,
    /// The length-prefixed packet stream body (without the u16 length field).
    body: Vec<u8>,
    /// Local validation result for this record's framing and checksum.
    verdict: Result<(), Fault>,
}

fn fetch_anchor_record<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    position: u64,
    plane_end: u64,
    stride: usize,
) -> Result<AnchorRecord, Fault> {
    let mut length_bytes = [0u8; 2];
    source.read_at(
        position,
        &mut length_bytes,
        meter,
        InputKind::PlanePayload,
        Stage::PlaneRows,
    )?;
    let body_len = u16::from_le_bytes(length_bytes) as u64;
    let frame_end = position.checked_add(2 + body_len + 4);
    if body_len == 0 || body_len > stride as u64 * 2 || frame_end.is_none_or(|end| end > plane_end) {
        let fault = Fault::new(
            ErrorKind::RowPacket,
            Stage::PlaneRows,
            "anchor row record has an impossible frame length",
        )
        .at(position);
        return Ok(AnchorRecord { total: 0, body: Vec::new(), verdict: Err(fault) });
    }
    let frame_end = frame_end.expect("bounds checked");
    let body_start = position + 2;
    let mut body = vec![0u8; body_len as usize];
    source.read_at(body_start, &mut body, meter, InputKind::PlanePayload, Stage::PlaneRows)?;
    let crc_position = body_start + body_len;
    let mut crc_bytes = [0u8; 4];
    source.read_at(
        crc_position,
        &mut crc_bytes,
        meter,
        InputKind::PlanePayload,
        Stage::PlaneRows,
    )?;
    let expected_crc = u32::from_le_bytes(crc_bytes);
    let mut digest = Checksum::new();
    digest.update(&length_bytes);
    digest.update(&body);
    let verdict = if digest.finish() == expected_crc {
        Ok(())
    } else {
        Err(Fault::new(
            ErrorKind::Checksum,
            Stage::PlaneRows,
            "anchor row record checksum differs",
        )
        .at(position))
    };
    Ok(AnchorRecord { total: frame_end - position, body, verdict })
}

/// Parse one record's packet stream into a rebuilt stride row. Packet budget
/// failures propagate (they are resource limits); syntax failures are returned
/// as row-local faults.
fn decode_record_stream(
    stream: &[u8],
    row: &mut [u8],
    meter: &Meter,
    mut context: impl FnMut(Fault) -> Fault,
) -> Result<u32, Fault> {
    let mut cursor = 0usize;
    let mut packets = 0u32;
    let mut position = 0usize;
    while position < stream.len() {
        let control = stream[position];
        position += 1;
        meter.packet().map_err(&mut context)?;
        packets = packets.saturating_add(1);
        let count = usize::from(control & 0x7f) + 1;
        let output_end = cursor + count;
        if output_end > row.len() {
            return Err(context(Fault::new(
                ErrorKind::RowPacket,
                Stage::PlaneRows,
                "packet crosses the packed row boundary",
            )));
        }
        let group = &mut row[cursor..output_end];
        if control & 0x80 != 0 {
            if position + count > stream.len() {
                return Err(context(Fault::new(
                    ErrorKind::RowPacket,
                    Stage::PlaneRows,
                    "literal packet is truncated",
                )));
            }
            group.copy_from_slice(&stream[position..position + count]);
            position += count;
        } else {
            group.fill(0);
        }
        cursor = output_end;
    }
    if cursor != row.len() {
        return Err(context(Fault::new(
            ErrorKind::RowPacket,
            Stage::PlaneRows,
            "row packets do not cover the declared stride",
        )));
    }
    Ok(packets)
}

#[allow(clippy::too_many_arguments)]
fn read_anchor_plane<'a, R: Read + Seek>(
    source: &mut Source<R>,
    meter: &'a Meter,
    geometry: Geometry,
    entry: Entry,
    plane: PlaneDescriptor,
    region: Option<Rect>,
    mut target: Option<&mut BandRaster<'_>>,
    mut states: Option<&mut [RowState]>,
    failures: &mut Vec<RowFault>,
) -> Result<PlaneReport, Fault> {
    let stride = geometry.stride();
    let padding_mask = geometry.padding_mask();
    let context = |fault: Fault| fault.in_band(entry.band.ordinal).in_plane(plane.bit);
    let plane_start = entry.offset + u64::from(plane.offset);
    let plane_end = entry.offset + plane.end();
    let interval = u32::from(plane.anchor_interval);

    // Anchor index table: u32 count then one u32 payload-relative offset per
    // anchor grid point.
    let mut count_bytes = [0u8; 4];
    source.read_at(
        plane_start,
        &mut count_bytes,
        meter,
        InputKind::PlanePayload,
        Stage::PlaneRows,
    )?;
    let anchor_count = u32::from_le_bytes(count_bytes) as usize;
    let expected_count = usize::from(entry.band.rows).div_ceil(interval as usize);
    if anchor_count == 0 || anchor_count != expected_count {
        return Err(context(Fault::new(
            ErrorKind::PlaneLayout,
            Stage::PlaneRows,
            "anchor index count disagrees with the band row count",
        )
        .at(plane_start)));
    }
    let table_bytes = 4 + 4 * anchor_count;
    let mut index_bytes = vec![0u8; 4 * anchor_count];
    source.read_at(
        plane_start + 4,
        &mut index_bytes,
        meter,
        InputKind::PlanePayload,
        Stage::PlaneRows,
    )?;
    let mut offsets = Vec::with_capacity(anchor_count);
    for chunk in index_bytes.chunks_exact(4) {
        offsets.push(u32::from_le_bytes(chunk.try_into().expect("four index bytes")));
    }
    if offsets.first().copied() != Some(table_bytes as u32) {
        return Err(context(Fault::new(
            ErrorKind::PlaneLayout,
            Stage::PlaneRows,
            "first anchor record does not follow the index table",
        )
        .at(plane_start + 4)));
    }
    for pair in offsets.windows(2) {
        if pair[1] <= pair[0] {
            return Err(context(Fault::new(
                ErrorKind::PlaneLayout,
                Stage::PlaneRows,
                "anchor index offsets are not strictly increasing",
            )));
        }
    }
    if u64::from(*offsets.last().expect("anchor count nonempty")) >= u64::from(plane.length) {
        return Err(context(Fault::new(
            ErrorKind::PlaneLayout,
            Stage::PlaneRows,
            "anchor index offset lies outside the plane payload",
        )));
    }

    let (want_start, want_end) = match region {
        Some(zone) => (
            zone.y() - entry.band.y,
            zone.y() - entry.band.y + zone.height(),
        ),
        None => (0u32, u32::from(entry.band.rows)),
    };
    // Latest grid anchor at or before the window's first row.
    let anchor_relative = (want_start / interval) * interval;
    let anchor_index = (anchor_relative / interval) as usize;
    let Some(anchor_offset) = offsets.get(anchor_index).copied() else {
        return Err(context(Fault::new(
            ErrorKind::PlaneLayout,
            Stage::PlaneRows,
            "window starts before its anchor index entry",
        )));
    };
    let mut position = plane_start + u64::from(anchor_offset);

    // Same two row buffers as the sequential XOR reader: current reconstructed
    // row and the previous chain state.
    let mut current = meter
        .buffer(stride, BufferKind::Row, Stage::PlaneRows)
        .map_err(context)?;
    let mut history = meter
        .buffer(stride, BufferKind::Row, Stage::PlaneRows)
        .map_err(context)?;
    history.fill(0);

    let mut packets = 0u32;
    let mut walked = 0u32;
    // Root fault that currently breaks the XOR chain until the next anchor.
    let mut chain_fault: Option<Fault> = None;

    for relative in anchor_relative..want_end {
        let absolute_y = entry.band.y + relative;
        meter.start_row().map_err(|fault| context(fault).in_row(absolute_y))?;
        walked += 1;
        let is_anchor = relative % interval == 0;
        let record_start = position;

        let record = fetch_anchor_record(source, meter, position, plane_end, stride)
            .map_err(|fault| context(fault).in_row(absolute_y))?;
        if record.total != 0 {
            position += record.total;
        }

        let mut row_fault: Option<Fault> = None;
        if let Err(verdict) = record.verdict {
            row_fault = Some(context(verdict).in_row(absolute_y));
        }
        if row_fault.is_none() {
            match decode_record_stream(&record.body, &mut current, meter, |fault| {
                context(fault).in_row(absolute_y)
            }) {
                Ok(count) => packets = packets.saturating_add(count),
                Err(fault) => row_fault = Some(fault),
            }
        }

        if row_fault.is_none() {
            if is_anchor {
                if current.last().is_some_and(|byte| byte & padding_mask != 0) {
                    row_fault = Some(
                        context(Fault::new(
                            ErrorKind::RowPadding,
                            Stage::PlaneRows,
                            "nonzero padding in reconstructed anchor row",
                        )
                        .at(record_start))
                        .in_row(absolute_y),
                    );
                } else {
                    // Absolute keyframe seeds the chain anew.
                    history.copy_from_slice(&current);
                    chain_fault = None;
                }
            } else if chain_fault.is_some() {
                // The previous chain row is unconfirmable, so this delta cannot
                // be reconstructed even if its own record is intact.
                row_fault = Some(chain_fault.clone().expect("chain fault present").in_row(absolute_y));
            } else {
                for (byte, prior) in current.iter_mut().zip(history.iter_mut()) {
                    *byte ^= *prior;
                    *prior = *byte;
                }
                if current.last().is_some_and(|byte| byte & padding_mask != 0) {
                    row_fault = Some(
                        context(Fault::new(
                            ErrorKind::RowPadding,
                            Stage::PlaneRows,
                            "nonzero padding in reconstructed row",
                        )
                        .at(record_start))
                        .in_row(absolute_y),
                    );
                }
            }
        }

        if let Some(fault) = row_fault {
            chain_fault = Some(fault.clone());
            if relative >= want_start {
                let local = (relative - want_start) as usize;
                failures.push(RowFault {
                    row: absolute_y,
                    plane: Some(plane.bit),
                    fault: fault.clone(),
                });
                if let Some(states) = states.as_deref_mut() {
                    if local < states.len() && states[local].ok {
                        states[local].ok = false;
                        states[local].fault = Some(fault);
                    }
                }
            }
            if record.total == 0 {
                // Frame boundaries are lost; no later record can be located, so
                // every remaining requested row depends on the damage.
                for remaining in (relative + 1)..want_end {
                    let y = entry.band.y + remaining;
                    if remaining >= want_start {
                        let local = (remaining - want_start) as usize;
                        let tainted = context(Fault::new(
                            ErrorKind::RowPacket,
                            Stage::PlaneRows,
                            "row cannot be reached after an unframeable anchor record",
                        ))
                        .in_row(y);
                        failures.push(RowFault {
                            row: y,
                            plane: Some(plane.bit),
                            fault: tainted.clone(),
                        });
                        if let Some(states) = states.as_deref_mut() {
                            if local < states.len() && states[local].ok {
                                states[local].ok = false;
                                states[local].fault = Some(tainted);
                            }
                        }
                    }
                }
                break;
            }
        } else {
            meter.complete_row(stride);
            if let Some(target) = target.as_deref_mut() {
                target.insert(meter, absolute_y, plane.bit, &current);
            }
        }
    }

    // A full audit decode (no output region) consumes every record and applies
    // the plane-wide trailing/CRC validation, matching version 1 guarantees.
    if region.is_none() {
        if position != plane_end {
            return Err(context(Fault::new(
                ErrorKind::TrailingData,
                Stage::PlaneRows,
                "anchor plane has extra or missing record bytes",
            )
            .at(position)));
        }
        let mut digest = Checksum::new();
        let mut scratch = [0u8; 8192];
        let mut cursor = plane_start;
        while cursor < plane_end {
            let amount = (plane_end - cursor).min(scratch.len() as u64) as usize;
            source.read_at(
                cursor,
                &mut scratch[..amount],
                meter,
                InputKind::PlanePayload,
                Stage::PlaneRows,
            )?;
            digest.update(&scratch[..amount]);
            cursor += amount as u64;
        }
        if digest.finish() != plane.digest {
            return Err(context(Fault::new(
                ErrorKind::Checksum,
                Stage::PlaneRows,
                "plane payload checksum differs",
            )
            .at(plane_start)));
        }
    }

    Ok(PlaneReport {
        bit: plane.bit,
        codec: plane.codec,
        start: plane_start,
        bytes: plane.length,
        rows: walked,
        packets,
    })
}
