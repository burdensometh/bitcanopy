#![forbid(unsafe_code)]

pub mod decode;
pub mod directory;
pub mod encode;
pub mod format;
pub mod meter;
pub mod raster;

pub use decode::{Archive, AuditReport, BandEvent, DecodeOptions};
pub use encode::{encode, Compression, EncodeOptions, EncodeReport};
pub use format::{CoverageFault, ErrorKind, Fault, Geometry, Rect, RowProvenance, Stage};
pub use meter::{Limits, Metrics};
pub use raster::{Canvas, Raster, Recovered, RowCoverage};
