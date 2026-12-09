use std::io::{Read, Seek};

use crate::format::{
    coverage_section_bytes, decode_row, CoverageFault, Fault, Header, Rect, RowProvenance, Stage,
    COVERAGE_ROW_BYTES,
};
use crate::meter::{InputKind, Meter};

use super::Source;

/// Per-row provenance stored in a version 2 archive. Unreadable or invalid
/// records become `Unconfirmed` runs so a caller can report exactly which rows
/// cannot be trusted while still using the rest of the archive.
#[derive(Debug, Clone)]
pub struct CoverageTable {
    provenance: Vec<RowProvenance>,
    faults: Vec<CoverageFault>,
    present: bool,
}

impl CoverageTable {
    pub(crate) fn absent(height: u32) -> Self {
        Self {
            provenance: vec![RowProvenance::Known; height as usize],
            faults: Vec::new(),
            present: false,
        }
    }

    pub(crate) fn read<R: Read + Seek>(
        source: &mut Source<R>,
        meter: &Meter,
        header: Header,
    ) -> Result<Self, Fault> {
        let height = header.geometry.height() as usize;
        if !header.has_coverage() {
            return Ok(Self::absent(header.geometry.height()));
        }
        let mut provenance = Vec::new();
        provenance
            .try_reserve_exact(height)
            .map_err(|_| Fault::allocation(Stage::Coverage, height * std::mem::size_of::<RowProvenance>()))?;
        provenance.resize(height, RowProvenance::Unconfirmed);

        let start = header.coverage_offset();
        let total = coverage_section_bytes(header.geometry.height());
        let available = source.len().saturating_sub(start).min(total);
        let records = (available / COVERAGE_ROW_BYTES) as usize;

        let mut record_bytes = Vec::new();
        record_bytes
            .try_reserve_exact(records * COVERAGE_ROW_BYTES as usize)
            .map_err(|_| Fault::allocation(Stage::Coverage, records * COVERAGE_ROW_BYTES as usize))?;
        record_bytes.resize(records * COVERAGE_ROW_BYTES as usize, 0);
        if !record_bytes.is_empty() {
            source
                .read_at(start, &mut record_bytes, meter, InputKind::Coverage, Stage::Coverage)
                .map_err(|fault| fault.in_row(0))?;
        }

        let mut details: Vec<Option<&'static str>> = Vec::new();
        details
            .try_reserve_exact(height)
            .map_err(|_| Fault::allocation(Stage::Coverage, height * std::mem::size_of::<Option<&'static str>>()))?;
        details.resize(height, None);

        for (index, record) in record_bytes.chunks_exact(COVERAGE_ROW_BYTES as usize).enumerate() {
            let bytes: &[u8; 5] = record.try_into().expect("coverage record size");
            match decode_row(bytes) {
                Ok(state) => provenance[index] = state,
                Err(detail) => details[index] = Some(detail),
            }
        }
        if available < total {
            for slot in details.iter_mut().skip(records) {
                *slot = Some("coverage section is truncated");
            }
        }

        let faults = collect_faults(&provenance, &details, start);
        Ok(Self { provenance, faults, present: true })
    }

    pub fn present(&self) -> bool {
        self.present
    }

    pub fn provenance_at(&self, y: u32) -> Option<RowProvenance> {
        self.provenance.get(y as usize).copied()
    }

    pub fn faults(&self) -> &[CoverageFault] {
        &self.faults
    }

    pub fn is_clean(&self) -> bool {
        self.faults.is_empty()
    }

    pub fn rows(&self) -> &[RowProvenance] {
        &self.provenance
    }

    pub fn faults_in(&self, window: Rect) -> Vec<CoverageFault> {
        self.faults.iter().filter(|fault| fault.overlaps(window)).cloned().collect()
    }

    pub fn unknown_rows(&self, window: Rect) -> u32 {
        self.provenance[window.y() as usize..window.bottom() as usize]
            .iter()
            .filter(|state| !state.is_known())
            .count() as u32
    }

    pub fn unconfirmed_rows(&self, window: Rect) -> u32 {
        self.provenance[window.y() as usize..window.bottom() as usize]
            .iter()
            .filter(|state| state.is_unconfirmed())
            .count() as u32
    }
}

fn collect_faults(
    provenance: &[RowProvenance],
    details: &[Option<&'static str>],
    start: u64,
) -> Vec<CoverageFault> {
    let mut faults = Vec::new();
    let mut index = 0;
    while index < provenance.len() {
        if !provenance[index].is_unconfirmed() {
            index += 1;
            continue;
        }
        let begin = index;
        index += 1;
        while index < provenance.len() && provenance[index].is_unconfirmed() {
            index += 1;
        }
        let detail = details[begin].unwrap_or("coverage record is unreadable");
        let offset = start + begin as u64 * COVERAGE_ROW_BYTES;
        faults.push(crate::format::fault_run(begin as u32, index as u32, offset, detail));
    }
    faults
}
