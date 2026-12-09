mod catalog;
mod consistency;
mod coverage;
mod layout;
mod transport;
mod window;

pub use catalog::{Catalog, DirectorySlot, SlotStatus};
pub use consistency::DirectorySummary;
pub use coverage::CoverageTable;
pub use window::{PhysicalRegions, ReadRegion, WindowBand, WindowBands, WindowEstimate, WindowPlan};
pub use layout::{CoverageSummary, LayoutGap, PhysicalSpan};

pub(crate) use transport::Source;
