use std::io::{self, BufRead, BufReader, Read, Write};

use crate::format::{ErrorKind, Fault, Geometry, Stage};
use crate::meter::Limits;

use super::{capacity_fault, validate_depth, Canvas, Raster, SampleRows};

const MAX_HEADER_BYTES: u64 = 65_536;
const MAX_TOKEN_BYTES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrayHeader {
    pub width: u32,
    pub height: u32,
    pub max_sample: u8,
}

impl GrayHeader {
    pub fn depth(self) -> u8 {
        (u8::BITS - self.max_sample.leading_zeros()) as u8
    }

    pub fn geometry(self, band_rows: u16) -> Result<Geometry, Fault> {
        Geometry::new(self.width, self.height, self.depth(), band_rows)
    }
}

pub struct PgmReader<R> {
    source: R,
    header: GrayHeader,
    position: u64,
    next_row: u32,
    failed: bool,
}

impl<R: BufRead> PgmReader<R> {
    pub fn open(mut source: R) -> Result<Self, Fault> {
        let mut parser = Tokens { source: &mut source, consumed: 0 };
        if parser.token()?.as_bytes() != b"P5" {
            return Err(header_fault(0, "expected a binary P5 gray image"));
        }
        let width = parser.number("width")?;
        let height = parser.number("height")?;
        let max_sample = parser.number("maximum sample")?;
        if !(1..=255).contains(&max_sample) {
            return Err(header_fault(parser.consumed, "only one-byte P5 samples are supported"));
        }
        parser.end_header()?;
        let header = GrayHeader { width, height, max_sample: max_sample as u8 };
        header.geometry(1)?;
        let position = parser.consumed;
        Ok(Self { source, header, position, next_row: 0, failed: false })
    }

    pub fn header(&self) -> GrayHeader {
        self.header
    }

    pub fn next_row(&mut self, row: &mut [u8]) -> Result<bool, Fault> {
        if self.failed {
            return Err(header_fault(self.position, "row reader stopped after an earlier error"));
        }
        if self.next_row >= self.header.height {
            return Ok(false);
        }
        let y = self.next_row;
        if row.len() != self.header.width as usize {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, "row destination has the wrong width")
                .in_row(y));
        }
        match self.read_row(row) {
            Ok(()) => {
                self.next_row += 1;
                Ok(true)
            }
            Err(fault) => {
                self.failed = true;
                Err(fault.in_row(y))
            }
        }
    }

    pub fn finish(mut self) -> Result<R, Fault> {
        if self.failed || self.next_row != self.header.height {
            return Err(Fault::new(ErrorKind::IncompleteRaster, Stage::SourceRaster, "P5 rows were not fully read")
                .in_row(self.next_row)
                .at(self.position));
        }
        let suffix = self.source.fill_buf().map_err(|error| Fault::io(Stage::SourceRaster, error))?;
        if !suffix.is_empty() {
            return Err(Fault::new(ErrorKind::TrailingData, Stage::SourceRaster, "bytes remain after the P5 image")
                .at(self.position));
        }
        Ok(self.source)
    }

    fn read_row(&mut self, row: &mut [u8]) -> Result<(), Fault> {
        let mut filled = 0;
        while filled < row.len() {
            let result = self.source.read(&mut row[filled..]);
            let got = match result {
                Ok(0) => {
                    return Err(Fault::new(ErrorKind::UnexpectedEnd, Stage::SourceRaster, "P5 row ends early")
                        .at(self.position));
                }
                Ok(got) => got,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(Fault::io(Stage::SourceRaster, error).at(self.position)),
            };
            let received = &row[filled..filled + got];
            if let Some(index) = received.iter().position(|&sample| sample > self.header.max_sample) {
                return Err(Fault::new(
                    ErrorKind::PixelRange,
                    Stage::SourceRaster,
                    format!("P5 maximum exceeded at column {}", filled + index),
                ).at(self.position + index as u64));
            }
            self.position += got as u64;
            filled += got;
        }
        Ok(())
    }
}

pub fn load_pgm(reader: impl Read, limits: Limits) -> Result<Raster, Fault> {
    let mut rows = PgmReader::open(BufReader::new(reader))?;
    let header = rows.header();
    let geometry = header.geometry(1)?;
    limits.check_output(geometry.pixels())?;
    let size = usize::try_from(geometry.pixels())
        .map_err(|_| Fault::new(ErrorKind::Overflow, Stage::SourceRaster, "P5 sample count exceeds address space"))?;
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(size).map_err(|_| capacity_fault::<u8>(Stage::SourceRaster, size))?;
    pixels.resize(size, 0);
    for row in pixels.chunks_exact_mut(header.width as usize) {
        rows.next_row(row)?;
    }
    rows.finish()?;
    Raster::new(header.width, header.height, header.depth(), pixels)
}

pub fn write_pgm<S: SampleRows>(mut writer: impl Write, source: &S) -> Result<(), Fault> {
    let geometry = source.geometry(1)?;
    let maximum = geometry.sample_mask();
    write_header(&mut writer, geometry.width(), geometry.height(), maximum)?;
    for y in 0..geometry.height() {
        let samples = source.row(y)?;
        if samples.len() != geometry.width() as usize {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, "source row has wrong width").in_row(y));
        }
        if samples.iter().any(|&value| value > maximum) {
            return Err(Fault::new(ErrorKind::PixelRange, Stage::SourceRaster, "sample exceeds P5 output depth").in_row(y));
        }
        writer.write_all(samples).map_err(|error| Fault::io(Stage::Output, error).in_row(y))?;
    }
    writer.flush().map_err(|error| Fault::io(Stage::Output, error))
}

pub fn write_coverage_pgm(mut writer: impl Write, canvas: &Canvas) -> Result<(), Fault> {
    let width = canvas.width() as usize;
    validate_depth(canvas.depth())?;
    write_header(&mut writer, canvas.width(), canvas.height(), 1)?;
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(width).map_err(|_| capacity_fault::<u8>(Stage::Output, width))?;
    buffer.resize(width, 0);
    let mut previous = 0;
    for (y, &coverage) in canvas.coverage().iter().enumerate() {
        let value = u8::from(coverage.is_verified());
        if value != previous {
            buffer.fill(value);
            previous = value;
        }
        writer.write_all(&buffer).map_err(|error| Fault::io(Stage::Output, error).in_row(y as u32))?;
    }
    writer.flush().map_err(|error| Fault::io(Stage::Output, error))
}

/// Writes the per-pixel known-bit masks as a P5 gray image (maximum 255).
/// Each sample byte is the [`crate::raster::KnownBitMask`] of that pixel:
/// bit `b` set means sample bit `b` was independently verified. Unlike
/// [`write_coverage_pgm`], this preserves bit-level recovery evidence.
pub fn write_bit_coverage_pgm(mut writer: impl Write, canvas: &Canvas) -> Result<(), Fault> {
    let masks = canvas.known_bits();
    if masks.len() != canvas.window().pixels() as usize {
        return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Output, "known-bit map length disagrees with canvas"));
    }
    write_header(&mut writer, canvas.width(), canvas.height(), 255)?;
    writer.write_all(masks).map_err(|error| Fault::io(Stage::Output, error))?;
    writer.flush().map_err(|error| Fault::io(Stage::Output, error))
}

fn write_header(writer: &mut impl Write, width: u32, height: u32, max: u8) -> Result<(), Fault> {
    write!(writer, "P5\n{width} {height}\n{max}\n").map_err(|error| Fault::io(Stage::Output, error))
}

fn header_fault(offset: u64, message: &str) -> Fault {
    Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, message).at(offset)
}

struct Tokens<'a, R> {
    source: &'a mut R,
    consumed: u64,
}

impl<R: BufRead> Tokens<'_, R> {
    fn number(&mut self, name: &str) -> Result<u32, Fault> {
        let value = self.token()?;
        if value.bytes().all(|byte| byte.is_ascii_digit()) {
            if let Ok(number) = value.parse::<u32>() {
                return Ok(number);
            }
        }
        Err(header_fault(self.consumed, &format!("invalid P5 {name}")))
    }

    fn token(&mut self) -> Result<String, Fault> {
        self.skip_stuff()?;
        let start = self.consumed;
        let mut buffer = [0; MAX_TOKEN_BYTES];
        let mut length = 0;
        while let Some(byte) = self.peek()? {
            if separator(byte) || byte == b'#' {
                break;
            }
            if length == buffer.len() || !byte.is_ascii_graphic() {
                return Err(header_fault(self.consumed, "invalid or oversized P5 header token"));
            }
            buffer[length] = byte;
            length += 1;
            self.consume()?;
        }
        if length == 0 {
            return Err(header_fault(start, "incomplete P5 header"));
        }
        Ok(String::from_utf8(buffer[..length].to_vec()).expect("graphic ASCII"))
    }

    fn skip_stuff(&mut self) -> Result<(), Fault> {
        while let Some(byte) = self.peek()? {
            if separator(byte) {
                self.consume()?;
            } else if byte == b'#' {
                self.skip_comment()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn skip_comment(&mut self) -> Result<(), Fault> {
        while let Some(byte) = self.peek()? {
            self.consume()?;
            if byte == b'\r' || byte == b'\n' {
                break;
            }
        }
        Ok(())
    }

    fn end_header(&mut self) -> Result<(), Fault> {
        let delimiter = self.peek()?.filter(|&byte| separator(byte))
            .ok_or_else(|| header_fault(self.consumed, "expected separator before P5 samples"))?;
        self.consume()?;
        if delimiter == b'\r' && self.peek()? == Some(b'\n') {
            self.consume()?;
        }
        Ok(())
    }

    fn peek(&mut self) -> Result<Option<u8>, Fault> {
        self.source.fill_buf().map(|bytes| bytes.first().copied())
            .map_err(|error| Fault::io(Stage::SourceRaster, error).at(self.consumed))
    }

    fn consume(&mut self) -> Result<(), Fault> {
        if self.consumed == MAX_HEADER_BYTES {
            return Err(Fault::limit("pgm-header-bytes", self.consumed + 1, MAX_HEADER_BYTES));
        }
        self.source.consume(1);
        self.consumed += 1;
        Ok(())
    }
}

fn separator(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c)
}
