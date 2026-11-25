mod catalog;
mod consistency;
mod layout;
mod transport;
mod window;

pub use catalog::{Catalog, DirectorySlot, SlotStatus};
pub use consistency::DirectorySummary;
pub use window::{PhysicalRegions, ReadRegion, WindowBand, WindowBands, WindowEstimate, WindowPlan};
pub use layout::{CoverageSummary, LayoutGap, PhysicalSpan};

pub(crate) use transport::Source;
