mod coverage;
mod error;
mod geometry;
mod hash;
mod wire;

pub use coverage::{
    coverage_section_bytes, decode_row, encode_row, CoverageFault, RowProvenance, COVERAGE_ROW_BYTES,
};
pub(crate) use coverage::fault_run;
pub use error::{ErrorKind, Fault, Stage};
pub use geometry::{BandGeometry, BandRange, Geometry, Rect};
pub use hash::{checksum, Checksum};
pub use wire::{
    BandHeader, Codec, Entry, Header, PlaneDescriptor, BAND_HEADER_BYTES, DIRECTORY_ENTRY_BYTES,
    HEADER_BYTES, PLANE_DESCRIPTOR_BYTES,
};
