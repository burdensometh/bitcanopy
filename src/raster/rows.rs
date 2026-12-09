use crate::format::{ErrorKind, Fault, Geometry, Stage};
use crate::meter::Limits;

use super::{capacity_fault, Raster, SampleRows};

pub fn compose_masks<Mask: SampleRows>(masks: &[Mask], limits: Limits) -> Result<Raster, Fault> {
    let first = masks.first().ok_or_else(|| {
        Fault::new(ErrorKind::Dimensions, Stage::SourceRaster, "provide between one and eight sample masks")
    })?;
    let depth = u8::try_from(masks.len()).unwrap_or(u8::MAX);
    let geometry = Geometry::new(first.width(), first.height(), depth, 1)?;
    let width = geometry.width() as usize;
    let count = checked_pixels(&geometry, limits)?;
    for (bit, mask) in masks.iter().enumerate() {
        if mask.width() != geometry.width() || mask.height() != geometry.height() || mask.depth() != 1 {
            return Err(Fault::new(
                ErrorKind::Dimensions,
                Stage::SourceRaster,
                "all masks must be one-bit samples with matching extents",
            ).in_plane(bit as u8));
        }
    }
    let mut pixels = allocated(count)?;
    pixels.resize(count, 0);
    for (bit, mask) in masks.iter().enumerate() {
        merge_mask(width, geometry.height(), mask, bit as u8, &mut pixels)?;
    }
    Raster::new(geometry.width(), geometry.height(), depth, pixels)
}

pub fn split_masks<S: SampleRows>(raster: &S, limits: Limits) -> Result<Vec<Raster>, Fault> {
    let geometry = raster.geometry(1)?;
    let count = checked_pixels(&geometry, limits)?;
    let combined = geometry.pixels() * u64::from(geometry.depth());
    limits.check_output(combined)?;
    let width = geometry.width() as usize;
    let mut masks = Vec::new();
    let depth = usize::from(geometry.depth());
    masks.try_reserve_exact(depth).map_err(|_| capacity_fault::<Raster>(Stage::SourceRaster, depth))?;
    for bit in 0..geometry.depth() {
        let mut pixels = allocated(count)?;
        for y in 0..geometry.height() {
            let row = raster.row(y)?;
            if row.len() != width {
                return Err(Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, "source row has wrong width").in_row(y));
            }
            for &sample in row {
                if sample > geometry.sample_mask() {
                    return Err(Fault::new(ErrorKind::PixelRange, Stage::SourceRaster, "sample exceeds depth").in_row(y));
                }
                pixels.push((sample >> bit) & 1);
            }
        }
        masks.push(Raster::new(geometry.width(), geometry.height(), 1, pixels)?);
    }
    Ok(masks)
}

fn merge_mask<Mask: SampleRows>(
    width: usize,
    height: u32,
    source: &Mask,
    bit: u8,
    pixels: &mut [u8],
) -> Result<(), Fault> {
    for y in 0..height {
        let row = source.row(y).map_err(|fault| fault.in_plane(bit))?;
        if row.len() != width {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, "mask row has wrong width")
                .in_row(y)
                .in_plane(bit));
        }
        let offset = y as usize * width;
        let target = &mut pixels[offset..offset + width];
        for (pixel, &sample) in target.iter_mut().zip(row) {
            if sample > 1 {
                return Err(Fault::new(ErrorKind::PixelRange, Stage::SourceRaster, "mask sample is not binary")
                    .in_row(y)
                    .in_plane(bit));
            }
            *pixel |= sample << bit;
        }
    }
    Ok(())
}

fn checked_pixels(geometry: &Geometry, limits: Limits) -> Result<usize, Fault> {
    limits.check_output(geometry.pixels())?;
    usize::try_from(geometry.pixels()).map_err(|_| {
        Fault::new(ErrorKind::Overflow, Stage::SourceRaster, "sample count exceeds address space")
    })
}

fn allocated(len: usize) -> Result<Vec<u8>, Fault> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(len).map_err(|_| capacity_fault::<u8>(Stage::SourceRaster, len))?;
    Ok(bytes)
}

pub(crate) fn pack_plane_row(row: &[u8], bit: u8, packed: &mut [u8]) {
    for (chunk, output) in row.chunks(8).zip(packed) {
        let mut byte = 0;
        for (index, &sample) in chunk.iter().enumerate() {
            byte |= ((sample >> bit) & 1) << (7 - index);
        }
        *output = byte;
    }
}

pub(crate) fn apply_plane_row(target: &mut [u8], packed: &[u8], left: usize, bit: u8) {
    let mask = 1 << bit;
    for (offset, sample) in target.iter_mut().enumerate() {
        let position = left + offset;
        let one = (packed[position / 8] >> (7 - position % 8)) & 1;
        *sample = (*sample & !mask) | (one << bit);
    }
}
