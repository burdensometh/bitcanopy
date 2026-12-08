use std::io::{Read, Seek};

use crate::format::{
    BandHeader, Checksum, Entry, ErrorKind, Fault, Geometry, Stage, BAND_HEADER_BYTES,
};
use crate::meter::{InputKind, Meter};

use super::layout::OverlapGroup;
use super::{DirectorySlot, Source};

/// Outcome of checking one entry's own evidence for the storage it claims.
enum Evidence {
    /// The band checksum verifies and the in-band spatial identity matches
    /// this entry's slot, so the storage genuinely belongs to this band.
    Owned,
    /// The entry's own evidence disproves its claim; the fault keeps the
    /// original band ordinal.
    Refuted(Fault),
}

/// Resolves every geometrically overlapping directory group from per-band
/// evidence rather than from slot order.
///
/// A band whose checksum and spatial identity can be confirmed keeps its
/// storage even when a broken entry points into it. A band whose own evidence
/// fails is rejected under its own ordinal. Ambiguity is retained only when
/// two or more entries present equally valid claims to the same region.
pub(crate) fn resolve<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    geometry: Geometry,
    slots: &[DirectorySlot],
    groups: &[OverlapGroup],
) -> Result<Vec<(u32, Fault)>, Fault> {
    let mut conflicts = Vec::new();
    conflicts.try_reserve_exact(groups.iter().map(|group| group.ordinals.len()).sum())
        .map_err(|_| {
            Fault::allocation(Stage::Directory, groups.len() * std::mem::size_of::<(u32, Fault)>())
        })?;
    for group in groups {
        resolve_group(source, meter, geometry, slots, group, &mut conflicts)?;
    }
    Ok(conflicts)
}

fn resolve_group<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    geometry: Geometry,
    slots: &[DirectorySlot],
    group: &OverlapGroup,
    conflicts: &mut Vec<(u32, Fault)>,
) -> Result<(), Fault> {
    let mut verified = Vec::new();
    for &ordinal in &group.ordinals {
        let Some(slot) = slots.get(ordinal as usize) else { continue; };
        let Some(entry) = slot.entry() else { continue; };
        match verify_claim(source, meter, geometry, entry)? {
            Evidence::Owned => verified.push(ordinal),
            Evidence::Refuted(fault) => conflicts.push((ordinal, fault)),
        }
    }

    if verified.len() <= 1 {
        // Zero verified owners: every refuted entry already carries its own
        // fault and ordinal; any entry skipped for another reason still has to
        // be reported under its original band number. Exactly one verified
        // owner: that confirmed band stays addressable and the bad pointer
        // never taints it.
        if verified.is_empty() {
            for &ordinal in &group.ordinals {
                let already_reported = conflicts.iter().any(|(candidate, _)| *candidate == ordinal);
                if !already_reported {
                    conflicts.push((ordinal, unconfirmed_fault(group, vec![ordinal]).in_band(ordinal)));
                }
            }
        }
        return Ok(());
    }

    // Two or more entries each carry internally valid evidence for storage
    // covering the same bytes. The claims genuinely conflict: keep the
    // ambiguity instead of preferring whichever slot was visited first.
    for &ordinal in &verified {
        conflicts.push((ordinal, disputed_fault(group, verified.clone()).in_band(ordinal)));
    }
    Ok(())
}

fn disputed_fault(group: &OverlapGroup, claimants: Vec<u32>) -> Fault {
    Fault::new(
        ErrorKind::DirectoryConflict,
        Stage::Directory,
        format!(
            "competing directory entries each confirm ownership of byte region {}..{}; \
             retaining ambiguity instead of choosing a band",
            group.region_start, group.region_end,
        ),
    )
    .at(group.region_start)
    .with_claimants(claimants)
}

fn unconfirmed_fault(group: &OverlapGroup, claimants: Vec<u32>) -> Fault {
    Fault::new(
        ErrorKind::DirectoryConflict,
        Stage::Directory,
        format!(
            "ambiguous physical ownership in byte region {}..{}; no entry can confirm the storage",
            group.region_start, group.region_end,
        ),
    )
    .at(group.region_start)
    .with_claimants(claimants)
}

fn verify_claim<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    geometry: Geometry,
    entry: Entry,
) -> Result<Evidence, Fault> {
    meter.limits()
        .check_band(entry.length)
        .map_err(|fault| fault.in_band(entry.band.ordinal))?;
    if let Some(fault) = verify_band_checksum(source, meter, entry) {
        return Ok(Evidence::Refuted(fault));
    }
    if let Some(fault) = verify_identity(source, meter, geometry, entry) {
        return Ok(Evidence::Refuted(fault));
    }
    Ok(Evidence::Owned)
}

fn verify_band_checksum<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    entry: Entry,
) -> Option<Fault> {
    let mut scratch = [0u8; 8192];
    let mut digest = Checksum::new();
    let right = entry.end().expect("catalog bounds verified");
    let mut cursor = entry.offset;
    while cursor < right {
        let amount = (right - cursor).min(scratch.len() as u64) as usize;
        let bytes = &mut scratch[..amount];
        if let Err(fault) =
            source.read_at(cursor, bytes, meter, InputKind::BandChecksum, Stage::BandChecksum)
        {
            return Some(fault.in_band(entry.band.ordinal));
        }
        digest.update(bytes);
        cursor += amount as u64;
    }
    if digest.finish() != entry.digest {
        return Some(
            Fault::new(ErrorKind::Checksum, Stage::BandChecksum, "band payload checksum differs")
                .at(entry.offset)
                .in_band(entry.band.ordinal),
        );
    }
    None
}

fn verify_identity<R: Read + Seek>(
    source: &mut Source<R>,
    meter: &Meter,
    geometry: Geometry,
    entry: Entry,
) -> Option<Fault> {
    let mut prefix = [0u8; BAND_HEADER_BYTES];
    if let Err(fault) =
        source.read_at(entry.offset, &mut prefix, meter, InputKind::Descriptors, Stage::BandHeader)
    {
        return Some(fault.in_band(entry.band.ordinal));
    }
    match BandHeader::parse(&prefix, entry, geometry) {
        Ok(_) => None,
        Err(fault) => Some(fault),
    }
}
