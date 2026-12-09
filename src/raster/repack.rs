use std::io::{Read, Seek, Write};

use crate::decode::{Archive, AuditReport};
use crate::encode::{encode, EncodeOptions, EncodeReport};
use crate::format::{ErrorKind, Fault, Geometry, Rect, Stage};

use super::{Canvas, Recovered, RecoveryPolicy, SampleRows};

#[derive(Debug, Clone, Copy)]
pub struct RepackOptions {
    pub window: Option<Rect>,
    pub fill: u8,
    pub policy: RecoveryPolicy,
    pub encode: EncodeOptions,
    /// Depth of the published archive. `None` keeps the source archive's depth.
    pub target_depth: Option<u8>,
}

impl Default for RepackOptions {
    fn default() -> Self {
        Self {
            window: None,
            fill: 0,
            policy: RecoveryPolicy::RequireComplete,
            encode: EncodeOptions::default(),
            target_depth: None,
        }
    }
}

/// Result of checking whether every *verified* source sample survives a move
/// to a shallower depth. Hole pixels are reported separately: their value is
/// only a provisional fill and can never certify the archive as lossless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepthFit {
    pub source_depth: u8,
    pub target_depth: u8,
    /// Verified pixels whose real high bits do not fit the target depth.
    pub overflow_pixels: usize,
    /// Pixels that could not be read from the source and therefore could not
    /// be checked at all.
    pub unverifiable_pixels: usize,
    /// First verified pixel that loses high bits, in source coordinates.
    pub first_overflow: Option<(u32, u32)>,
    /// First pixel whose source value is unavailable, in source coordinates.
    pub first_unverifiable: Option<(u32, u32)>,
}

impl DepthFit {
    pub const fn is_lossless(&self) -> bool {
        self.overflow_pixels == 0
    }

    pub const fn is_certified(&self) -> bool {
        self.is_lossless() && self.unverifiable_pixels == 0
    }
}

#[derive(Debug)]
pub struct PreparedRepack {
    options: RepackOptions,
    source: Recovered,
    depth_fit: Option<DepthFit>,
}

impl PreparedRepack {
    pub fn read<R: Read + Seek>(origin: &mut Archive<R>, options: RepackOptions) -> Result<Self, Fault> {
        let bounds = options.window.unwrap_or_else(|| origin.geometry().full_rect());
        let source = origin.extract(bounds, options.fill)?;
        let result = Self { options, source, depth_fit: None };
        result.output_geometry()?;
        let result = result.audit_depth()?;
        Ok(result)
    }

    pub fn audit(&self) -> &AuditReport {
        &self.source.audit
    }

    pub fn canvas(&self) -> &Canvas {
        &self.source.image
    }

    /// Depth-reduction evidence for this window. `None` when the source depth
    /// is inherited unchanged.
    pub fn depth_fit(&self) -> Option<&DepthFit> {
        self.depth_fit.as_ref()
    }

    pub fn output_geometry(&self) -> Result<Geometry, Fault> {
        let bounds = self.source.image.window();
        let depth = self.options.target_depth.unwrap_or(self.source.audit.geometry.depth());
        Geometry::new(bounds.width(), bounds.height(), depth, self.options.encode.band_rows)
    }

    pub fn can_publish(&self) -> bool {
        self.options.policy == RecoveryPolicy::FillHoles || self.source.audit.is_clean()
    }

    pub fn encode_into<W: Write + Seek>(&self, output: &mut W) -> Result<EncodeReport, Fault> {
        if self.options.policy == RecoveryPolicy::RequireComplete {
            self.source.image.require_complete()?;
        }
        let geometry = self.output_geometry()?;
        if geometry.depth() == self.source.audit.geometry.depth() {
            return encode(&self.source.image, output, self.options.encode);
        }
        let adapted = DepthCanvas { canvas: &self.source.image, depth: geometry.depth() };
        encode(&adapted, output, self.options.encode)
    }

    /// Verify that every confirmed source sample is representable at the
    /// requested depth. A confirmed overflow is a hard error reported at the
    /// first affected source coordinate, before any output is created. Holes
    /// never count as evidence: they are recorded for the caller to disclose.
    fn audit_depth(mut self) -> Result<Self, Fault> {
        let Some(target_depth) = self.options.target_depth else {
            return Ok(self);
        };
        let source_depth = self.source.audit.geometry.depth();
        if target_depth >= source_depth {
            return Err(Fault::new(
                ErrorKind::Dimensions,
                Stage::Assemble,
                format!("target depth {target_depth} must be shallower than source depth {source_depth}"),
            ));
        }
        let target_mask = super::validate_depth(target_depth)?;
        if self.source.image.fill() > target_mask {
            return Err(Fault::new(
                ErrorKind::PixelRange,
                Stage::Assemble,
                format!("fill sample {} exceeds target depth {target_depth}", self.source.image.fill()),
            ));
        }
        let window = self.source.image.window();
        let width = window.width();
        let mut fit = DepthFit {
            source_depth,
            target_depth,
            overflow_pixels: 0,
            unverifiable_pixels: 0,
            first_overflow: None,
            first_unverifiable: None,
        };
        for (row_index, coverage) in self.source.image.coverage().iter().enumerate() {
            let local_y = row_index as u32;
            let source_y = window.y() + local_y;
            let start = row_index * width as usize;
            let row = &self.source.image.pixels()[start..start + width as usize];
            if coverage.is_verified() {
                if let Some(local_x) = row.iter().position(|&sample| sample > target_mask) {
                    let source_x = window.x() + local_x as u32;
                    fit.overflow_pixels += 1;
                    fit.first_overflow.get_or_insert((source_x, source_y));
                    return Err(Fault::new(
                        ErrorKind::PixelRange,
                        Stage::Assemble,
                        format!(
                            "verified sample {} at x={} y={} does not fit depth {} (source depth {})",
                            row[local_x], source_x, source_y, target_depth, source_depth,
                        ),
                    )
                    .in_row(source_y));
                }
            } else {
                fit.unverifiable_pixels += width as usize;
                fit.first_unverifiable.get_or_insert((window.x(), source_y));
            }
        }
        self.depth_fit = Some(fit);
        Ok(self)
    }

    pub fn into_recovered(self) -> Recovered {
        self.source
    }
}

/// Presents a verified canvas under a shallower depth. Only samples that pass
/// the `DepthFit` check reach the encoder, so every published value is exact;
/// no sample is masked or rescaled.
struct DepthCanvas<'a> {
    canvas: &'a Canvas,
    depth: u8,
}

impl SampleRows for DepthCanvas<'_> {
    fn width(&self) -> u32 {
        self.canvas.window().width()
    }

    fn height(&self) -> u32 {
        self.canvas.window().height()
    }

    fn depth(&self) -> u8 {
        self.depth
    }

    fn row(&self, y: u32) -> Result<&[u8], Fault> {
        self.canvas.row(y)
    }
}
