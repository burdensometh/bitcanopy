mod error;
mod geometry;
mod hash;
mod wire;

pub use error::{ErrorKind, Fault, Stage};
pub use geometry::{BandGeometry, BandRange, Geometry, Rect};
pub use hash::{checksum, Checksum};
pub use wire::{
    BandHeader, Codec, Entry, Header, PlaneDescriptor, WireHeader, BAND_HEADER_BYTES,
    DIRECTORY_ENTRY_BYTES, HEADER_BYTES, PLANE_DESCRIPTOR_BYTES,
};
pub(crate) use wire::{
    fixed_geometry, parse_wire, slot_identity, variable_geometry, SlotEntry,
};
