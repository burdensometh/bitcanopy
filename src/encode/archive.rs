use std::io::{Seek, SeekFrom, Write};

use crate::format::{checksum, BandGeometry, Entry, ErrorKind, Fault, Geometry, Header, Stage, HEADER_BYTES};
use crate::meter::Limits;
use crate::raster::SampleRows;

use super::band::{build, Compression};
use super::report::{CodecTotals, EncodeReport, WrittenBand};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LayoutOrder {
    #[default]
    Forward,
    Reverse,
}

impl LayoutOrder {
    pub(super) fn ordinal(self, physical_slot: u32, count: u32) -> u32 {
        match self {
            Self::Forward => physical_slot,
            Self::Reverse => count - physical_slot - 1,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct EncodeOptions {
    pub band_rows: u16,
    pub compression: Compression,
    pub band_order: LayoutOrder,
    pub plane_order: LayoutOrder,
    pub limits: Limits,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            band_rows: 16,
            compression: Compression::Adaptive,
            band_order: LayoutOrder::Forward,
            plane_order: LayoutOrder::Forward,
            limits: Limits::default(),
        }
    }
}

pub fn encode<S: SampleRows, W: Write + Seek>(
    source: &S,
    destination: &mut W,
    options: EncodeOptions,
) -> Result<EncodeReport, Fault> {
    let geometry = source.geometry(options.band_rows)?;
    encode_geometry(source, destination, options, geometry)
}

/// Encode with an explicit per-band row layout. Every height is between 1 and the
/// 1024-row write ceiling and the heights must partition the source raster.
pub fn encode_variable<S: SampleRows, W: Write + Seek>(
    source: &S,
    destination: &mut W,
    options: EncodeOptions,
    band_heights: &[u16],
) -> Result<EncodeReport, Fault> {
    let geometry = Geometry::from_heights(source.width(), source.height(), source.depth(), band_heights)?;
    encode_geometry(source, destination, options, geometry)
}

fn encode_geometry<S: SampleRows, W: Write + Seek>(
    source: &S,
    destination: &mut W,
    options: EncodeOptions,
    geometry: Geometry,
) -> Result<EncodeReport, Fault> {
    let mut archive = ArchiveWriter::new(destination, &geometry, options)?;
    let band_count = geometry.band_count();
    for physical in 0..band_count {
        let ordinal = options.band_order.ordinal(physical, band_count);
        let band = geometry.band(ordinal).expect("ordinal is generated from geometry");
        archive.write_band(source, band, 0)?;
    }
    archive.finalize()
}

pub(super) struct ArchiveWriter<'a, W> {
    geometry: Geometry,
    options: EncodeOptions,
    storage: Destination<'a, W>,
    bands: Vec<WrittenBand>,
    totals: CodecTotals,
    workspace_peak: u64,
    sampled_rows: u64,
}

impl<'a, W: Write + Seek> ArchiveWriter<'a, W> {
    pub(super) fn new(writer: &'a mut W, geometry: &Geometry, options: EncodeOptions) -> Result<Self, Fault> {
        let header = Header::new(geometry.clone());
        let band_count = geometry.band_count();
        options.limits.check_directory(band_count)?;
        options.limits.check_archive(header.payload_start())?;
        let mut bands = Vec::new();
        bands.try_reserve_exact(band_count as usize).map_err(|_| {
            Fault::allocation(Stage::Encode, band_count as usize * std::mem::size_of::<WrittenBand>())
        })?;
        let storage = Destination::prepare(writer, header)?;
        Ok(Self {
            geometry: geometry.clone(),
            options,
            storage,
            bands,
            totals: CodecTotals::default(),
            workspace_peak: 0,
            sampled_rows: 0,
        })
    }

    pub(super) fn write_band<S: SampleRows>(
        &mut self,
        source: &S,
        band: BandGeometry,
        stage_bytes: u64,
    ) -> Result<(), Fault> {
        let options = self.options;
        let max_stage_bytes = options.limits.max_stage_bytes.checked_sub(stage_bytes).ok_or_else(|| {
            Fault::limit("encode-input-stage-bytes", stage_bytes, options.limits.max_stage_bytes).in_band(band.ordinal)
        })?;
        let limits = Limits { max_stage_bytes, ..options.limits };
        let built = build(source, &self.geometry, band, options.compression, options.plane_order, limits)?;
        let entry = Entry {
            band,
            offset: self.storage.end,
            length: built.data.len() as u64,
            digest: checksum(&built.data),
        };
        self.storage.append(entry, &built.data, options.limits)?;
        for plane in built.planes.iter().flatten() {
            self.totals.add(plane.codec);
        }
        let total_workspace = built.workspace + stage_bytes;
        self.workspace_peak = self.workspace_peak.max(total_workspace);
        self.sampled_rows += built.sampled_rows;
        self.bands.push(WrittenBand {
            entry,
            workspace_bytes: total_workspace,
            sampled_rows: built.sampled_rows,
            planes: built.planes,
        });
        Ok(())
    }

    pub(super) fn finalize(mut self) -> Result<EncodeReport, Fault> {
        self.bands.sort_unstable_by_key(|band| band.entry.band.ordinal);
        let mut ordinals = self.bands.iter().map(|band| band.entry.band.ordinal);
        if !ordinals.by_ref().eq(0..self.geometry.band_count()) {
            return Err(Fault::new(ErrorKind::IncompleteRaster, Stage::Encode, "archive did not receive one band per slot"));
        }
        let directory_bytes = self.storage.header.directory_size;
        let archive_bytes = self.storage.finalize(self.bands.iter().map(|band| band.entry))?;
        Ok(EncodeReport {
            geometry: self.geometry,
            archive_bytes,
            directory_bytes,
            codec_totals: self.totals,
            workspace_peak: self.workspace_peak,
            sampled_rows: self.sampled_rows,
            bands: self.bands,
        })
    }
}

struct Destination<'a, W> {
    writer: &'a mut W,
    header: Header,
    end: u64,
}

impl<'a, W: Write + Seek> Destination<'a, W> {
    fn prepare(writer: &'a mut W, header: Header) -> Result<Self, Fault> {
        let size = writer.seek(SeekFrom::End(0)).map_err(output_fault)?;
        if size != 0 {
            return Err(Fault::new(ErrorKind::OutputIo, Stage::Encode, "destination must be empty"));
        }
        let end = header.payload_start();
        write_zeros(writer, end)?;
        Ok(Self { writer, header, end })
    }

    fn append(&mut self, entry: Entry, payload: &[u8], limits: Limits) -> Result<(), Fault> {
        let end = entry.end().ok_or_else(|| Fault::new(ErrorKind::Overflow, Stage::Encode, "archive offset overflow"))?;
        limits.check_archive(end).map_err(|fault| fault.in_band(entry.band.ordinal))?;
        self.writer.write_all(payload)
            .map_err(|error| output_fault(error).at(entry.offset).in_band(entry.band.ordinal))?;
        self.end = end;
        Ok(())
    }

    fn finalize(self, entries: impl Iterator<Item = Entry>) -> Result<u64, Fault> {
        seek_to(self.writer, HEADER_BYTES as u64)?;
        for entry in entries {
            self.writer.write_all(&entry.encode())
                .map_err(|error| output_fault(error).in_band(entry.band.ordinal))?;
        }
        seek_to(self.writer, 0)?;
        self.writer.write_all(&self.header.encode()).map_err(output_fault)?;
        seek_to(self.writer, self.end)?;
        self.writer.flush().map_err(output_fault)?;
        Ok(self.end)
    }
}

fn write_zeros(writer: &mut impl Write, mut remaining: u64) -> Result<(), Fault> {
    let block = [0; 8192];
    while remaining > 0 {
        let count = remaining.min(block.len() as u64) as usize;
        writer.write_all(&block[..count]).map_err(output_fault)?;
        remaining -= count as u64;
    }
    Ok(())
}

fn seek_to(writer: &mut impl Seek, offset: u64) -> Result<(), Fault> {
    let actual = writer.seek(SeekFrom::Start(offset)).map_err(output_fault)?;
    if actual != offset {
        return Err(Fault::new(ErrorKind::OutputIo, Stage::Encode, "destination refused the required position").at(offset));
    }
    Ok(())
}

fn output_fault(error: std::io::Error) -> Fault {
    Fault::io(Stage::Encode, error)
}
