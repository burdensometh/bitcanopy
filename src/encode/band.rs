use crate::format::{
    checksum, BandGeometry, BandHeader, Codec, ErrorKind, Fault, FormatVersion, Geometry,
    PlaneDescriptor, Stage, BAND_HEADER_BYTES, PLANE_DESCRIPTOR_BYTES,
};
use crate::meter::Limits;
use crate::raster::{pack_plane_row, SampleRows};

use super::anchor::{anchor_payload_length, write_anchor_payload};
use super::archive::LayoutOrder;
use super::packets::{packed_size, write_packed};
use super::report::WrittenPlane;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Compression {
    #[default]
    Adaptive,
    Raw,
    ZeroRuns,
    XorRuns,
}

impl Compression {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Adaptive => "adaptive",
            Self::Raw => "raw",
            Self::ZeroRuns => "zero-runs",
            Self::XorRuns => "xor-runs",
        }
    }
}

pub(super) struct BuiltBand {
    pub(super) data: Vec<u8>,
    pub(super) planes: [Option<WrittenPlane>; 8],
    pub(super) workspace: u64,
    pub(super) sampled_rows: u64,
}

#[derive(Debug, Clone, Copy)]
struct Plan {
    bit: u8,
    codec: Codec,
    length: usize,
    anchor_interval: u16,
}

pub(super) fn build<S: SampleRows>(
    source: &S,
    geometry: Geometry,
    band: BandGeometry,
    compression: Compression,
    order: LayoutOrder,
    limits: Limits,
    format: FormatVersion,
    anchor_interval: u16,
) -> Result<BuiltBand, Fault> {
    let stamp = |fault: Fault| fault.in_band(band.ordinal);
    let mut scratch = Scratch::new(geometry, limits).map_err(stamp)?;
    let mut plans = [None; 8];
    let prefix = BAND_HEADER_BYTES + usize::from(geometry.depth()) * PLANE_DESCRIPTOR_BYTES;
    let mut capacity = prefix;
    for physical in 0..geometry.depth() {
        let bit = order.ordinal(u32::from(physical), u32::from(geometry.depth())) as u8;
        let plan = estimate(
            source,
            geometry,
            band,
            bit,
            compression,
            format,
            anchor_interval,
            &mut scratch,
        )
        .map_err(stamp)?;
        capacity += plan.length;
        plans[usize::from(physical)] = Some(plan);
    }
    limits.check_band(capacity as u64).map_err(stamp)?;
    let workspace = (scratch.bytes() + capacity) as u64;
    check_staging(workspace, limits).map_err(stamp)?;
    let mut data = allocated(capacity).map_err(stamp)?;
    data.resize(prefix, 0);

    let mut planes = [None; 8];
    for (index, plan) in plans.into_iter().flatten().enumerate() {
        let start = data.len();
        write_plane(source, geometry, band, plan, &mut scratch, &mut data)
            .map_err(|fault| stamp(fault).in_plane(plan.bit))?;
        let descriptor = PlaneDescriptor {
            bit: plan.bit,
            codec: plan.codec,
            offset: start as u32,
            length: plan.length as u32,
            stride: geometry.stride() as u32,
            digest: checksum(&data[start..]),
            anchor_interval: plan.anchor_interval,
        };
        let slot = BAND_HEADER_BYTES + index * PLANE_DESCRIPTOR_BYTES;
        data[slot..slot + PLANE_DESCRIPTOR_BYTES].copy_from_slice(&descriptor.encode());
        planes[usize::from(plan.bit)] = Some(WrittenPlane {
            bit: plan.bit,
            codec: plan.codec,
            band_offset: descriptor.offset,
            bytes: descriptor.length,
        });
    }

    let leading = BandHeader {
        band,
        planes: geometry.depth(),
        descriptors_digest: checksum(&data[BAND_HEADER_BYTES..prefix]),
    };
    data[..BAND_HEADER_BYTES].copy_from_slice(&leading.encode());
    let passes = if compression == Compression::Raw { 1 } else { 2 };
    let sampled_rows = u64::from(band.rows) * u64::from(geometry.depth()) * passes;
    Ok(BuiltBand { data, planes, workspace, sampled_rows })
}

fn check_staging(size: u64, limits: Limits) -> Result<(), Fault> {
    if size > limits.max_stage_bytes {
        return Err(Fault::limit("encode-workspace-bytes", size, limits.max_stage_bytes));
    }
    Ok(())
}

struct Scratch {
    packed: Vec<u8>,
    prior: Vec<u8>,
    delta: Vec<u8>,
}

impl Scratch {
    fn new(geometry: Geometry, limits: Limits) -> Result<Self, Fault> {
        let stride = geometry.stride();
        check_staging(stride as u64 * 3, limits)?;
        let packed = zero_row(stride)?;
        let prior = zero_row(stride)?;
        let delta = zero_row(stride)?;
        Ok(Self { packed, prior, delta })
    }

    fn bytes(&self) -> usize {
        self.packed.len() + self.prior.len() + self.delta.len()
    }

    fn start(&mut self) {
        self.prior.fill(0);
    }

    fn fold_delta(&mut self) {
        for ((delta, prior), &current) in self.delta.iter_mut().zip(&mut self.prior).zip(&self.packed) {
            *delta = current ^ *prior;
            *prior = current;
        }
    }
}

fn zero_row(stride: usize) -> Result<Vec<u8>, Fault> {
    let mut row = allocated(stride)?;
    row.resize(stride, 0);
    Ok(row)
}

fn allocated(bytes: usize) -> Result<Vec<u8>, Fault> {
    let mut data = Vec::new();
    data.try_reserve_exact(bytes).map_err(|_| Fault::allocation(Stage::Encode, bytes))?;
    Ok(data)
}

fn sample<S: SampleRows>(
    source: &S,
    geometry: Geometry,
    y: u32,
    bit: u8,
    scratch: &mut Scratch,
) -> Result<(), Fault> {
    let row = source.row(y)?;
    if row.len() != geometry.width() as usize {
        return Err(Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, "row source returned the wrong width").in_row(y));
    }
    let max = geometry.sample_mask();
    if let Some(x) = row.iter().position(|&value| value > max) {
        return Err(Fault::new(
            ErrorKind::PixelRange,
            Stage::SourceRaster,
            format!("sample at column {x} exceeds depth"),
        ).in_row(y));
    }
    pack_plane_row(row, bit, &mut scratch.packed);
    Ok(())
}

fn estimate<S: SampleRows>(
    source: &S,
    geometry: Geometry,
    band: BandGeometry,
    bit: u8,
    compression: Compression,
    format: FormatVersion,
    anchor_interval: u16,
    scratch: &mut Scratch,
) -> Result<Plan, Fault> {
    let raw = geometry.stride() * usize::from(band.rows);
    if compression == Compression::Raw {
        return Ok(Plan { bit, codec: Codec::Raw, length: raw, anchor_interval: 0 });
    }
    if format == FormatVersion::V2 {
        return estimate_v2(
            source,
            geometry,
            band,
            bit,
            compression,
            anchor_interval,
            raw,
            scratch,
        );
    }
    let mut plain = 0;
    let mut delta = 0;
    scratch.start();
    for y in band.y..band.end() {
        sample(source, geometry, y, bit, scratch)?;
        if matches!(compression, Compression::Adaptive | Compression::ZeroRuns) {
            plain += packed_size(&scratch.packed);
        }
        if matches!(compression, Compression::Adaptive | Compression::XorRuns) {
            scratch.fold_delta();
            delta += packed_size(&scratch.delta);
        }
    }
    let (codec, length) = match compression {
        Compression::Raw => (Codec::Raw, raw),
        Compression::ZeroRuns => (Codec::ZeroRuns, plain),
        Compression::XorRuns => (Codec::XorRuns, delta),
        Compression::Adaptive if raw <= plain && raw <= delta => (Codec::Raw, raw),
        Compression::Adaptive if plain <= delta => (Codec::ZeroRuns, plain),
        Compression::Adaptive => (Codec::XorRuns, delta),
    };
    Ok(Plan { bit, codec, length, anchor_interval: 0 })
}

fn estimate_v2<S: SampleRows>(
    source: &S,
    geometry: Geometry,
    band: BandGeometry,
    bit: u8,
    compression: Compression,
    anchor_interval: u16,
    raw: usize,
    scratch: &mut Scratch,
) -> Result<Plan, Fault> {
    match compression {
        Compression::Raw => Ok(Plan { bit, codec: Codec::Raw, length: raw, anchor_interval: 0 }),
        Compression::XorRuns => Ok(Plan {
            bit,
            codec: Codec::XorAnchor,
            length: anchor_payload_length(source, geometry, band, bit, anchor_interval)?,
            anchor_interval,
        }),
        Compression::ZeroRuns => {
            let mut plain = 0;
            scratch.start();
            for y in band.y..band.end() {
                sample(source, geometry, y, bit, scratch)?;
                plain += packed_size(&scratch.packed);
            }
            Ok(Plan { bit, codec: Codec::ZeroRuns, length: plain, anchor_interval: 0 })
        }
        Compression::Adaptive => {
            let mut plain = 0;
            scratch.start();
            for y in band.y..band.end() {
                sample(source, geometry, y, bit, scratch)?;
                plain += packed_size(&scratch.packed);
            }
            let anchor = anchor_payload_length(source, geometry, band, bit, anchor_interval)?;
            let (codec, length) = if raw <= plain && raw <= anchor {
                (Codec::Raw, raw)
            } else if plain <= anchor {
                (Codec::ZeroRuns, plain)
            } else {
                (Codec::XorAnchor, anchor)
            };
            Ok(Plan {
                bit,
                codec,
                length,
                anchor_interval: if codec == Codec::XorAnchor { anchor_interval } else { 0 },
            })
        }
    }
}

fn write_plane<S: SampleRows>(
    source: &S,
    geometry: Geometry,
    band: BandGeometry,
    plan: Plan,
    scratch: &mut Scratch,
    target: &mut Vec<u8>,
) -> Result<(), Fault> {
    if plan.codec == Codec::XorAnchor {
        let before = target.len();
        write_anchor_payload(source, geometry, band, plan.bit, plan.anchor_interval, target)?;
        if target.len() - before != plan.length {
            return Err(Fault::new(
                ErrorKind::InvalidRaster,
                Stage::SourceRaster,
                "anchor plane size changed between planning and writing",
            ));
        }
        return Ok(());
    }
    let end = target.len() + plan.length;
    scratch.start();
    for y in band.y..band.end() {
        sample(source, geometry, y, plan.bit, scratch)?;
        let available = end - target.len();
        match plan.codec {
            Codec::Raw => target.extend_from_slice(&scratch.packed),
            Codec::ZeroRuns => write_packed(&scratch.packed, target, available)?,
            Codec::XorRuns => {
                scratch.fold_delta();
                write_packed(&scratch.delta, target, available)?;
            }
            // Handled by the one-shot anchor writer before the row loop.
            Codec::XorAnchor => {
                return Err(Fault::new(
                    ErrorKind::InvalidRaster,
                    Stage::Encode,
                    "anchor plane reached the sequential row writer",
                )
                    .in_band(band.ordinal)
                    .in_plane(plan.bit));
            }
        }
    }
    if target.len() != end {
        return Err(Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, "row source changed during encoding"));
    }
    Ok(())
}
