use super::{checksum, BandGeometry, ErrorKind, Fault, Geometry, Stage};
use super::geometry::MAX_BAND_ROWS;

pub const HEADER_BYTES: usize = 48;
pub const DIRECTORY_ENTRY_BYTES: usize = 40;
pub const BAND_HEADER_BYTES: usize = 20;
pub const PLANE_DESCRIPTOR_BYTES: usize = 20;

const MAGIC: &[u8; 8] = b"BITCNPY\n";
const BAND_MAGIC: &[u8; 4] = b"BNDC";
const VERSION_1: u16 = 1;
const VERSION_2: u16 = 2;
/// Nominal band height recorded in a version 2 header of a variable-height archive.
const VARIABLE_NOMINAL: u16 = 0;

fn u16_at(bytes: &[u8], start: usize) -> u16 {
    u16::from_le_bytes(bytes[start..start + 2].try_into().expect("wire record field"))
}

fn u32_at(bytes: &[u8], start: usize) -> u32 {
    u32::from_le_bytes(bytes[start..start + 4].try_into().expect("wire record field"))
}

fn u64_at(bytes: &[u8], start: usize) -> u64 {
    u64::from_le_bytes(bytes[start..start + 8].try_into().expect("wire record field"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireHeader {
    pub width: u32,
    pub height: u32,
    pub depth: u8,
    pub nominal_band_rows: u16,
    pub version: u16,
    pub band_count: u32,
    pub directory_offset: u64,
    pub directory_size: u64,
}

impl WireHeader {
    pub const fn variable(self) -> bool {
        self.version == VERSION_2 && self.nominal_band_rows == VARIABLE_NOMINAL
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub geometry: Geometry,
    pub directory_offset: u64,
    pub directory_size: u64,
}

impl Header {
    pub fn new(geometry: Geometry) -> Self {
        let band_count = geometry.band_count();
        Self {
            geometry,
            directory_offset: HEADER_BYTES as u64,
            directory_size: u64::from(band_count) * DIRECTORY_ENTRY_BYTES as u64,
        }
    }

    pub fn payload_start(&self) -> u64 {
        self.directory_offset + self.directory_size
    }

    pub fn entry_position(&self, ordinal: u32) -> Option<u64> {
        if ordinal >= self.geometry.band_count() {
            return None;
        }
        Some(self.directory_offset + u64::from(ordinal) * DIRECTORY_ENTRY_BYTES as u64)
    }

    pub fn encode(self) -> [u8; HEADER_BYTES] {
        let mut bytes = [0u8; HEADER_BYTES];
        bytes[..8].copy_from_slice(MAGIC);
        let version = if self.geometry.variable() { VERSION_2 } else { VERSION_1 };
        bytes[8..10].copy_from_slice(&version.to_le_bytes());
        bytes[10..12].copy_from_slice(&(HEADER_BYTES as u16).to_le_bytes());
        bytes[12..16].copy_from_slice(&self.geometry.width().to_le_bytes());
        bytes[16..20].copy_from_slice(&self.geometry.height().to_le_bytes());
        bytes[20..22].copy_from_slice(&self.geometry.band_rows().to_le_bytes());
        bytes[22] = self.geometry.depth();
        bytes[24..28].copy_from_slice(&self.geometry.band_count().to_le_bytes());
        bytes[28..36].copy_from_slice(&self.directory_offset.to_le_bytes());
        bytes[36..44].copy_from_slice(&self.directory_size.to_le_bytes());
        let digest = checksum(&bytes[..44]);
        bytes[44..].copy_from_slice(&digest.to_le_bytes());
        bytes
    }

    /// Parse a version 1 fixed-height header. Variable archives are assembled by
    /// the catalog via [`parse_wire`] plus [`variable_geometry`] because their
    /// per-band extents live in the directory.
    pub fn parse(bytes: &[u8; HEADER_BYTES]) -> Result<Self, Fault> {
        let wire = parse_wire(bytes)?;
        if wire.variable() {
            return Err(Fault::new(
                ErrorKind::UnsupportedVersion,
                Stage::Header,
                "variable archives require directory assembly",
            ).at(8));
        }
        let geometry = fixed_geometry(&wire)?;
        Self::from_geometry(wire, geometry)
    }

    fn from_geometry(wire: WireHeader, geometry: Geometry) -> Result<Self, Fault> {
        let header = Self::new(geometry);
        if wire.directory_offset != header.directory_offset || wire.directory_size != header.directory_size {
            return Err(Fault::new(ErrorKind::PlaneLayout, Stage::Header, "the archive requires a fixed front directory").at(28));
        }
        Ok(header)
    }

    pub(crate) fn from_wire(wire: WireHeader, geometry: Geometry) -> Result<Self, Fault> {
        Self::from_geometry(wire, geometry)
    }
}

pub(crate) fn parse_wire(bytes: &[u8; HEADER_BYTES]) -> Result<WireHeader, Fault> {
    if &bytes[..8] != MAGIC {
        return Err(Fault::new(ErrorKind::Signature, Stage::Header, "unknown archive signature").at(0));
    }
    if checksum(&bytes[..44]) != u32_at(bytes, 44) {
        return Err(Fault::new(ErrorKind::Checksum, Stage::Header, "header checksum differs").at(44));
    }
    let version = u16_at(bytes, 8);
    if !matches!(version, VERSION_1 | VERSION_2) {
        return Err(Fault::new(ErrorKind::UnsupportedVersion, Stage::Header, "only versions 1 and 2 are supported").at(8));
    }
    if u16_at(bytes, 10) as usize != HEADER_BYTES || bytes[23] != 0 {
        return Err(Fault::new(ErrorKind::ReservedField, Stage::Header, "invalid header length or flags").at(10));
    }
    let wire = WireHeader {
        width: u32_at(bytes, 12),
        height: u32_at(bytes, 16),
        depth: bytes[22],
        nominal_band_rows: u16_at(bytes, 20),
        version,
        band_count: u32_at(bytes, 24),
        directory_offset: u64_at(bytes, 28),
        directory_size: u64_at(bytes, 36),
    };
    let expected_directory = u64::from(wire.band_count) * DIRECTORY_ENTRY_BYTES as u64;
    if wire.directory_offset != HEADER_BYTES as u64 || wire.directory_size != expected_directory {
        return Err(Fault::new(ErrorKind::PlaneLayout, Stage::Header, "the archive requires a fixed front directory").at(28));
    }
    Ok(wire)
}

pub(crate) fn fixed_geometry(wire: &WireHeader) -> Result<Geometry, Fault> {
    if wire.version != VERSION_1 {
        return Err(Fault::new(
            ErrorKind::UnsupportedVersion,
            Stage::Header,
            "fixed-height archives must use version 1",
        ).at(8));
    }
    if wire.nominal_band_rows == 0 {
        return Err(Fault::new(
            ErrorKind::Dimensions,
            Stage::Header,
            "version 1 archives require a fixed, non-zero nominal band height",
        ).at(20));
    }
    let geometry = Geometry::new(wire.width, wire.height, wire.depth, wire.nominal_band_rows)?;
    if wire.band_count != geometry.band_count() {
        return Err(Fault::new(ErrorKind::Dimensions, Stage::Header, "band count disagrees with height").at(24));
    }
    Ok(geometry)
}

/// Validate per-band extents parsed from a variable archive's directory and assemble
/// the geometry. The extents must tile the raster contiguously in ordinal order and
/// honour the per-band write ceiling of 1024 rows.
pub(crate) fn variable_geometry(wire: &WireHeader, bands: &[SlotEntry]) -> Result<Geometry, Fault> {
    if !wire.variable() {
        return Err(Fault::new(
            ErrorKind::UnsupportedVersion,
            Stage::Header,
            "variable geometry requires a version 2 header",
        ).at(8));
    }
    if bands.len() as u32 != wire.band_count {
        return Err(Fault::new(
            ErrorKind::Dimensions,
            Stage::Directory,
            "directory slot count disagrees with the header band count",
        ).at(24));
    }
    let mut heights = Vec::new();
    heights.try_reserve_exact(bands.len()).map_err(|_| {
        Fault::allocation(Stage::Directory, bands.len() * std::mem::size_of::<u16>())
    })?;
    let mut expected_y = 0u32;
    for (ordinal, slot) in bands.iter().enumerate() {
        if slot.ordinal != ordinal as u32 {
            return Err(Fault::new(
                ErrorKind::DirectoryIdentity,
                Stage::Directory,
                "directory entries must appear at their ordinal",
            ).in_band(ordinal as u32));
        }
        if slot.y != expected_y {
            return Err(Fault::new(
                ErrorKind::Dimensions,
                Stage::Directory,
                format!(
                    "band {ordinal} starts at row {} but the contiguous layout expects {expected_y}",
                    slot.y
                ),
            ).in_band(ordinal as u32));
        }
        if slot.rows == 0 || u32::from(slot.rows) > u32::from(MAX_BAND_ROWS) {
            return Err(Fault::new(
                ErrorKind::Dimensions,
                Stage::Directory,
                "each band must own between 1 and 1024 rows",
            ).in_band(ordinal as u32));
        }
        expected_y = expected_y.checked_add(u32::from(slot.rows)).ok_or_else(|| {
            Fault::new(ErrorKind::Overflow, Stage::Directory, "band extents overflow the address space")
        })?;
        heights.push(slot.rows);
    }
    if expected_y != wire.height {
        return Err(Fault::new(
            ErrorKind::Dimensions,
            Stage::Directory,
            format!("directory extents cover {expected_y} rows but the header declares {}", wire.height),
        ));
    }
    Geometry::from_heights(wire.width, wire.height, wire.depth, &heights)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlotEntry {
    pub ordinal: u32,
    pub y: u32,
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub band: BandGeometry,
    pub offset: u64,
    pub length: u64,
    pub digest: u32,
}

impl Entry {
    pub fn end(self) -> Option<u64> {
        self.offset.checked_add(self.length)
    }

    pub fn encode(self) -> [u8; DIRECTORY_ENTRY_BYTES] {
        let mut bytes = [0u8; DIRECTORY_ENTRY_BYTES];
        bytes[0..4].copy_from_slice(&self.band.y.to_le_bytes());
        bytes[4..6].copy_from_slice(&self.band.rows.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.offset.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.length.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.digest.to_le_bytes());
        bytes[32..36].copy_from_slice(&self.band.ordinal.to_le_bytes());
        let digest = checksum(&bytes[..36]);
        bytes[36..40].copy_from_slice(&digest.to_le_bytes());
        bytes
    }

    pub fn parse(bytes: &[u8; DIRECTORY_ENTRY_BYTES], position: u64, band: BandGeometry) -> Result<Self, Fault> {
        let fault = |kind, field, detail| Fault::new(kind, Stage::Directory, detail)
            .at(position + field)
            .in_band(band.ordinal);
        if checksum(&bytes[..36]) != u32_at(bytes, 36) {
            return Err(fault(ErrorKind::Checksum, 36, "directory entry checksum differs"));
        }
        if u16_at(bytes, 6) != 0 || u32_at(bytes, 28) != 0 {
            return Err(fault(ErrorKind::ReservedField, 6, "directory entry has reserved fields set"));
        }
        if u32_at(bytes, 0) != band.y || u16_at(bytes, 4) != band.rows || u32_at(bytes, 32) != band.ordinal {
            return Err(fault(ErrorKind::DirectoryIdentity, 0, "entry coordinates or ordinal disagree with its slot"));
        }
        Ok(Self {
            band,
            offset: u64_at(bytes, 8),
            length: u64_at(bytes, 16),
            digest: u32_at(bytes, 24),
        })
    }
}

/// Read the spatial identity carried inside a directory slot without consulting a
/// checksum. A damaged slot still reveals the row interval it owns, so the reader can
/// mark exactly those rows unavailable while neighbouring bands keep decoding.
pub(crate) fn slot_identity(bytes: &[u8; DIRECTORY_ENTRY_BYTES], slot_ordinal: u32) -> SlotEntry {
    SlotEntry {
        ordinal: u32_at(bytes, 32),
        y: u32_at(bytes, 0),
        rows: u16_at(bytes, 4),
    }
    .with_slot(slot_ordinal)
}

impl SlotEntry {
    /// Prefer the coordinates stored in the slot itself; a slot whose stored ordinal
    /// disagrees with its physical position falls back to the position so that every
    /// directory slot still names a unique, addressable row interval.
    fn with_slot(mut self, slot_ordinal: u32) -> Self {
        if self.ordinal != slot_ordinal {
            self.ordinal = slot_ordinal;
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BandHeader {
    pub band: BandGeometry,
    pub planes: u8,
    pub descriptors_digest: u32,
}

impl BandHeader {
    pub fn encode(self) -> [u8; BAND_HEADER_BYTES] {
        let mut bytes = [0u8; BAND_HEADER_BYTES];
        bytes[..4].copy_from_slice(BAND_MAGIC);
        bytes[4..8].copy_from_slice(&self.band.ordinal.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.band.y.to_le_bytes());
        bytes[12..14].copy_from_slice(&self.band.rows.to_le_bytes());
        bytes[14] = self.planes;
        bytes[16..20].copy_from_slice(&self.descriptors_digest.to_le_bytes());
        bytes
    }

    pub fn parse(bytes: &[u8; BAND_HEADER_BYTES], entry: Entry, geometry: &Geometry) -> Result<Self, Fault> {
        let fault = |kind, field, detail| Fault::new(kind, Stage::BandHeader, detail)
            .at(entry.offset + field)
            .in_band(entry.band.ordinal);
        if &bytes[..4] != BAND_MAGIC {
            return Err(fault(ErrorKind::Signature, 0, "unknown band signature"));
        }
        if u32_at(bytes, 4) != entry.band.ordinal || u32_at(bytes, 8) != entry.band.y || u16_at(bytes, 12) != entry.band.rows {
            return Err(fault(ErrorKind::BandIdentity, 4, "band coordinates or ordinal differ from directory"));
        }
        if bytes[14] != geometry.depth() {
            return Err(fault(ErrorKind::PlaneIdentity, 14, "band plane count must match sample depth"));
        }
        if bytes[15] != 0 {
            return Err(fault(ErrorKind::ReservedField, 15, "band flags are reserved"));
        }
        Ok(Self {
            band: entry.band,
            planes: bytes[14],
            descriptors_digest: u32_at(bytes, 16),
        })
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Raw = 0,
    ZeroRuns = 1,
    XorRuns = 2,
}

impl Codec {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::ZeroRuns => "zero-runs",
            Self::XorRuns => "xor-runs",
        }
    }

    pub fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Raw),
            1 => Some(Self::ZeroRuns),
            2 => Some(Self::XorRuns),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneDescriptor {
    pub bit: u8,
    pub codec: Codec,
    pub offset: u32,
    pub length: u32,
    pub stride: u32,
    pub digest: u32,
}

impl PlaneDescriptor {
    pub fn encode(self) -> [u8; PLANE_DESCRIPTOR_BYTES] {
        let mut bytes = [0u8; PLANE_DESCRIPTOR_BYTES];
        bytes[0] = self.bit;
        bytes[1] = self.codec as u8;
        bytes[4..8].copy_from_slice(&self.offset.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.length.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.stride.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.digest.to_le_bytes());
        bytes
    }

    pub fn parse(
        bytes: &[u8; PLANE_DESCRIPTOR_BYTES],
        entry: Entry,
        geometry: &Geometry,
        position: u64,
    ) -> Result<Self, Fault> {
        let bit = bytes[0];
        let fault = |kind, field, detail| Fault::new(kind, Stage::PlaneDescriptor, detail)
            .at(position + field)
            .in_band(entry.band.ordinal)
            .in_plane(bit);
        if bit >= geometry.depth() {
            return Err(fault(ErrorKind::PlaneIdentity, 0, "plane bit exceeds sample depth"));
        }
        let codec = Codec::from_wire(bytes[1]).ok_or_else(|| fault(ErrorKind::UnsupportedCodec, 1, "unknown plane codec"))?;
        if u16_at(bytes, 2) != 0 {
            return Err(fault(ErrorKind::ReservedField, 2, "plane flags are reserved"));
        }
        let plane = Self {
            bit,
            codec,
            offset: u32_at(bytes, 4),
            length: u32_at(bytes, 8),
            stride: u32_at(bytes, 12),
            digest: u32_at(bytes, 16),
        };
        let payload_start = BAND_HEADER_BYTES + usize::from(geometry.depth()) * PLANE_DESCRIPTOR_BYTES;
        if (plane.offset as usize) < payload_start || plane.length == 0 || plane.end() > entry.length {
            return Err(fault(ErrorKind::PlaneLayout, 4, "plane span is empty or outside the band payload"));
        }
        if plane.stride as usize != geometry.stride() {
            return Err(fault(ErrorKind::PlaneLayout, 12, "plane stride disagrees with raster width"));
        }
        if plane.codec == Codec::Raw && u64::from(plane.length) != u64::from(plane.stride) * u64::from(entry.band.rows) {
            return Err(fault(ErrorKind::PlaneLayout, 8, "raw payload length disagrees with row count"));
        }
        Ok(plane)
    }

    pub fn end(self) -> u64 {
        u64::from(self.offset) + u64::from(self.length)
    }
}
