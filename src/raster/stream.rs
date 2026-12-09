use std::io::Write;

use crate::format::{BandGeometry, ErrorKind, Fault, Rect, RowProvenance, Stage};
use crate::meter::Limits;

use super::{capacity_fault, validate_depth, RasterSink, RecoveryPolicy};

pub struct PgmSink<W, M> {
    pixels: W,
    coverage: Option<M>,
    window: Rect,
    next_row: u32,
    width: usize,
    max_sample: u8,
    policy: RecoveryPolicy,
    filler: Vec<u8>,
    valid_mask: Vec<u8>,
    invalid_mask: Vec<u8>,
    delivered: DeliveryStats,
    broken: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeliveryStats {
    pub verified_rows: u32,
    /// Rows delivered as bytes whose stored samples are placeholders
    /// (`Known` provenance absent).
    pub placeholder_rows: u32,
    pub filled_rows: u32,
    pub pixel_bytes: u64,
    pub coverage_bytes: u64,
}

impl<W: Write, M: Write> PgmSink<W, M> {
    pub fn new(
        mut pixels: W,
        mut coverage: Option<M>,
        window: Rect,
        depth: u8,
        fill: u8,
        policy: RecoveryPolicy,
        limits: Limits,
    ) -> Result<Self, Fault> {
        let max_sample = validate_depth(depth)?;
        if fill > max_sample {
            return Err(Fault::new(ErrorKind::PixelRange, Stage::Output, "fill sample exceeds P5 output depth"));
        }
        limits.check_output(window.pixels())?;
        let width = window.width() as usize;
        let filler = constant_row(width, fill)?;
        let (invalid_mask, valid_mask) = if coverage.is_some() {
            (constant_row(width, 0)?, constant_row(width, 1)?)
        } else {
            (Vec::new(), Vec::new())
        };
        write_header(&mut pixels, window, max_sample)?;
        if let Some(coverage) = coverage.as_mut() {
            write_header(coverage, window, 1)?;
        }
        Ok(Self {
            pixels,
            coverage,
            window,
            next_row: window.y(),
            width,
            max_sample,
            policy,
            filler,
            valid_mask,
            invalid_mask,
            delivered: DeliveryStats::default(),
            broken: false,
        })
    }

    pub fn stats(&self) -> DeliveryStats {
        self.delivered
    }

    pub fn finish(mut self) -> Result<(W, Option<M>, DeliveryStats), Fault> {
        if self.broken || self.next_row != self.window.bottom() {
            return Err(Fault::new(ErrorKind::IncompleteRaster, Stage::Output, "output window was not completed")
                .in_row(self.next_row));
        }
        self.pixels.flush().map_err(output_fault)?;
        if let Some(ref mut coverage) = self.coverage {
            coverage.flush().map_err(output_fault)?;
        }
        Ok((self.pixels, self.coverage, self.delivered))
    }

    fn position(&self, band: BandGeometry, region: Rect) -> Result<(), Fault> {
        if self.broken {
            return Err(Fault::new(ErrorKind::IncompleteRaster, Stage::Output, "cannot resume incomplete row delivery")
                .in_band(band.ordinal)
                .in_row(self.next_row));
        }
        if self.next_row != region.y() || band.intersect(self.window) != Some(region) {
            return Err(Fault::new(
                ErrorKind::Bounds,
                Stage::Output,
                "events must cover the requested rows in ascending order",
            ).in_band(band.ordinal).in_row(self.next_row));
        }
        Ok(())
    }

    fn commit(&mut self, band: BandGeometry, region: Rect, data: Option<&[u8]>, original: Option<&[bool]>) -> Result<(), Fault> {
        self.position(band, region)?;
        if let Some(data) = data {
            if data.len() as u64 != region.pixels() {
                return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Output, "delivered sample count differs from region")
                    .in_band(band.ordinal));
            }
            if data.iter().any(|&byte| byte > self.max_sample) {
                return Err(Fault::new(ErrorKind::PixelRange, Stage::Output, "delivered sample exceeds image depth")
                    .in_band(band.ordinal));
            }
        }
        for index in 0..region.height() as usize {
            let start = index * self.width;
            let row = data.map_or(&self.filler[..], |bytes| &bytes[start..start + self.width]);
            let is_original = original.map(|flags| flags[index]).unwrap_or(data.is_some());
            let result = self.pixels.write_all(row);
            if let Err(error) = result {
                self.broken = true;
                return Err(output_fault(error).in_band(band.ordinal).in_row(self.next_row));
            }
            self.delivered.pixel_bytes += self.width as u64;
            if let Some(coverage) = self.coverage.as_mut() {
                let mask = if is_original { &self.valid_mask } else { &self.invalid_mask };
                if let Err(error) = coverage.write_all(mask) {
                    self.broken = true;
                    return Err(output_fault(error).in_band(band.ordinal).in_row(self.next_row));
                }
                self.delivered.coverage_bytes += self.width as u64;
            }
            if is_original {
                self.delivered.verified_rows += 1;
            } else if data.is_some() {
                self.delivered.placeholder_rows += 1;
            } else {
                self.delivered.filled_rows += 1;
            }
            self.next_row += 1;
        }
        Ok(())
    }
}

impl<W: Write, M: Write> RasterSink for PgmSink<W, M> {
    fn verified(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        samples: &[u8],
        provenance: &[RowProvenance],
    ) -> Result<(), Fault> {
        if provenance.len() != rect.height() as usize {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Output, "delivered provenance count differs from region")
                .in_band(band.ordinal));
        }
        let original: Vec<bool> = provenance.iter().map(|state| state.is_known()).collect();
        self.commit(band, rect, Some(samples), Some(&original))
    }

    fn rejected(&mut self, band: BandGeometry, rect: Rect, fault: &Fault) -> Result<(), Fault> {
        if self.policy == RecoveryPolicy::RequireComplete {
            self.position(band, rect)?;
            self.broken = true;
            return Err(fault.clone());
        }
        self.commit(band, rect, None, None)
    }
}

fn write_header(writer: &mut impl Write, window: Rect, max: u8) -> Result<(), Fault> {
    write!(writer, "P5\n{} {}\n{max}\n", window.width(), window.height()).map_err(output_fault)
}

fn constant_row(width: usize, value: u8) -> Result<Vec<u8>, Fault> {
    let mut row = Vec::new();
    row.try_reserve_exact(width).map_err(|_| capacity_fault::<u8>(Stage::Output, width))?;
    row.resize(width, value);
    Ok(row)
}

fn output_fault(error: std::io::Error) -> Fault {
    Fault::io(Stage::Output, error)
}
