use std::io::{Read, Seek, Write};

use crate::decode::{Archive, AuditReport};
use crate::encode::{encode, encode_variable, EncodeOptions, EncodeReport};
use crate::format::{Fault, Geometry, Rect};

use super::{Canvas, Recovered, RecoveryPolicy};

#[derive(Debug, Clone)]
pub struct RepackOptions {
    pub window: Option<Rect>,
    pub fill: u8,
    pub policy: RecoveryPolicy,
    pub encode: EncodeOptions,
    pub band_heights: Option<Vec<u16>>,
}

impl Default for RepackOptions {
    fn default() -> Self {
        Self {
            window: None,
            fill: 0,
            policy: RecoveryPolicy::RequireComplete,
            encode: EncodeOptions::default(),
            band_heights: None,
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
        let depth = self.source.audit.geometry.depth();
        match &self.options.band_heights {
            Some(heights) => Geometry::from_heights(bounds.width(), bounds.height(), depth, heights),
            None => Geometry::new(bounds.width(), bounds.height(), depth, self.options.encode.band_rows),
        }
    }

    pub fn can_publish(&self) -> bool {
        self.options.policy == RecoveryPolicy::FillHoles || self.source.audit.is_clean()
    }

    pub fn encode_into<W: Write + Seek>(&self, output: &mut W) -> Result<EncodeReport, Fault> {
        if self.options.policy == RecoveryPolicy::RequireComplete {
            self.source.image.require_complete()?;
        }
        match &self.options.band_heights {
            Some(heights) => encode_variable(&self.source.image, output, self.options.encode, heights),
            None => encode(&self.source.image, output, self.options.encode),
        }
    }

    pub fn into_recovered(self) -> Recovered {
        self.source
    }
}
