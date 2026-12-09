use std::io::{Seek, Write};

use crate::format::{BandGeometry, ErrorKind, Fault, Geometry, Stage};
use crate::raster::SampleRows;

use super::archive::{ArchiveWriter, EncodeOptions, LayoutOrder};
use super::EncodeReport;

pub struct RowEncoder<'a, W> {
    archive: ArchiveWriter<'a, W>,
    geometry: Geometry,
    samples: Vec<u8>,
    scratch: u64,
    band_ordinal: u32,
    next_y: u32,
    failed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowProgress {
    pub next_row: u32,
    pub complete_bands: u32,
    pub pending_rows: u32,
}

impl<'a, W: Seek + Write> RowEncoder<'a, W> {
    pub fn new(
        destination: &'a mut W,
        width: u32,
        height: u32,
        depth: u8,
        options: EncodeOptions,
    ) -> Result<Self, Fault> {
        Self::with_input_reservation(destination, width, height, depth, options, 0)
    }

    pub fn with_input_reservation(
        destination: &'a mut W,
        width: u32,
        height: u32,
        depth: u8,
        options: EncodeOptions,
        input_bytes: u64,
    ) -> Result<Self, Fault> {
        let geometry = Geometry::new(width, height, depth, options.band_rows)?;
        Self::with_geometry(destination, geometry, options, input_bytes)
    }

    /// Sequential encoder for a variable-height layout. Each supplied height is a
    /// write ceiling target and the sequence must partition the full raster.
    pub fn new_variable(
        destination: &'a mut W,
        width: u32,
        height: u32,
        depth: u8,
        band_heights: &[u16],
        options: EncodeOptions,
        input_bytes: u64,
    ) -> Result<Self, Fault> {
        let geometry = Geometry::from_heights(width, height, depth, band_heights)?;
        Self::with_geometry(destination, geometry, options, input_bytes)
    }

    fn with_geometry(
        destination: &'a mut W,
        geometry: Geometry,
        options: EncodeOptions,
        input_bytes: u64,
    ) -> Result<Self, Fault> {
        if options.band_order != LayoutOrder::Forward {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::Encode, "sequential sources require forward band order"));
        }
        options.limits.check_output(geometry.pixels())?;
        let first_band = geometry.band(0).expect("a geometry always has at least one band");
        let capacity = u64::from(geometry.width()) * u64::from(first_band.rows);
        let requested = capacity.saturating_add(input_bytes);
        if requested > options.limits.max_stage_bytes {
            return Err(Fault::limit("encode-input-stage-bytes", requested, options.limits.max_stage_bytes));
        }
        let mut samples = Vec::new();
        samples.try_reserve_exact(capacity as usize).map_err(|_| Fault::allocation(Stage::Encode, capacity as usize))?;
        let scratch = samples.capacity() as u64 + input_bytes;
        let archive = ArchiveWriter::new(destination, &geometry, options)?;
        Ok(Self {
            archive,
            geometry,
            samples,
            scratch,
            band_ordinal: 0,
            next_y: 0,
            failed: false,
        })
    }

    pub fn geometry(&self) -> &Geometry {
        &self.geometry
    }

    pub fn progress(&self) -> RowProgress {
        RowProgress {
            next_row: self.next_y,
            complete_bands: self.band_ordinal,
            pending_rows: (self.samples.len() / self.geometry.width() as usize) as u32,
        }
    }

    pub fn push(&mut self, row: &[u8]) -> Result<RowProgress, Fault> {
        if self.failed {
            return Err(self.state_error("previous band failed, create a new destination to retry"));
        }
        if self.next_y == self.geometry.height() {
            return Err(self.state_error("received more rows than declared"));
        }
        let band = self.geometry.band(self.band_ordinal).expect("there are rows left to encode");
        self.validate(row, band)?;
        self.samples.extend_from_slice(row);
        self.next_y += 1;
        if self.next_y == band.end() {
            if let Err(error) = self.flush_band(band) {
                self.failed = true;
                return Err(error);
            }
        }
        Ok(self.progress())
    }

    pub fn finish(self) -> Result<EncodeReport, Fault> {
        if self.failed || self.next_y != self.geometry.height() || !self.samples.is_empty() {
            return Err(self.state_error("sequential source did not complete every row"));
        }
        self.archive.finalize()
    }

    fn validate(&self, row: &[u8], band: BandGeometry) -> Result<(), Fault> {
        if row.len() != self.geometry.width() as usize {
            return Err(Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, "new row has the wrong width")
                .in_band(band.ordinal)
                .in_row(self.next_y));
        }
        if let Some(x) = row.iter().position(|&value| value > self.geometry.sample_mask()) {
            return Err(Fault::new(ErrorKind::PixelRange, Stage::SourceRaster, format!("sample at column {x} exceeds depth"))
                .in_band(band.ordinal)
                .in_row(self.next_y));
        }
        Ok(())
    }

    fn flush_band(&mut self, band: BandGeometry) -> Result<(), Fault> {
        let view = BandInput { geometry: &self.geometry, band, rows: &self.samples };
        self.archive.write_band(&view, band, self.scratch)?;
        self.samples.clear();
        self.band_ordinal += 1;
        Ok(())
    }

    fn state_error(&self, detail: &str) -> Fault {
        Fault::new(ErrorKind::IncompleteRaster, Stage::Encode, detail).in_row(self.next_y)
    }
}

struct BandInput<'a> {
    geometry: &'a Geometry,
    band: BandGeometry,
    rows: &'a [u8],
}

impl SampleRows for BandInput<'_> {
    fn width(&self) -> u32 {
        self.geometry.width()
    }

    fn height(&self) -> u32 {
        self.geometry.height()
    }

    fn depth(&self) -> u8 {
        self.geometry.depth()
    }

    fn row(&self, y: u32) -> Result<&[u8], Fault> {
        if !(self.band.y..self.band.end()).contains(&y) {
            return Err(Fault::new(ErrorKind::Bounds, Stage::SourceRaster, "row lies outside staged band")
                .in_row(y)
                .in_band(self.band.ordinal));
        }
        let width = self.width() as usize;
        let offset = (y - self.band.y) as usize * width;
        self.rows.get(offset..offset + width).ok_or_else(|| {
            Fault::new(ErrorKind::IncompleteRaster, Stage::SourceRaster, "staged row does not exist").in_row(y)
        })
    }
}
