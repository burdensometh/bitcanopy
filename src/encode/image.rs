use std::io::{BufRead, Seek, Write};

use crate::format::{ErrorKind, Fault, Geometry, Stage};
use crate::raster::{GrayHeader, PgmReader};

use super::{EncodeOptions, EncodeReport, RowEncoder};

pub fn encode_pgm<R: BufRead, W: Write + Seek>(
    source: R,
    destination: &mut W,
    options: EncodeOptions,
) -> Result<EncodeReport, Fault> {
    let mut input = PgmReader::open(source)?;
    let header = input.header();
    let geometry = header.geometry(options.band_rows)?;
    let mut rows = RowEncoder::with_input_reservation(
        destination,
        geometry.width(),
        geometry.height(),
        geometry.depth(),
        options,
        u64::from(geometry.width()),
    )?;
    let mut buffer = row_buffer(geometry.width())?;
    while input.next_row(&mut buffer)? {
        rows.push(&buffer)?;
    }
    input.finish()?;
    rows.finish()
}

pub fn encode_pgm_variable<R: BufRead, W: Write + Seek>(
    source: R,
    destination: &mut W,
    options: EncodeOptions,
    band_heights: &[u16],
) -> Result<EncodeReport, Fault> {
    let mut input = PgmReader::open(source)?;
    let header = input.header();
    let width = header.width;
    let height = header.height;
    let depth = header.depth();
    Geometry::from_heights(width, height, depth, band_heights)?;
    let mut rows = RowEncoder::new_variable(
        destination,
        width,
        height,
        depth,
        band_heights,
        options,
        u64::from(width),
    )?;
    let mut buffer = row_buffer(width)?;
    while input.next_row(&mut buffer)? {
        rows.push(&buffer)?;
    }
    input.finish()?;
    rows.finish()
}

pub fn encode_pgm_masks<R: BufRead, W: Write + Seek>(
    masks: Vec<R>,
    destination: &mut W,
    options: EncodeOptions,
) -> Result<EncodeReport, Fault> {
    let mut layers = MaskReaders::open(masks)?;
    let geometry = Geometry::new(
        layers.width,
        layers.height,
        layers.readers.len() as u8,
        options.band_rows,
    )?;
    let width = u64::from(geometry.width());
    let mut rows = RowEncoder::with_input_reservation(
        destination,
        geometry.width(),
        geometry.height(),
        geometry.depth(),
        options,
        width * 2,
    )?;
    let mut target = row_buffer(geometry.width())?;
    let mut source = row_buffer(geometry.width())?;
    for y in 0..geometry.height() {
        layers.assemble(y, &mut source, &mut target)?;
        rows.push(&target)?;
    }
    layers.finish()?;
    rows.finish()
}

pub fn encode_pgm_masks_variable<R: BufRead, W: Write + Seek>(
    masks: Vec<R>,
    destination: &mut W,
    options: EncodeOptions,
    band_heights: &[u16],
) -> Result<EncodeReport, Fault> {
    let mut layers = MaskReaders::open(masks)?;
    let width = layers.width;
    let height = layers.height;
    let depth = layers.readers.len() as u8;
    Geometry::from_heights(width, height, depth, band_heights)?;
    let mut rows = RowEncoder::new_variable(
        destination,
        width,
        height,
        depth,
        band_heights,
        options,
        u64::from(width) * 2,
    )?;
    let mut target = row_buffer(width)?;
    let mut source = row_buffer(width)?;
    for y in 0..height {
        layers.assemble(y, &mut source, &mut target)?;
        rows.push(&target)?;
    }
    layers.finish()?;
    rows.finish()
}

struct MaskReaders<R> {
    readers: Vec<PgmReader<R>>,
    width: u32,
    height: u32,
}

impl<R: BufRead> MaskReaders<R> {
    fn open(sources: Vec<R>) -> Result<Self, Fault> {
        let count = sources.len();
        if !(1..=8).contains(&count) {
            return Err(Fault::new(ErrorKind::Dimensions, Stage::SourceRaster, "expected one to eight mask sources"));
        }
        let mut readers = Vec::with_capacity(count);
        let mut base = None;
        for (index, source) in sources.into_iter().enumerate() {
            let bit = index as u8;
            let reader = PgmReader::open(source).map_err(|fault| fault.in_plane(bit))?;
            let header = reader.header();
            match base {
                Some(first) => compatible(first, header, bit)?,
                None => base = Some(header),
            }
            if header.max_sample != 1 {
                return Err(Fault::new(ErrorKind::PixelRange, Stage::SourceRaster, "mask needs P5 maximum value 1")
                    .in_plane(bit));
            }
            readers.push(reader);
        }
        let first = base.expect("mask count checked");
        Ok(Self { readers, width: first.width, height: first.height })
    }

    fn assemble(&mut self, y: u32, input: &mut [u8], output: &mut [u8]) -> Result<(), Fault> {
        output.fill(0);
        for (index, layer) in self.readers.iter_mut().enumerate() {
            let bit = index as u8;
            if !layer.next_row(input).map_err(|fault| fault.in_plane(bit))? {
                return Err(Fault::new(ErrorKind::IncompleteRaster, Stage::SourceRaster, "mask returned too few rows")
                    .in_row(y)
                    .in_plane(bit));
            }
            for (dest, &sample) in output.iter_mut().zip(&*input) {
                *dest |= sample << bit;
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<(), Fault> {
        for (index, reader) in self.readers.into_iter().enumerate() {
            reader.finish().map_err(|fault| fault.in_plane(index as u8))?;
        }
        Ok(())
    }
}

fn compatible(first: GrayHeader, next: GrayHeader, bit: u8) -> Result<(), Fault> {
    if first.width != next.width || first.height != next.height {
        return Err(Fault::new(
            ErrorKind::Dimensions,
            Stage::SourceRaster,
            format!("mask is {}x{}; expected {}x{}", next.width, next.height, first.width, first.height),
        ).in_plane(bit));
    }
    Ok(())
}

fn row_buffer(width: u32) -> Result<Vec<u8>, Fault> {
    let size = width as usize;
    let mut row = Vec::new();
    row.try_reserve_exact(size).map_err(|_| Fault::allocation(Stage::SourceRaster, size))?;
    row.resize(size, 0);
    Ok(row)
}
