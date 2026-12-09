use std::cell::RefCell;
use std::ops::{Deref, DerefMut};

use crate::format::{Fault, Stage};

use super::limits::within;
use super::Limits;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ByteCounts {
    pub header: u64,
    pub directory: u64,
    pub coverage: u64,
    pub band_checksum: u64,
    pub descriptors: u64,
    pub plane_payload: u64,
}

impl ByteCounts {
    pub fn total(self) -> u64 {
        self.header + self.directory + self.coverage + self.band_checksum + self.descriptors + self.plane_payload
    }

    fn difference(self, before: Self) -> Option<Self> {
        Some(Self {
            header: self.header.checked_sub(before.header)?,
            directory: self.directory.checked_sub(before.directory)?,
            coverage: self.coverage.checked_sub(before.coverage)?,
            band_checksum: self.band_checksum.checked_sub(before.band_checksum)?,
            descriptors: self.descriptors.checked_sub(before.descriptors)?,
            plane_payload: self.plane_payload.checked_sub(before.plane_payload)?,
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Metrics {
    pub bytes: ByteCounts,
    pub read_calls: u64,
    pub seek_calls: u64,
    pub bands_attempted: u64,
    pub bands_verified: u64,
    pub bands_rejected: u64,
    pub plane_rows_started: u64,
    pub plane_rows_completed: u64,
    pub row_packets: u64,
    pub row_bytes_rebuilt: u64,
    pub sample_bits_assembled: u64,
    pub row_cache_peak: u64,
    pub row_cache_live: u64,
    pub row_cache_allocations: u64,
    pub staging_peak: u64,
    pub staging_live: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkDelta {
    pub bytes: ByteCounts,
    pub reads: u64,
    pub seeks: u64,
    pub bands_started: u64,
    pub bands_verified: u64,
    pub bands_rejected: u64,
    pub rows_started: u64,
    pub rows_completed: u64,
    pub packets: u64,
    pub packed_bytes: u64,
    pub assembled_bits: u64,
    pub row_allocations: u64,
}

impl WorkDelta {
    pub fn ended_bands(self) -> u64 {
        self.bands_verified + self.bands_rejected
    }

    pub fn incomplete_bands(self) -> u64 {
        self.bands_started.saturating_sub(self.ended_bands())
    }

    pub fn incomplete_rows(self) -> u64 {
        self.rows_started.saturating_sub(self.rows_completed)
    }
}

impl Metrics {
    pub fn since(self, before: Self) -> Option<WorkDelta> {
        Some(WorkDelta {
            bytes: self.bytes.difference(before.bytes)?,
            reads: self.read_calls.checked_sub(before.read_calls)?,
            seeks: self.seek_calls.checked_sub(before.seek_calls)?,
            bands_started: self.bands_attempted.checked_sub(before.bands_attempted)?,
            bands_verified: self.bands_verified.checked_sub(before.bands_verified)?,
            bands_rejected: self.bands_rejected.checked_sub(before.bands_rejected)?,
            rows_started: self.plane_rows_started.checked_sub(before.plane_rows_started)?,
            rows_completed: self.plane_rows_completed.checked_sub(before.plane_rows_completed)?,
            packets: self.row_packets.checked_sub(before.row_packets)?,
            packed_bytes: self.row_bytes_rebuilt.checked_sub(before.row_bytes_rebuilt)?,
            assembled_bits: self.sample_bits_assembled.checked_sub(before.sample_bits_assembled)?,
            row_allocations: self.row_cache_allocations.checked_sub(before.row_cache_allocations)?,
        })
    }

    pub fn write_report(self, mut writer: impl std::io::Write) -> std::io::Result<()> {
        let elements = [
            ("input_bytes", self.bytes.total()),
            ("header_bytes", self.bytes.header),
            ("directory_bytes", self.bytes.directory),
            ("coverage_bytes", self.bytes.coverage),
            ("band_checksum_bytes", self.bytes.band_checksum),
            ("descriptor_bytes", self.bytes.descriptors),
            ("plane_payload_bytes", self.bytes.plane_payload),
            ("read_calls", self.read_calls),
            ("seek_calls", self.seek_calls),
            ("bands_attempted", self.bands_attempted),
            ("bands_verified", self.bands_verified),
            ("bands_rejected", self.bands_rejected),
            ("plane_rows_started", self.plane_rows_started),
            ("plane_rows_completed", self.plane_rows_completed),
            ("row_packets", self.row_packets),
            ("row_bytes_rebuilt", self.row_bytes_rebuilt),
            ("sample_bits_assembled", self.sample_bits_assembled),
            ("row_cache_peak", self.row_cache_peak),
            ("row_cache_live", self.row_cache_live),
            ("row_cache_allocations", self.row_cache_allocations),
            ("staging_peak", self.staging_peak),
            ("staging_live", self.staging_live),
        ];
        for (key, value) in elements {
            writeln!(writer, "{key}={value}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum InputKind {
    Header,
    Directory,
    Coverage,
    BandChecksum,
    Descriptors,
    PlanePayload,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum BufferKind {
    Row,
    Staging,
}

#[derive(Debug)]
pub(crate) struct Meter {
    limits: Limits,
    metrics: RefCell<Metrics>,
}

impl Meter {
    pub(crate) fn new(limits: Limits) -> Self {
        Self { limits, metrics: RefCell::new(Metrics::default()) }
    }

    pub(crate) fn limits(&self) -> Limits {
        self.limits
    }

    pub(crate) fn snapshot(&self) -> Metrics {
        *self.metrics.borrow()
    }

    pub(crate) fn readable(&self, proposed: usize) -> Result<usize, Fault> {
        let consumed = self.metrics.borrow().bytes.total();
        let allowed = self.limits.max_input_bytes - consumed;
        if allowed == 0 && proposed > 0 {
            return Err(Fault::limit("input-bytes", consumed.saturating_add(1), self.limits.max_input_bytes));
        }
        Ok((proposed as u64).min(allowed) as usize)
    }

    pub(crate) fn read_call(&self) {
        self.metrics.borrow_mut().read_calls += 1;
    }

    pub(crate) fn seek_call(&self) {
        self.metrics.borrow_mut().seek_calls += 1;
    }

    pub(crate) fn bytes_read(&self, input: InputKind, amount: usize) {
        let mut metrics = self.metrics.borrow_mut();
        let destination = match input {
            InputKind::Header => &mut metrics.bytes.header,
            InputKind::Directory => &mut metrics.bytes.directory,
            InputKind::Coverage => &mut metrics.bytes.coverage,
            InputKind::BandChecksum => &mut metrics.bytes.band_checksum,
            InputKind::Descriptors => &mut metrics.bytes.descriptors,
            InputKind::PlanePayload => &mut metrics.bytes.plane_payload,
        };
        *destination += amount as u64;
    }

    pub(crate) fn attempt_band(&self) {
        self.metrics.borrow_mut().bands_attempted += 1;
    }

    pub(crate) fn finish_band(&self, valid: bool) {
        let mut metrics = self.metrics.borrow_mut();
        if valid {
            metrics.bands_verified += 1;
        } else {
            metrics.bands_rejected += 1;
        }
    }

    pub(crate) fn start_row(&self) -> Result<(), Fault> {
        let mut metrics = self.metrics.borrow_mut();
        let requested = metrics.plane_rows_started.saturating_add(1);
        within("plane-rows", requested, self.limits.max_plane_rows)?;
        metrics.plane_rows_started = requested;
        Ok(())
    }

    pub(crate) fn complete_row(&self, bytes: usize) {
        let mut metrics = self.metrics.borrow_mut();
        metrics.plane_rows_completed += 1;
        metrics.row_bytes_rebuilt += bytes as u64;
    }

    pub(crate) fn packet(&self) -> Result<(), Fault> {
        let mut metrics = self.metrics.borrow_mut();
        let requested = metrics.row_packets.saturating_add(1);
        within("row-packets", requested, self.limits.max_row_packets)?;
        metrics.row_packets = requested;
        Ok(())
    }

    pub(crate) fn assemble(&self, bits: usize) {
        self.metrics.borrow_mut().sample_bits_assembled += bits as u64;
    }

    pub(crate) fn buffer(
        &self,
        bytes: usize,
        kind: BufferKind,
        stage: Stage,
    ) -> Result<Buffer<'_>, Fault> {
        let size = bytes as u64;
        let mut metrics = self.metrics.borrow_mut();
        let (live, limit, limit_name) = match kind {
            BufferKind::Row => (metrics.row_cache_live, self.limits.max_row_cache_bytes, "row-cache-bytes"),
            BufferKind::Staging => (metrics.staging_live, self.limits.max_stage_bytes, "staging-bytes"),
        };
        let requested = live.saturating_add(size);
        within(limit_name, requested, limit)?;

        let mut data = Vec::new();
        data.try_reserve_exact(bytes).map_err(|_| Fault::allocation(stage, bytes))?;
        data.resize(bytes, 0);
        match kind {
            BufferKind::Row => {
                metrics.row_cache_live = requested;
                metrics.row_cache_peak = metrics.row_cache_peak.max(requested);
                metrics.row_cache_allocations += 1;
            }
            BufferKind::Staging => {
                metrics.staging_live = requested;
                metrics.staging_peak = metrics.staging_peak.max(requested);
            }
        }
        Ok(Buffer { meter: self, kind, data })
    }
}

pub(crate) struct Buffer<'a> {
    meter: &'a Meter,
    kind: BufferKind,
    data: Vec<u8>,
}

impl Deref for Buffer<'_> {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl DerefMut for Buffer<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.data
    }
}

impl Drop for Buffer<'_> {
    fn drop(&mut self) {
        let mut metrics = self.meter.metrics.borrow_mut();
        let live = match self.kind {
            BufferKind::Row => &mut metrics.row_cache_live,
            BufferKind::Staging => &mut metrics.staging_live,
        };
        *live -= self.data.len() as u64;
    }
}
