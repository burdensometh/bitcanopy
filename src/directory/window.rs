use std::io::Write;

use crate::format::{
    BandGeometry, BandRange, ErrorKind, Fault, Rect, Stage, BAND_HEADER_BYTES,
    PLANE_DESCRIPTOR_BYTES,
};

use super::{Catalog, DirectorySlot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowBand {
    pub band: BandGeometry,
    pub region: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadRegion {
    pub offset: u64,
    pub bytes: u64,
    pub bands: u32,
}

impl ReadRegion {
    pub fn end(self) -> u64 {
        self.offset + self.bytes
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowEstimate {
    pub pixels: u64,
    pub bands: u32,
    pub indexed: u32,
    pub unavailable: u32,
    pub checksum_pass_bytes: u64,
    pub maximum_plane_input_bytes: u64,
    pub descriptor_bytes: u64,
    pub peak_intersection_pixels: u64,
}

impl WindowEstimate {
    pub fn maximum_decode_input_bytes(self) -> u64 {
        self.checksum_pass_bytes
            .saturating_add(self.maximum_plane_input_bytes)
            .saturating_add(self.descriptor_bytes)
    }

    pub fn write_report(self, mut writer: impl Write) -> std::io::Result<()> {
        writeln!(
            writer,
            "plan_pixels={} plan_bands={} plan_indexed={} plan_unavailable={}",
            self.pixels, self.bands, self.indexed, self.unavailable,
        )?;
        writeln!(
            writer,
            "plan_checksum_bytes={} plan_descriptor_bytes={} plan_plane_bytes_upper_bound={} plan_staging_pixels_upper_bound={}",
            self.checksum_pass_bytes, self.descriptor_bytes, self.maximum_plane_input_bytes, self.peak_intersection_pixels,
        )
    }
}

pub struct WindowPlan<'a> {
    catalog: &'a Catalog,
    window: Rect,
    range: BandRange,
}

impl<'a> WindowPlan<'a> {
    pub(super) fn new(catalog: &'a Catalog, window: Rect) -> Result<Self, Fault> {
        let range = catalog.window(window)?;
        Ok(Self { catalog, window, range })
    }

    pub fn window(&self) -> Rect {
        self.window
    }

    pub fn range(&self) -> BandRange {
        self.range
    }

    pub fn len(&self) -> usize {
        self.range.len()
    }

    pub fn is_empty(&self) -> bool {
        self.range.is_empty()
    }

    pub fn slot(&self, ordinal: u32) -> Option<&'a DirectorySlot> {
        if self.range.contains(ordinal) {
            self.catalog.slot(ordinal)
        } else {
            None
        }
    }

    pub fn items(&self) -> WindowBands<'a> {
        WindowBands {
            window: self.window,
            slots: self.catalog.slots()[self.range.start as usize..self.range.end as usize].iter(),
        }
    }

    pub fn estimated_io(&self) -> WindowEstimate {
        let prefix = (BAND_HEADER_BYTES + usize::from(self.catalog.geometry().depth()) * PLANE_DESCRIPTOR_BYTES) as u64;
        let mut result = WindowEstimate { pixels: self.window.pixels(), ..WindowEstimate::default() };
        for (selected, slot) in self.items() {
            result.bands += 1;
            if let Some(entry) = slot.entry() {
                result.indexed += 1;
                result.checksum_pass_bytes += entry.length;
                result.descriptor_bytes += prefix;
                result.maximum_plane_input_bytes += entry.length - prefix;
                result.peak_intersection_pixels = result.peak_intersection_pixels.max(selected.region.pixels());
            } else {
                result.unavailable += 1;
            }
        }
        result
    }

    pub fn physical_regions(&self) -> PhysicalRegions<'a> {
        PhysicalRegions {
            wanted: self.range,
            spans: self.catalog.physical_spans().iter(),
            pending: None,
        }
    }

    pub(crate) fn owned_items(&self) -> Result<Vec<WindowBand>, Fault> {
        let mut result = Vec::new();
        result.try_reserve_exact(self.len()).map_err(|_| {
            Fault::allocation(Stage::Directory, self.len() * std::mem::size_of::<WindowBand>())
        })?;
        result.extend(self.items().map(|(band, _)| band));
        if result.len() != self.len() {
            return Err(Fault::new(ErrorKind::Bounds, Stage::Directory, "planning dropped raster rows"));
        }
        Ok(result)
    }
}

pub struct WindowBands<'a> {
    window: Rect,
    slots: std::slice::Iter<'a, DirectorySlot>,
}

impl<'a> Iterator for WindowBands<'a> {
    type Item = (WindowBand, &'a DirectorySlot);

    fn next(&mut self) -> Option<Self::Item> {
        let slot = self.slots.next()?;
        let region = slot.band.intersect(self.window)?;
        let band = WindowBand { band: slot.band, region };
        Some((band, slot))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.slots.size_hint()
    }
}

pub struct PhysicalRegions<'a> {
    wanted: BandRange,
    spans: std::slice::Iter<'a, super::PhysicalSpan>,
    pending: Option<ReadRegion>,
}

impl Iterator for PhysicalRegions<'_> {
    type Item = ReadRegion;

    fn next(&mut self) -> Option<Self::Item> {
        let first = self.pending.take().or_else(|| self.selected_span())?;
        let mut active = first;
        while let Some(next) = self.selected_span() {
            if next.offset == active.end() {
                active.bytes += next.bytes;
                active.bands += next.bands;
            } else {
                self.pending = Some(next);
                break;
            }
        }
        Some(active)
    }
}

impl PhysicalRegions<'_> {
    fn selected_span(&mut self) -> Option<ReadRegion> {
        let wanted = self.wanted;
        let span = self.spans.find(|span| wanted.contains(span.ordinal))?;
        Some(ReadRegion { offset: span.offset, bytes: span.len(), bands: 1 })
    }
}
