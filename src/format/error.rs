use std::fmt;
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Signature,
    UnsupportedVersion,
    UnsupportedCodec,
    ReservedField,
    Dimensions,
    Bounds,
    Overflow,
    Checksum,
    UnexpectedEnd,
    DirectoryIdentity,
    DirectoryConflict,
    BandIdentity,
    PlaneIdentity,
    PlaneLayout,
    RowPacket,
    RowPadding,
    TrailingData,
    PixelRange,
    InvalidRaster,
    IncompleteRaster,
    Limit,
    Allocation,
    InputIo,
    OutputIo,
}

impl ErrorKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Signature => "signature",
            Self::UnsupportedVersion => "unsupported-version",
            Self::UnsupportedCodec => "unsupported-codec",
            Self::ReservedField => "reserved-field",
            Self::Dimensions => "dimensions",
            Self::Bounds => "out-of-bounds",
            Self::Overflow => "integer-overflow",
            Self::Checksum => "checksum",
            Self::UnexpectedEnd => "unexpected-end",
            Self::DirectoryIdentity => "directory-identity",
            Self::DirectoryConflict => "directory-conflict",
            Self::BandIdentity => "band-identity",
            Self::PlaneIdentity => "plane-identity",
            Self::PlaneLayout => "plane-layout",
            Self::RowPacket => "row-packet",
            Self::RowPadding => "row-padding",
            Self::TrailingData => "trailing-data",
            Self::PixelRange => "pixel-range",
            Self::InvalidRaster => "invalid-raster",
            Self::IncompleteRaster => "incomplete-raster",
            Self::Limit => "limit",
            Self::Allocation => "allocation",
            Self::InputIo => "input-io",
            Self::OutputIo => "output-io",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Header,
    Directory,
    BandChecksum,
    BandHeader,
    PlaneDescriptor,
    PlaneRows,
    Assemble,
    Encode,
    SourceRaster,
    Output,
    Budget,
}

impl Stage {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Header => "header",
            Self::Directory => "directory",
            Self::BandChecksum => "band-checksum",
            Self::BandHeader => "band-header",
            Self::PlaneDescriptor => "plane-descriptor",
            Self::PlaneRows => "plane-rows",
            Self::Assemble => "assemble",
            Self::Encode => "encode",
            Self::SourceRaster => "source-raster",
            Self::Output => "output",
            Self::Budget => "budget",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub kind: ErrorKind,
    pub stage: Stage,
    pub offset: Option<u64>,
    pub band: Option<u32>,
    pub plane: Option<u8>,
    pub row: Option<u32>,
    /// Ordinals whose directory entries make competing claims on the same
    /// physical storage. Sorted and deduplicated so the report never depends
    /// on the order in which directory slots were visited.
    pub claimants: Vec<u32>,
    detail: String,
}

impl Fault {
    pub fn new(kind: ErrorKind, stage: Stage, detail: impl Into<String>) -> Self {
        Self {
            kind,
            stage,
            detail: detail.into(),
            offset: None,
            band: None,
            plane: None,
            row: None,
            claimants: Vec::new(),
        }
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }

    pub fn at(mut self, offset: u64) -> Self {
        self.offset = Some(offset);
        self
    }

    pub fn in_band(mut self, band: u32) -> Self {
        self.band = Some(band);
        self
    }

    pub fn in_plane(mut self, plane: u8) -> Self {
        self.plane = Some(plane);
        self
    }

    pub fn in_row(mut self, row: u32) -> Self {
        self.row = Some(row);
        self
    }

    /// Records the full set of ordinals contesting the same physical region.
    /// The list is sorted and deduplicated, making the conflict independent of
    /// directory slot order; the reported band's own ordinal is always present.
    pub fn with_claimants(mut self, mut ordinals: Vec<u32>) -> Self {
        ordinals.sort_unstable();
        ordinals.dedup();
        self.claimants = ordinals;
        self
    }

    pub fn io(stage: Stage, error: io::Error) -> Self {
        let kind = match stage {
            Stage::Encode | Stage::Output => ErrorKind::OutputIo,
            _ if error.kind() == io::ErrorKind::UnexpectedEof => ErrorKind::UnexpectedEnd,
            _ => ErrorKind::InputIo,
        };
        Self::new(kind, stage, error.to_string())
    }

    pub fn limit(name: &str, requested: u64, max: u64) -> Self {
        Self::new(
            ErrorKind::Limit,
            Stage::Budget,
            format!("{name}: requested {requested}, limit {max}"),
        )
    }

    pub(crate) fn allocation(stage: Stage, bytes: usize) -> Self {
        Self::new(
            ErrorKind::Allocation,
            stage,
            format!("could not reserve {bytes} bytes"),
        )
    }

    pub(crate) fn terminal_for_band(&self) -> bool {
        matches!(self.kind, ErrorKind::Limit | ErrorKind::Allocation)
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, format: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(format, "{}/{}", self.stage.code(), self.kind.code())?;
        if let Some(band) = self.band {
            write!(format, " band={band}")?;
        }
        if let Some(plane) = self.plane {
            write!(format, " plane={plane}")?;
        }
        if let Some(row) = self.row {
            write!(format, " row={row}")?;
        }
        if let Some(offset) = self.offset {
            write!(format, " offset={offset}")?;
        }
        if self.claimants.len() > 1 {
            write!(format, " claimants=")?;
            for (index, ordinal) in self.claimants.iter().enumerate() {
                if index > 0 {
                    write!(format, ",")?;
                }
                write!(format, "{ordinal}")?;
            }
        }
        write!(format, ": {}", self.detail)
    }
}

impl std::error::Error for Fault {}
