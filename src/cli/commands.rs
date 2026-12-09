use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use bitcanopy::decode::AuditReport;
use bitcanopy::encode::{encode_pgm, encode_pgm_masks};
use bitcanopy::raster::{
    compose_masks, load_pgm, write_bit_coverage_pgm, write_coverage_pgm, write_pgm,
    DeliveryStats, PgmSink, CompareSink, PreparedRepack, RecoveryPolicy, RepackOptions,
    SampleRows,
};
use bitcanopy::{encode, Archive, DecodeOptions, Fault, Limits, Rect, Stage};

use super::args::{Command, Encoding, Export, Reading};
use super::files::{self, OutputFiles};
use super::{report, Failure, USAGE};

pub(super) fn execute(command: Command) -> Result<bool, Failure> {
    let complete = match command {
        Command::Help => {
            report::help(USAGE)?;
            true
        }
        Command::Pack { destination, source, encoding } => {
            if encoding.stream {
                pack_stream(&destination, &[source], encoding, false)?;
            } else {
                let image = read_image(&source, encoding.options.limits)?;
                pack(&destination, &image, encoding)?;
            }
            true
        }
        Command::PackMasks { destination, masks, encoding } => {
            if encoding.stream {
                pack_stream(&destination, &masks, encoding, true)?;
            } else {
                let layers = read_masks(&masks, encoding.options.limits)?;
                let image = compose_masks(&layers, encoding.options.limits)?;
                pack(&destination, &image, encoding)?;
            }
            true
        }
        Command::Catalog { source, reading, layout } => catalog(&source, reading, layout)?,
        Command::Audit { source, reading, band, planes } => audit(&source, reading, band, planes)?,
        Command::Extract { source, destination, export, strict, stream } => {
            extract(&source, &destination, export, strict, stream)?
        }
        Command::Compare { source, reference, reading, max_diffs } => {
            compare(&source, &reference, reading, max_diffs)?
        }
        Command::Repack { source, destination, export, encoding } => {
            repack(&source, &destination, export, encoding)?
        }
    };
    Ok(complete)
}

fn read_image(path: &Path, limits: Limits) -> Result<bitcanopy::Raster, Fault> {
    load_pgm(files::open(path, Stage::SourceRaster)?, limits)
}

fn read_masks(paths: &[PathBuf], limits: Limits) -> Result<Vec<bitcanopy::Raster>, Fault> {
    let mut collected = Vec::with_capacity(paths.len());
    let mut remaining = limits.max_output_pixels;
    for path in paths {
        let local = Limits { max_output_pixels: remaining, ..limits };
        let mask = read_image(path, local)?;
        remaining -= mask.pixels().len() as u64;
        collected.push(mask);
    }
    Ok(collected)
}

fn pack<S: SampleRows>(path: &Path, image: &S, settings: Encoding) -> Result<(), Fault> {
    let mut output = OutputFiles::new(path, None)?;
    let encoded = encode(image, output.primary(), settings.options)?;
    output.publish()?;
    report::encoded(&encoded, settings.details)
}

fn pack_stream(path: &Path, sources: &[PathBuf], settings: Encoding, masks: bool) -> Result<(), Fault> {
    let mut inputs = Vec::with_capacity(sources.len());
    for source in sources {
        let file = files::open(source, Stage::SourceRaster)?;
        inputs.push(BufReader::new(file));
    }
    let mut output = OutputFiles::new(path, None)?;
    let encoded = if masks {
        encode_pgm_masks(inputs, output.primary(), settings.options)?
    } else {
        let source = inputs.pop().expect("pack command has one source");
        encode_pgm(source, output.primary(), settings.options)?
    };
    output.publish()?;
    report::encoded(&encoded, settings.details)
}

fn read_archive(source: &Path, options: &Reading) -> Result<Archive<File>, Fault> {
    Archive::open(files::open(source, Stage::Header)?, DecodeOptions { limits: options.limits })
}

fn selection(archive: &Archive<File>, requested: Option<Rect>) -> Rect {
    requested.unwrap_or_else(|| archive.geometry().full_rect())
}

fn catalog(source: &Path, options: Reading, layout: bool) -> Result<bool, Fault> {
    let archive = read_archive(source, &options)?;
    let rect = selection(&archive, options.window);
    let result = report::catalog(archive.catalog(), rect, layout);
    finish_read(&archive, options.metrics, result)
}

fn audit(source: &Path, options: Reading, ordinal: Option<u32>, planes: bool) -> Result<bool, Fault> {
    let mut archive = read_archive(source, &options)?;
    let result = if let Some(ordinal) = ordinal {
        archive.audit_band(ordinal).and_then(|event| {
            let band = event.band();
            let geometry = archive.geometry();
            let window = Rect::new(0, band.y, geometry.width(), u32::from(band.rows))?;
            Ok(AuditReport { geometry, window, events: vec![event] })
        })
    } else {
        let rect = selection(&archive, options.window);
        archive.audit_window(rect)
    };
    let report = finish_read(&archive, options.metrics, result)?;
    report::audit(&report, planes)?;
    Ok(report.is_clean())
}

fn extract(source: &Path, destination: &Path, options: Export, strict: bool, stream: bool) -> Result<bool, Fault> {
    let mut archive = read_archive(source, &options.reading)?;
    let window = selection(&archive, options.reading.window);
    archive.geometry().validate_rect(window)?;
    let fill = options.fill.unwrap_or(0);
    if stream {
        return stream_output(archive, destination, window, options, fill, strict);
    }
    let result = archive.extract(window, fill);
    let recovered = finish_read(&archive, options.reading.metrics, result)?;
    let clean = recovered.audit.is_clean();
    report::audit(&recovered.audit, false)?;
    if strict && !clean {
        return Ok(false);
    }
    let mut output = OutputFiles::new_with_bit_coverage(
        destination,
        options.coverage.as_deref(),
        options.bit_coverage.as_deref(),
    )?;
    write_pgm(output.primary(), &recovered.image)?;
    if let Some(mask) = output.coverage() {
        write_coverage_pgm(mask, &recovered.image)?;
    }
    if let Some(mask) = output.bit_coverage() {
        write_bit_coverage_pgm(mask, &recovered.image)?;
    }
    output.publish()?;
    Ok(clean)
}

fn stream_output(
    mut archive: Archive<File>,
    destination: &Path,
    window: Rect,
    options: Export,
    fill: u8,
    strict: bool,
) -> Result<bool, Fault> {
    let mut files = OutputFiles::new_with_bit_coverage(
        destination,
        options.coverage.as_deref(),
        options.bit_coverage.as_deref(),
    )?;
    let (output, mask, bit_mask) = files.destinations3();
    let bit_writer: Option<Box<dyn std::io::Write + '_>> =
        bit_mask.map(|file| Box::new(file) as Box<dyn std::io::Write>);
    let mut sink = PgmSink::new_with_bit_coverage(
        output,
        mask,
        bit_writer,
        window,
        archive.geometry().depth(),
        fill,
        RecoveryPolicy::FillHoles,
        archive.limits(),
    )?;
    let result = archive.visit_window(window, &mut sink);
    let audit = finish_read(&archive, options.reading.metrics, result)?;
    report::audit(&audit, false)?;
    let clean = audit.is_clean();
    if strict && !clean {
        return Ok(false);
    }
    let (_, _, stats): (_, _, DeliveryStats) = sink.finish()?;
    files.publish()?;
    report::delivered(stats)?;
    Ok(clean)
}

fn repack(source: &Path, destination: &Path, export: Export, encoding: Encoding) -> Result<bool, Fault> {
    let mut archive = read_archive(source, &export.reading)?;
    let policy = if export.fill.is_some() {
        RecoveryPolicy::FillHoles
    } else {
        RecoveryPolicy::RequireComplete
    };
    let options = RepackOptions {
        window: export.reading.window,
        fill: export.fill.unwrap_or(0),
        policy,
        encode: encoding.options,
    };
    let result = PreparedRepack::read(&mut archive, options);
    let repack = finish_read(&archive, export.reading.metrics, result)?;
    let clean = repack.audit().is_clean();
    report::audit(repack.audit(), false)?;
    if !repack.can_publish() {
        return Ok(false);
    }
    let mut output = OutputFiles::new_with_bit_coverage(
        destination,
        export.coverage.as_deref(),
        export.bit_coverage.as_deref(),
    )?;
    let encoded = repack.encode_into(output.primary())?;
    if let Some(mask) = output.coverage() {
        write_coverage_pgm(mask, repack.canvas())?;
    }
    if let Some(mask) = output.bit_coverage() {
        write_bit_coverage_pgm(mask, repack.canvas())?;
    }
    output.publish()?;
    report::encoded(&encoded, encoding.details)?;
    Ok(clean)
}

fn compare(source: &Path, reference: &Path, reading: Reading, max_diffs: usize) -> Result<bool, Fault> {
    let mut archive = read_archive(source, &reading)?;
    let window = selection(&archive, reading.window);
    let original = BufReader::new(files::open(reference, Stage::SourceRaster)?);
    let mut sink = CompareSink::open(original, archive.geometry(), window, max_diffs, reading.limits)?;
    let result = archive.visit_window(window, &mut sink);
    let audit = finish_read(&archive, reading.metrics, result)?;
    let checks = sink.finish()?;
    report::audit(&audit, false)?;
    checks.write_report(std::io::stdout().lock()).map_err(|error| Fault::io(Stage::Output, error))?;
    Ok(checks.exact())
}

fn finish_read<T>(archive: &Archive<File>, stats: bool, result: Result<T, Fault>) -> Result<T, Fault> {
    let metrics = if stats { report::metrics(archive.metrics()) } else { Ok(()) };
    let output = result?;
    metrics?;
    Ok(output)
}
