mod canvas;
mod compare;
mod coverage;
mod reband;
mod repack;
mod pgm;
mod pixels;
mod rows;
mod stream;

pub use canvas::{Canvas, RasterSink, Recovered, RecoveryPolicy, RowCoverage};
pub use compare::{CompareReport, CompareSink, ReferenceExtent, SampleMismatch};
pub use coverage::{CoverageLog, CoverageRun, CoverageTotals};
pub use reband::{reband_streaming, RepackSink, RepackStaging, StreamRepackReport};
pub use repack::{PreparedRepack, RepackOptions};
pub use pgm::{load_pgm, write_coverage_pgm, write_pgm, GrayHeader, PgmReader};
pub use pixels::{Raster, RasterView, SampleRows};
pub use rows::{compose_masks, split_masks};
pub use stream::{DeliveryStats, PgmSink};

pub(crate) use pixels::{capacity_fault, validate_depth};
pub(crate) use rows::{apply_plane_row, pack_plane_row};
