use super::{checksum, BandGeometry, ErrorKind, Fault, Geometry, Stage};

pub const HEADER_BYTES: usize = 48;
pub const DIRECTORY_ENTRY_BYTES: usize = 40;
pub const BAND_HEADER_BYTES: usize = 20;
pub const PLANE_DESCRIPTOR_BYTES: usize = 20;

/// Maximum spacing between absolute anchor rows in a windowed XOR plane.
/// It never exceeds the maximum nominal band height.
pub const MAX_ANCHOR_INTERVAL: u16 = 1024;

/// Default anchor spacing for newly written version 2 windowed XOR planes.
/// A two-row window anywhere in a band rebuilds at most one anchor span plus
/// the window; the canonical 1000-row band tail keeps the reconstructed
/// neighborhood well below the 96-row acceptance bound.
pub const DEFAULT_ANCHOR_INTERVAL: u16 = 96;

const MAGIC: &[u8; 8] = b"BITCNPY\n";
const BAND_MAGIC: &[u8; 4] = b"BNDC";
const VERSION_V1: u16 = 1;
const VERSION_V2: u16 = 2;

/// Archive format generation.
///
/// Version 1 uses the original whole-band checksum preflight and sequential
/// XOR chains from the first row. Version 2 adds the windowed XOR anchor
/// codec ([`Codec::XorAnchor`]) with a row index and per-record checksums, so
/// a small window only rebuilds its dependency neighborhood and corrupted
/// records are isolated to the rows that depend on them.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatVersion {
    V1 = VERSION_V1,
    V2 = VERSION_V2,
}

impl FormatVersion {
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    pub fn from_wire(value: u16) -> Option<Self> {
        match value {
            VERSION_V1 => Some(Self::V1),
            VERSION_V2 => Some(Self::V2),
            _ => None,
        }
    }
}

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
pub struct Header {
    pub geometry: Geometry,
    pub directory_offset: u64,
    pub directory_size: u64,
    pub version: FormatVersion,
}

impl Header {
    pub fn new(geometry: Geometry) -> Self {
        Self::new_version(geometry, FormatVersion::V1)
    }

    pub fn new_version(geometry: Geometry, version: FormatVersion) -> Self {
        Self {
            geometry,
            directory_offset: HEADER_BYTES as u64,
            directory_size: u64::from(geometry.band_count()) * DIRECTORY_ENTRY_BYTES as u64,
            version,
        }
    }

    pub fn payload_start(self) -> u64 {
        self.directory_offset + self.directory_size
    }

    pub fn entry_position(self, ordinal: u32) -> Option<u64> {
        if ordinal >= self.geometry.band_count() {
            return None;
        }
        Some(self.directory_offset + u64::from(ordinal) * DIRECTORY_ENTRY_BYTES as u64)
    }

    pub fn encode(self) -> [u8; HEADER_BYTES] {
        let mut bytes = [0u8; HEADER_BYTES];
        bytes[..8].copy_from_slice(MAGIC);
        bytes[8..10].copy_from_slice(&self.version.as_u16().to_le_bytes());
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

    pub fn parse(bytes: &[u8; HEADER_BYTES]) -> Result<Self, Fault> {
        if &bytes[..8] != MAGIC {
            return Err(Fault::new(ErrorKind::Signature, Stage::Header, "unknown archive signature").at(0));
        }
        if checksum(&bytes[..44]) != u32_at(bytes, 44) {
            return Err(Fault::new(ErrorKind::Checksum, Stage::Header, "header checksum differs").at(44));
        }
        let version = FormatVersion::from_wire(u16_at(bytes, 8)).ok_or_else(|| {
            Fault::new(ErrorKind::UnsupportedVersion, Stage::Header, "unsupported archive version").at(8)
        })?;
        if u16_at(bytes, 10) as usize != HEADER_BYTES || bytes[23] != 0 {
            return Err(Fault::new(ErrorKind::ReservedField, Stage::Header, "invalid header length or flags").at(10));
        }
        let geometry = Geometry::new(u32_at(bytes, 12), u32_at(bytes, 16), bytes[22], u16_at(bytes, 20))?;
        let expected = Self::new(geometry);
        if u32_at(bytes, 24) != geometry.band_count() {
            return Err(Fault::new(ErrorKind::Dimensions, Stage::Header, "band count disagrees with height").at(24));
        }
        if u64_at(bytes, 28) != expected.directory_offset || u64_at(bytes, 36) != expected.directory_size {
            return Err(Fault::new(ErrorKind::PlaneLayout, Stage::Header, "version 1 requires a fixed front directory").at(28));
        }
        Ok(Self {
            geometry,
            directory_offset: expected.directory_offset,
            directory_size: expected.directory_size,
            version,
        })
    }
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

    pub fn parse(bytes: &[u8; BAND_HEADER_BYTES], entry: Entry, geometry: Geometry) -> Result<Self, Fault> {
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
    /// Windowed XOR runs with periodic absolute anchor rows, a row-index and
    /// per-record checksums. Only emitted by format version 2 archives.
    XorAnchor = 3,
}

impl Codec {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::ZeroRuns => "zero-runs",
            Self::XorRuns => "xor-runs",
            Self::XorAnchor => "xor-anchor",
        }
    }

    pub fn from_wire(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Raw),
            1 => Some(Self::ZeroRuns),
            2 => Some(Self::XorRuns),
            3 => Some(Self::XorAnchor),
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
    /// Anchor row interval for [`Codec::XorAnchor`]; zero for other codecs.
    /// Stored in the descriptor's reserved bytes 2..4.
    pub anchor_interval: u16,
}

impl PlaneDescriptor {
    pub fn encode(self) -> [u8; PLANE_DESCRIPTOR_BYTES] {
        let mut bytes = [0u8; PLANE_DESCRIPTOR_BYTES];
        bytes[0] = self.bit;
        bytes[1] = self.codec as u8;
        bytes[2..4].copy_from_slice(&self.anchor_interval.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.offset.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.length.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.stride.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.digest.to_le_bytes());
        bytes
    }

    pub fn parse(
        bytes: &[u8; PLANE_DESCRIPTOR_BYTES],
        entry: Entry,
        geometry: Geometry,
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
        let anchor_interval = u16_at(bytes, 2);
        if codec == Codec::XorAnchor {
            if !(1..=MAX_ANCHOR_INTERVAL).contains(&anchor_interval) {
                return Err(fault(
                    ErrorKind::ReservedField,
                    2,
                    "anchor interval must be between 1 and 1024 rows",
                ));
            }
        } else if anchor_interval != 0 {
            return Err(fault(ErrorKind::ReservedField, 2, "plane flags are reserved"));
        }
        let plane = Self {
            bit,
            codec,
            offset: u32_at(bytes, 4),
            length: u32_at(bytes, 8),
            stride: u32_at(bytes, 12),
            digest: u32_at(bytes, 16),
            anchor_interval,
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
