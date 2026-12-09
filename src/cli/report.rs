use std::io::{self, Write};

use bitcanopy::decode::AuditReport;
use bitcanopy::directory::{Catalog, SlotStatus};
use bitcanopy::raster::DeliveryStats;
use bitcanopy::{EncodeReport, Fault, Metrics, Rect, Stage};

pub(super) fn catalog(
    index: &Catalog,
    window: Rect,
    layout: bool,
) -> Result<bool, Fault> {
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let slots = index.slots_for_rect(window)?;
    let geometry = index.geometry();
    let healthy = slots.iter().filter(|slot| slot.entry().is_some()).count();
    writeln!(
        writer,
        "size={}x{} depth={} band_rows={} version={} archive_bytes={} directory_bytes={} coverage_bytes={} window={} addressable={} unavailable={}",
        geometry.width(), geometry.height(), geometry.depth(), geometry.band_rows(), index.version(),
        index.archive_size(), index.directory_size(), index.coverage_bytes(), window, healthy, slots.len() - healthy,
    ).map_err(fault)?;
    let table = index.coverage_table();
    writeln!(
        writer,
        "coverage_present={} coverage_faults={} unknown_rows={}",
        table.present(), table.faults().len(), table.unknown_rows(window),
    ).map_err(fault)?;
    for slot in slots {
        let band = slot.band;
        match &slot.status {
            SlotStatus::Addressable(entry) => writeln!(
                writer,
                "band={} rows={}..{} indexed directory_offset={} offset={} bytes={} checksum={:08x}",
                band.ordinal, band.y, band.end(), slot.directory_offset, entry.offset, entry.length, entry.digest,
            ).map_err(fault)?,
            SlotStatus::Unavailable(reason) => writeln!(
                writer,
                "band={} rows={}..{} unavailable {}",
                band.ordinal, band.y, band.end(), reason,
            ).map_err(fault)?,
        }
    }
    if layout {
        write_layout(&mut writer, index)?;
        for detail in index.coverage_table().faults() {
            writeln!(writer, "coverage_unconfirmed {detail}").map_err(fault)?;
        }
        let summary = index.summary();
        writeln!(
            writer,
            "indexed_rows={} missing_rows={} bad_layout={} bad_identity={} bad_checksum={} short_input={} other_faults={}",
            summary.indexed_rows, summary.missing_rows, summary.damaged_layout, summary.damaged_identity,
            summary.damaged_checksum, summary.missing_input, summary.other_faults,
        ).map_err(fault)?;
        let plan = index.plan(window)?;
        plan.estimated_io().write_report(&mut writer).map_err(fault)?;
        for chunk in plan.physical_regions() {
            writeln!(
                writer,
                "planned_region={}..{} indexed_bands={}",
                chunk.offset, chunk.end(), chunk.bands,
            ).map_err(fault)?;
        }
    }
    writer.flush().map_err(fault)?;
    let coverage_clean = index.coverage_table().faults_in(window).is_empty();
    Ok(healthy == slots.len() && coverage_clean)
}

fn write_layout(writer: &mut impl Write, index: &Catalog) -> Result<(), Fault> {
    let summary = index.coverage();
    writeln!(
        writer,
        "payload_bytes={} addressable_bytes={} unresolved_bytes={} gaps={} largest_gap_bytes={} overlap_groups={}",
        summary.payload_bytes, summary.addressable_bytes, summary.unresolved_bytes, summary.gap_count,
        summary.largest_gap_bytes, summary.overlapping_components,
    ).map_err(fault)?;
    for span in index.physical_spans() {
        writeln!(writer, "physical_band={} start={} end={}", span.ordinal, span.offset, span.end)
            .map_err(fault)?;
    }
    for gap in index.gaps() {
        writeln!(writer, "gap_start={} gap_bytes={}", gap.offset, gap.length).map_err(fault)?;
    }
    Ok(())
}

pub(super) fn audit(audit: &AuditReport, planes: bool) -> Result<(), Fault> {
    let out = io::stdout();
    audit.write_report(out.lock(), planes).map_err(fault)
}

pub(super) fn encoded(result: &EncodeReport, details: bool) -> Result<(), Fault> {
    let out = io::stdout();
    result.write_report(out.lock(), details).map_err(fault)
}

pub(super) fn metrics(result: Metrics) -> Result<(), Fault> {
    let out = io::stdout();
    result.write_report(out.lock()).map_err(fault)
}

pub(super) fn delivered(delivery: DeliveryStats) -> Result<(), Fault> {
    let out = io::stdout();
    writeln!(
        out.lock(),
        "verified_rows={} placeholder_rows={} filled_rows={} pixel_bytes={} coverage_bytes={}",
        delivery.verified_rows, delivery.placeholder_rows, delivery.filled_rows, delivery.pixel_bytes,
        delivery.coverage_bytes,
    ).map_err(fault)
}

pub(super) fn help(usage: &str) -> Result<(), Fault> {
    let out = io::stdout();
    out.lock().write_all(usage.as_bytes()).map_err(fault)
}

fn fault(error: io::Error) -> Fault {
    Fault::io(Stage::Output, error)
}
