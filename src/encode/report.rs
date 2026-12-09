use std::io::Write;

use crate::format::{Codec, Entry, Geometry};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodecTotals {
    pub raw: u64,
    pub zero_runs: u64,
    pub xor_runs: u64,
}

impl CodecTotals {
    pub(super) fn add(&mut self, codec: Codec) {
        let target = match codec {
            Codec::Raw => &mut self.raw,
            Codec::ZeroRuns => &mut self.zero_runs,
            Codec::XorRuns => &mut self.xor_runs,
        };
        *target += 1;
    }

    pub fn plane_count(self) -> u64 {
        self.raw + self.zero_runs + self.xor_runs
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WrittenPlane {
    pub bit: u8,
    pub codec: Codec,
    pub band_offset: u32,
    pub bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenBand {
    pub entry: Entry,
    pub workspace_bytes: u64,
    pub sampled_rows: u64,
    pub(super) planes: [Option<WrittenPlane>; 8],
}

impl WrittenBand {
    pub fn planes(&self) -> impl Iterator<Item = &WrittenPlane> {
        self.planes.iter().flatten()
    }
}

#[derive(Debug, Clone)]
pub struct EncodeReport {
    pub geometry: Geometry,
    pub version: u16,
    pub archive_bytes: u64,
    pub directory_bytes: u64,
    pub coverage_bytes: u64,
    pub codec_totals: CodecTotals,
    pub workspace_peak: u64,
    pub sampled_rows: u64,
    pub bands: Vec<WrittenBand>,
}

impl EncodeReport {
    pub fn write_report(&self, mut writer: impl Write, detailed: bool) -> std::io::Result<()> {
        let size = self.geometry;
        writeln!(
            writer,
            "size={}x{} depth={} band_rows={} bands={} version={} archive_bytes={} directory_bytes={} coverage_bytes={}",
            size.width(), size.height(), size.depth(), size.band_rows(), self.bands.len(), self.version,
            self.archive_bytes, self.directory_bytes, self.coverage_bytes,
        )?;
        writeln!(
            writer,
            "raw={} zero_runs={} xor_runs={} sampled_rows={} encode_workspace_peak={}",
            self.codec_totals.raw, self.codec_totals.zero_runs, self.codec_totals.xor_runs, self.sampled_rows, self.workspace_peak,
        )?;
        if detailed {
            for band in &self.bands {
                writeln!(
                    writer,
                    "band={} y={} rows={} offset={} bytes={} checksum={:08x}",
                    band.entry.band.ordinal, band.entry.band.y, band.entry.band.rows, band.entry.offset,
                    band.entry.length, band.entry.digest,
                )?;
                for plane in band.planes() {
                    writeln!(
                        writer,
                        "band={} bit={} codec={} offset={} bytes={}",
                        band.entry.band.ordinal, plane.bit, plane.codec.name(),
                        band.entry.offset + u64::from(plane.band_offset), plane.bytes,
                    )?;
                }
            }
        }
        Ok(())
    }
}
