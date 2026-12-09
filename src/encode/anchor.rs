use crate::format::{checksum, ErrorKind, Fault, Geometry, Stage};
use crate::raster::pack_plane_row;
use crate::raster::SampleRows;

use super::packets::{packed_size, write_packed};

const CRC_BYTES: usize = 4;

/// Number of anchor records (one per grid point at rows `0, interval,
/// 2*interval, ...` that falls inside the band).
pub(super) fn anchor_count(rows: u16, interval: u16) -> usize {
    usize::from(rows).div_ceil(usize::from(interval))
}

/// Byte length of the anchor offset index table prepended to a plane payload:
/// a u32 anchor count followed by one u32 offset per anchor.
pub(super) fn index_length(rows: u16, interval: u16) -> usize {
    4 + 4 * anchor_count(rows, interval)
}

pub(super) fn anchor_payload_length<S: SampleRows>(
    source: &S,
    geometry: Geometry,
    band: crate::format::BandGeometry,
    bit: u8,
    interval: u16,
) -> Result<usize, Fault> {
    let stride = geometry.stride();
    let rows = usize::from(band.rows);
    let spacing = usize::from(interval);
    let mut total = index_length(band.rows, interval);
    let mut prior = vec![0u8; stride];
    let mut packed = vec![0u8; stride];
    let mut delta = vec![0u8; stride];
    for index in 0..rows {
        load_plane_row(source, geometry, band, index, bit, &mut packed)?;
        let is_anchor = index % spacing == 0;
        if !is_anchor {
            fold_delta(&packed, &prior, &mut delta);
            total += packed_size(&delta) + CRC_BYTES;
        } else {
            total += packed_size(&packed) + CRC_BYTES;
        }
        prior.copy_from_slice(&packed);
    }
    Ok(total)
}

/// Build a complete windowed XOR plane payload:
///
/// ```text
/// [u32 anchor_count]
/// [u32 anchor_record_offset; anchor_count]   // offsets relative to payload start
/// [row record]*                               // one record per band row
/// ```
///
/// Each row record is the existing length-prefixed packet stream (an absolute
/// packed row at anchor grid points, otherwise the XOR delta against the
/// previous reconstructed row) followed by a CRC-32 over the stream bytes.
pub(super) fn write_anchor_payload<S: SampleRows>(
    source: &S,
    geometry: Geometry,
    band: crate::format::BandGeometry,
    bit: u8,
    interval: u16,
    target: &mut Vec<u8>,
) -> Result<(), Fault> {
    let stride = geometry.stride();
    let rows = usize::from(band.rows);
    let spacing = usize::from(interval);
    let count = anchor_count(band.rows, interval);
    let table_len = index_length(band.rows, interval);

    let mut records = Vec::new();
    let mut offsets = Vec::with_capacity(count);
    let mut prior = vec![0u8; stride];
    let mut packed = vec![0u8; stride];
    let mut delta = vec![0u8; stride];
    for index in 0..rows {
        load_plane_row(source, geometry, band, index, bit, &mut packed)?;
        let is_anchor = index % spacing == 0;
        let wire = if is_anchor {
            offsets.push((table_len + records.len()) as u32);
            &packed
        } else {
            fold_delta(&packed, &prior, &mut delta);
            &delta
        };
        let mut stream = Vec::new();
        write_packed(wire, &mut stream, usize::MAX).map_err(|fault| fault.in_plane(bit))?;
        let digest = checksum(&stream);
        records.extend_from_slice(&stream);
        records.extend_from_slice(&digest.to_le_bytes());
        prior.copy_from_slice(&packed);
    }

    debug_assert_eq!(offsets.len(), count);
    target.try_reserve(target.len().saturating_add(table_len + records.len())).map_err(|_| {
        Fault::allocation(Stage::Encode, table_len + records.len())
            .in_band(band.ordinal)
            .in_plane(bit)
    })?;
    target.extend_from_slice(&(count as u32).to_le_bytes());
    for offset in &offsets {
        target.extend_from_slice(&offset.to_le_bytes());
    }
    target.extend_from_slice(&records);
    Ok(())
}

fn fold_delta(current: &[u8], prior: &[u8], delta: &mut [u8]) {
    for ((delta_byte, &current_byte), &prior_byte) in delta.iter_mut().zip(current).zip(prior) {
        *delta_byte = current_byte ^ prior_byte;
    }
}

fn load_plane_row<S: SampleRows>(
    source: &S,
    geometry: Geometry,
    band: crate::format::BandGeometry,
    index: usize,
    bit: u8,
    packed: &mut [u8],
) -> Result<(), Fault> {
    let y = band.y + index as u32;
    let row = source.row(y)?;
    if row.len() != geometry.width() as usize {
        return Err(Fault::new(
            ErrorKind::InvalidRaster,
            Stage::SourceRaster,
            "row source returned the wrong width",
        )
        .in_band(band.ordinal)
        .in_plane(bit)
        .in_row(y));
    }
    let max = geometry.sample_mask();
    if let Some(x) = row.iter().position(|&value| value > max) {
        return Err(Fault::new(
            ErrorKind::PixelRange,
            Stage::SourceRaster,
            format!("sample at column {x} exceeds depth"),
        )
        .in_band(band.ordinal)
        .in_plane(bit)
        .in_row(y));
    }
    pack_plane_row(row, bit, packed);
    Ok(())
}
