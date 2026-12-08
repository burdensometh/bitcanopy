use crate::format::{Entry, Fault, Stage};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalSpan {
    pub offset: u64,
    pub end: u64,
    pub ordinal: u32,
}

impl PhysicalSpan {
    pub(crate) fn from_entry(entry: Entry) -> Self {
        Self {
            offset: entry.offset,
            end: entry.end().expect("validated directory entry"),
            ordinal: entry.band.ordinal,
        }
    }

    pub fn len(self) -> u64 {
        self.end - self.offset
    }

    pub fn is_empty(self) -> bool {
        self.end == self.offset
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutGap {
    pub offset: u64,
    pub length: u64,
}

impl LayoutGap {
    fn between(start: u64, end: u64) -> Self {
        Self { offset: start, length: end - start }
    }
}

/// A connected component of directory entries whose physical byte ranges
/// overlap. Ownership of the shared bytes cannot be settled from geometry
/// alone: the catalog must verify each entry's own checksum and spatial
/// identity evidence before deciding who, if anyone, owns the storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlapGroup {
    pub region_start: u64,
    pub region_end: u64,
    pub ordinals: Vec<u32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoverageSummary {
    pub payload_bytes: u64,
    pub addressable_bytes: u64,
    pub unresolved_bytes: u64,
    pub gap_count: usize,
    pub largest_gap_bytes: u64,
    pub overlapping_components: usize,
}

pub(super) struct Layout {
    spans: Vec<PhysicalSpan>,
    gaps: Vec<LayoutGap>,
    overlaps: Vec<OverlapGroup>,
    summary: CoverageSummary,
}

impl Layout {
    pub(super) fn from_entries(
        entries: impl Iterator<Item = Entry>,
        count_bound: usize,
        start: u64,
        end: u64,
    ) -> Result<Self, Fault> {
        let mut spans = allocated(count_bound)?;
        spans.extend(entries.map(PhysicalSpan::from_entry));
        spans.sort_unstable_by_key(|span| (span.offset, span.end, span.ordinal));

        let mut gaps = allocated(spans.len() + 1)?;
        let mut overlaps = allocated(spans.len())?;
        let mut summary = CoverageSummary {
            payload_bytes: end.saturating_sub(start),
            ..CoverageSummary::default()
        };
        let mut cursor = start.min(end);
        let mut first = 0;
        while first < spans.len() {
            let reference = spans[first];
            record_gap(&mut gaps, &mut summary, cursor, reference.offset);
            let (next, group_end) = component(&spans, first);
            if next == first + 1 {
                summary.addressable_bytes += reference.len();
            } else {
                // Geometry alone never decides ownership. Record the contested
                // region; the catalog resolves it from per-band evidence.
                summary.overlapping_components += 1;
                let mut ordinals = allocated(next - first)?;
                ordinals.extend(spans[first..next].iter().map(|span| span.ordinal));
                overlaps.push(OverlapGroup {
                    region_start: reference.offset,
                    region_end: group_end,
                    ordinals,
                });
            }
            cursor = group_end;
            first = next;
        }
        record_gap(&mut gaps, &mut summary, cursor, end);
        summary.unresolved_bytes = summary.payload_bytes - summary.addressable_bytes;
        Ok(Self { spans, gaps, overlaps, summary })
    }

    pub(super) fn into_parts(
        self,
    ) -> (Vec<PhysicalSpan>, Vec<LayoutGap>, Vec<OverlapGroup>, CoverageSummary) {
        (self.spans, self.gaps, self.overlaps, self.summary)
    }
}

fn record_gap(gaps: &mut Vec<LayoutGap>, summary: &mut CoverageSummary, start: u64, end: u64) {
    if start < end {
        let gap = LayoutGap::between(start, end);
        summary.gap_count += 1;
        summary.largest_gap_bytes = summary.largest_gap_bytes.max(gap.length);
        gaps.push(gap);
    }
}

fn component(spans: &[PhysicalSpan], first: usize) -> (usize, u64) {
    let mut next = first + 1;
    let mut right = spans[first].end;
    while let Some(span) = spans.get(next).filter(|span| span.offset < right) {
        right = right.max(span.end);
        next += 1;
    }
    (next, right)
}

fn allocated<T>(count: usize) -> Result<Vec<T>, Fault> {
    let mut target = Vec::new();
    target.try_reserve_exact(count).map_err(|_| {
        Fault::allocation(Stage::Directory, count.saturating_mul(std::mem::size_of::<T>()))
    })?;
    Ok(target)
}
