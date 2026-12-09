use std::fmt;

use super::{checksum, ErrorKind, Fault, Rect, Stage};

/// Bytes occupied by one stored coverage record: a one-byte flag and a
/// four-byte checksum over that flag.
pub const COVERAGE_ROW_BYTES: u64 = 5;

/// Provenance of one raster row as saved with a version 2 archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowProvenance {
    /// The archive asserts that the stored samples are original values.
    Known,
    /// The archive explicitly marks the row as unavailable; its stored
    /// samples are placeholders rather than original values.
    Unknown,
    /// The coverage record itself could not be validated. The stored pixels
    /// may be original or placeholder, and the archive alone cannot tell.
    Unconfirmed,
}

impl RowProvenance {
    pub const fn is_known(self) -> bool {
        matches!(self, Self::Known)
    }

    pub const fn is_unconfirmed(self) -> bool {
        matches!(self, Self::Unconfirmed)
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Known => "known",
            Self::Unknown => "unknown",
            Self::Unconfirmed => "unconfirmed",
        }
    }
}

/// A contiguous span of rows whose stored coverage failed validation. The
/// pixel bytes in this span remain readable, but the archive cannot confirm
/// whether they are original samples or placeholders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageFault {
    pub start: u32,
    pub end: u32,
    pub fault: Fault,
}

impl CoverageFault {
    pub fn rows(&self) -> u32 {
        self.end - self.start
    }

    pub fn overlaps(&self, window: Rect) -> bool {
        self.start < window.bottom() && self.end > window.y()
    }
}

impl fmt::Display for CoverageFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "rows={}..{} unconfirmed {}", self.start, self.end, self.fault)
    }
}

/// Byte length of the coverage section for a raster with `height` rows.
pub fn coverage_section_bytes(height: u32) -> u64 {
    u64::from(height) * COVERAGE_ROW_BYTES
}

/// Resolve a raw provenance flag byte to a `RowProvenance`. Any value other
/// than zero or one cannot be trusted.
pub fn provenance_from_flag(flag: u8) -> Option<RowProvenance> {
    match flag {
        1 => Some(RowProvenance::Known),
        0 => Some(RowProvenance::Unknown),
        _ => None,
    }
}

/// Encode one row's provenance record. Only `Known` and `Unknown` are ever
/// written; `Unconfirmed` is a decode-side result.
pub fn encode_row(provenance: RowProvenance) -> [u8; 5] {
    let flag = u8::from(provenance.is_known());
    let mut record = [0u8; 5];
    record[0] = flag;
    let digest = checksum(&record[..1]);
    record[1..].copy_from_slice(&digest.to_le_bytes());
    record
}

/// Validate and interpret one stored coverage record.
pub fn decode_row(record: &[u8; 5]) -> Result<RowProvenance, &'static str> {
    if u32::from_le_bytes(record[1..5].try_into().expect("coverage record size")) != checksum(&record[..1]) {
        return Err("coverage record checksum differs");
    }
    provenance_from_flag(record[0]).ok_or("coverage record flag is not zero or one")
}

pub(crate) fn fault_run(start: u32, end: u32, offset: u64, detail: &str) -> CoverageFault {
    CoverageFault {
        start,
        end,
        fault: Fault::new(ErrorKind::Coverage, Stage::Coverage, detail).at(offset).in_row(start),
    }
}
