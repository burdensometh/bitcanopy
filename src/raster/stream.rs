use std::io::Write;

use crate::format::{BandGeometry, ErrorKind, Fault, Rect, Stage};
use crate::meter::Limits;

use super::{capacity_fault, validate_depth, RasterSink, RecoveryPolicy};

pub struct PgmSink<'a, W, M> {
    pixels: W,
    coverage: Option<M>,
    bit_coverage: Option<Box<dyn Write + 'a>>,
    window: Rect,
    next_row: u32,
    width: usize,
    max_sample: u8,
    policy: RecoveryPolicy,
    filler: Vec<u8>,
    valid_mask: Vec<u8>,
    invalid_mask: Vec<u8>,
    projected: Vec<u8>,
    delivered: DeliveryStats,
    broken: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeliveryStats {
    pub verified_rows: u32,
    pub filled_rows: u32,
    pub pixel_bytes: u64,
    pub coverage_bytes: u64,
}

impl<W: Write, M: Write> PgmSink<'_, W, M> {
    pub fn new(
        pixels: W,
        coverage: Option<M>,
        window: Rect,
        depth: u8,
        fill: u8,
        policy: RecoveryPolicy,
        limits: Limits,
    ) -> Result<PgmSink<'static, W, M>, Fault> {
        PgmSink::construct(pixels, coverage, None, window, depth, fill, policy, limits)
    }

    /// Constructs a sink with an optional per-pixel known-bit-mask sidecar
    /// (P5, maximum 255). The sidecar header is written immediately; each
    /// delivered region appends one mask byte per pixel.
    pub fn new_with_bit_coverage<'a>(
        pixels: W,
        coverage: Option<M>,
        bit_coverage: Option<Box<dyn Write + 'a>>,
        window: Rect,
        depth: u8,
        fill: u8,
        policy: RecoveryPolicy,
        limits: Limits,
    ) -> Result<PgmSink<'a, W, M>, Fault> {
        PgmSink::construct(pixels, coverage, bit_coverage, window, depth, fill, policy, limits)
    }

    #[allow(clippy::too_many_arguments)]
    fn construct<'a>(
        mut pixels: W,
        mut coverage: Option<M>,
        mut bit_coverage: Option<Box<dyn Write + 'a>>,
        window: Rect,
        depth: u8,
        fill: u8,
        policy: RecoveryPolicy,
        limits: Limits,
    ) -> Result<PgmSink<'a, W, M>, Fault> {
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
        let projected = constant_row(width, 0)?;
        write_header(&mut pixels, window, max_sample)?;
        if let Some(coverage) = coverage.as_mut() {
            write_header(coverage, window, 1)?;
        }
        if let Some(bit_coverage) = bit_coverage.as_mut() {
            write_bit_header(bit_coverage, window)?;
            bit_coverage.flush().map_err(output_fault)?;
        }
        Ok(PgmSink {
            pixels,
            coverage,
            bit_coverage,
            window,
            next_row: window.y(),
            width,
            max_sample,
            policy,
            filler,
            valid_mask,
            invalid_mask,
            projected,
            delivered: DeliveryStats::default(),
            broken: false,
        })
    }
}

impl<'a, W: Write, M: Write> PgmSink<'a, W, M> {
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
        if let Some(ref mut bit_coverage) = self.bit_coverage {
            bit_coverage.flush().map_err(output_fault)?;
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
            )
            .in_band(band.ordinal).in_row(self.next_row));
        }
        Ok(())
    }

    fn commit(
        &mut self,
        band: BandGeometry,
        region: Rect,
        data: Option<&[u8]>,
        known_bits: Option<u8>,
    ) -> Result<(), Fault> {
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
        let partial = known_bits.is_some_and(|mask| mask != self.max_sample);
        for index in 0..region.height() as usize {
            let start = index * self.width;
            let row: &[u8] = match data {
                None => &self.filler[..],
                Some(bytes) => {
                    let row = &bytes[start..start + self.width];
                    match known_bits {
                        // Project unknown bits onto the fill value so streaming
                        // output matches the accumulated Canvas semantics.
                        Some(mask) if partial => {
                            let fill_unknown = self.filler[0] & (self.max_sample ^ mask);
                            for (slot, &sample) in self.projected.iter_mut().zip(row) {
                                *slot = (sample & mask) | fill_unknown;
                            }
                            &self.projected[..self.width]
                        }
                        _ => row,
                    }
                }
            };
            let result = self.pixels.write_all(row);
            if let Err(error) = result {
                self.broken = true;
                return Err(output_fault(error).in_band(band.ordinal).in_row(self.next_row));
            }
            self.delivered.pixel_bytes += self.width as u64;
            if let Some(coverage) = self.coverage.as_mut() {
                // The row coverage sidecar stays row-level: only a fully known
                // row is marked verified; partial rows read as unavailable here.
                let mask = if data.is_some() && !partial {
                    &self.valid_mask
                } else {
                    &self.invalid_mask
                };
                if let Err(error) = coverage.write_all(mask) {
                    self.broken = true;
                    return Err(output_fault(error).in_band(band.ordinal).in_row(self.next_row));
                }
                self.delivered.coverage_bytes += self.width as u64;
            }
            if let Some(bit_coverage) = self.bit_coverage.as_mut() {
                let mask = known_bits.unwrap_or(0);
                self.projected.fill(mask);
                if let Err(error) = bit_coverage.write_all(&self.projected[..self.width]) {
                    self.broken = true;
                    return Err(output_fault(error).in_band(band.ordinal).in_row(self.next_row));
                }
            }
            if data.is_some() {
                self.delivered.verified_rows += 1;
            } else {
                self.delivered.filled_rows += 1;
            }
            self.next_row += 1;
        }
        Ok(())
    }
}

impl<'a, W: Write, M: Write> RasterSink for PgmSink<'a, W, M> {
    fn verified(&mut self, band: BandGeometry, rect: Rect, samples: &[u8]) -> Result<(), Fault> {
        self.commit(band, rect, Some(samples), Some(self.max_sample))
    }

    fn verified_partial(
        &mut self,
        band: BandGeometry,
        rect: Rect,
        samples: &[u8],
        known_bits: u8,
        depth: u8,
        _faults: &[Fault],
    ) -> Result<(), Fault> {
        let full = validate_depth(depth)?;
        if full != self.max_sample {
            return Err(Fault::new(ErrorKind::Dimensions, Stage::Output, "sink depth disagrees with delivery depth")
                .in_band(band.ordinal));
        }
        self.commit(band, rect, Some(samples), Some(known_bits))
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

fn write_bit_header(writer: &mut impl Write, window: Rect) -> Result<(), Fault> {
    write!(writer, "P5\n{} {}\n255\n", window.width(), window.height()).map_err(output_fault)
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
