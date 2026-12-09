use std::io::{Read, Seek, Write};

use crate::decode::{Archive, AuditReport};
use crate::encode::{encode as encode_archive, EncodeOptions, EncodeReport};
use crate::format::{Fault, Geometry, Rect};

use super::{Canvas, Recovered, RecoveryPolicy};

#[derive(Debug, Clone, Copy)]
pub struct RepackOptions {
    pub window: Option<Rect>,
    pub fill: u8,
    pub policy: RecoveryPolicy,
    /// Save a version 2 coverage section. A repack from a source that still
    /// has unavailable or unconfirmed rows always saves it, regardless of this
    /// flag, so a cropped window keeps the same pixel provenance.
    pub save_coverage: bool,
    pub encode: EncodeOptions,
}

impl Default for RepackOptions {
    fn default() -> Self {
        Self {
            window: None,
            fill: 0,
            policy: RecoveryPolicy::RequireComplete,
            save_coverage: false,
            encode: EncodeOptions::default(),
        }
    }
}

#[derive(Debug)]
pub struct PreparedRepack {
    options: RepackOptions,
    source: Recovered,
}

impl PreparedRepack {
    pub fn read<R: Read + Seek>(origin: &mut Archive<R>, options: RepackOptions) -> Result<Self, Fault> {
        let bounds = options.window.unwrap_or_else(|| origin.geometry().full_rect());
        let source = origin.extract(bounds, options.fill)?;
        let result = Self { options, source };
        result.output_geometry()?;
        Ok(result)
    }

    pub fn audit(&self) -> &AuditReport {
        &self.source.audit
    }

    pub fn canvas(&self) -> &Canvas {
        &self.source.image
    }

    pub fn output_geometry(&self) -> Result<Geometry, Fault> {
        let bounds = self.source.image.window();
        Geometry::new(bounds.width(), bounds.height(), self.source.audit.geometry.depth(), self.options.encode.band_rows)
    }

    pub fn can_publish(&self) -> bool {
        self.options.policy == RecoveryPolicy::FillHoles || self.source.audit.is_clean()
    }

    pub fn encode_into<W: Write + Seek>(&self, output: &mut W) -> Result<EncodeReport, Fault> {
        if self.options.policy == RecoveryPolicy::RequireComplete {
            self.source.image.require_complete()?;
        }
        let mut encode = self.options.encode;
        encode.save_coverage = encode.save_coverage
            || self.options.save_coverage
            || self.source.image.unknown_rows() > 0
            || !self.source.audit.coverage_faults.is_empty();
        encode_archive(&self.source.image, output, encode)
    }

    pub fn into_recovered(self) -> Recovered {
        self.source
    }
}
