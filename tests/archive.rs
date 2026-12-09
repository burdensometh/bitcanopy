use std::io::{self, Cursor, Read, Seek, SeekFrom};

use bitcanopy::encode::{encode_pgm, LayoutOrder, RowEncoder};
use bitcanopy::raster::{
    compose_masks, split_masks, Canvas, CompareSink, PgmSink, PreparedRepack, RecoveryPolicy,
    RepackOptions, SampleRows,
};
use bitcanopy::{
    encode, Archive, Compression, DecodeOptions, EncodeOptions, ErrorKind, Limits, Raster, Rect,
    RowCoverage, RowProvenance, Stage,
};

fn reference() -> Raster {
    let pixels = (0..7).flat_map(|y| {
        (0..13).map(move |x| reference_sample(x, y))
    }).collect();
    Raster::new(13, 7, 3, pixels).unwrap()
}

fn reference_sample(x: u32, y: u32) -> u8 {
    ((x + 5 * y + ((x ^ y) >> 1)) % 8) as u8
}

fn setup(mode: Compression) -> (Vec<u8>, Raster) {
    let reference = reference();
    let mut file = Cursor::new(Vec::new());
    let options = EncodeOptions {
        band_rows: 3,
        compression: mode,
        band_order: LayoutOrder::Reverse,
        plane_order: LayoutOrder::Reverse,
        ..EncodeOptions::default()
    };
    let report = encode(&reference, &mut file, options).unwrap();
    assert_eq!(report.bands.len(), 3);
    assert_eq!(report.codec_totals.plane_count(), 9);
    assert!(report.bands[0].entry.offset > report.bands[1].entry.offset);
    assert!(report.bands[1].entry.offset > report.bands[2].entry.offset);
    (file.into_inner(), reference)
}

#[test]
fn all_codecs_preserve_cross_band_coordinates_and_odd_row_tails() {
    for mode in [Compression::Raw, Compression::ZeroRuns, Compression::XorRuns, Compression::Adaptive] {
        let (bytes, image) = setup(mode);
        let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
        let window = Rect::new(5, 2, 7, 3).unwrap();
        let recovered = opened.extract(window, 0).unwrap();
        assert!(recovered.audit.is_clean());
        let expected = image.view(window).unwrap();
        for y in 0..window.height() {
            assert_eq!(recovered.image.row(y).unwrap(), expected.row(y).unwrap(), "{mode:?}, row {y}");
        }
        assert_eq!(
            recovered.image.coverage(),
            [RowCoverage::Verified(0), RowCoverage::Verified(1), RowCoverage::Verified(1)],
        );
        assert_eq!(opened.catalog().physical_spans()[0].ordinal, 2);
        let plan = opened.catalog().plan(window).unwrap();
        assert_eq!(plan.estimated_io().peak_intersection_pixels, 14);
        assert_eq!(plan.physical_regions().count(), 1);
    }
}

#[test]
fn counters_track_real_raw_work_and_cache_lifetimes() {
    let (bytes, _) = setup(Compression::Raw);
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let start = opened.metrics();
    assert_eq!(start.bytes.header, 48);
    assert_eq!(start.bytes.directory, 120);
    assert_eq!(start.bytes.total(), 168);
    assert_eq!(start.plane_rows_started, 0);
    let region = Rect::new(5, 2, 7, 3).unwrap();
    let recovered = opened.extract(region, 0).unwrap();
    assert!(recovered.audit.is_clean());
    let meter = opened.metrics();
    let work = meter.since(start).unwrap();
    assert_eq!(work.bands_verified, 2);
    assert_eq!(work.incomplete_rows(), 0);
    assert_eq!(work.rows_completed, 18);
    assert_eq!(work.packed_bytes, 36);
    assert_eq!(work.bytes.plane_payload, 36);
    assert_eq!(work.bytes.descriptors, 160);
    assert_eq!(work.bytes.band_checksum, 196);
    assert_eq!(work.assembled_bits, 63);
    assert_eq!(work.packets, 0);
    assert_eq!(meter.bytes.total(), 560);
    assert_eq!(meter.row_cache_peak, 2);
    assert_eq!(meter.staging_peak, 14);
    assert_eq!(meter.row_cache_live, 0);
    assert_eq!(meter.staging_live, 0);
}

#[test]
fn payload_and_index_damage_do_not_publish_bad_rows() {
    for directory_damage in [false, true] {
        let (mut bytes, image) = setup(Compression::Raw);
        let offset = if directory_damage { 48 + 40 } else { band_start(&bytes, 1) + 96 };
        bytes[offset] ^= 1;
        let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
        let recovered = opened.extract(opened.geometry().full_rect(), 6).unwrap();
        assert_eq!(recovered.audit.verified(), 2);
        let faults: Vec<_> = recovered.audit.faults().collect();
        assert_eq!(faults.len(), 1);
        assert_eq!(faults[0].band, Some(1));
        let stage = if directory_damage { Stage::Directory } else { Stage::BandChecksum };
        assert_eq!(faults[0].stage, stage);
        assert_eq!(faults[0].kind, ErrorKind::Checksum);
        for y in 0..7 {
            for x in 0..13 {
                if (3..6).contains(&y) {
                    assert_eq!(recovered.image.sample(x, y), None);
                    assert_eq!(recovered.image.row(y).unwrap(), &[6; 13]);
                } else {
                    assert_eq!(recovered.image.sample(x, y), image.pixel(x, y));
                }
            }
        }
        let after = opened.audit_band(2).unwrap();
        assert!(after.fault().is_none());
    }
}

#[test]
fn typed_resource_limits_stop_actual_work_and_release_buffers() {
    let (bytes, _) = setup(Compression::XorRuns);
    let options = DecodeOptions {
        limits: Limits { max_plane_rows: 4, ..Limits::default() },
    };
    let mut opened = Archive::open(Cursor::new(bytes.clone()), options).unwrap();
    let fault = opened.extract(opened.geometry().full_rect(), 0).unwrap_err();
    let metrics = opened.metrics();
    assert_eq!(fault.kind, ErrorKind::Limit);
    assert_eq!(fault.band, Some(0));
    assert_eq!(metrics.plane_rows_started, 4);
    assert_eq!(metrics.plane_rows_completed, 4);
    assert_eq!(metrics.row_cache_peak, 4);
    assert_eq!(metrics.row_cache_live, 0);
    assert_eq!(metrics.staging_live, 0);
    let options = DecodeOptions {
        limits: Limits { max_row_cache_bytes: 3, ..Limits::default() },
    };
    let mut cache_limited = Archive::open(Cursor::new(bytes), options).unwrap();
    let fault = cache_limited.audit().unwrap_err();
    assert_eq!(fault.kind, ErrorKind::Limit);
    assert_eq!(cache_limited.metrics().row_cache_peak, 2);
    assert_eq!(cache_limited.metrics().plane_rows_started, 0);
}

#[test]
fn short_read_source_and_recoverable_io_fault_keep_directory_alignment() {
    let (bytes, image) = setup(Compression::ZeroRuns);
    let bad_range = band_start(&bytes, 1) as u64;
    let source = Fragmented { data: Cursor::new(bytes), fail_start: bad_range };
    let mut opened = Archive::open(source, DecodeOptions::default()).unwrap();
    let result = opened.extract(opened.geometry().full_rect(), 0).unwrap();
    assert_eq!(result.audit.rejected(), 1);
    assert_eq!(result.audit.faults().next().unwrap().kind, ErrorKind::InputIo);
    assert_eq!(result.audit.faults().next().unwrap().band, Some(1));
    assert_eq!(result.image.row(6).unwrap(), image.row(6).unwrap());
    assert!(opened.metrics().read_calls > 40);
}

#[test]
fn masks_compose_in_bit_order_and_can_be_split_again() {
    let raster = reference();
    let masks = split_masks(&raster, Limits::default()).unwrap();
    assert_eq!(masks.len(), 3);
    for y in 0..7 {
        for x in 0..13 {
            for (bit, mask) in masks.iter().enumerate() {
                assert_eq!(mask.pixel(x, y), Some((reference_sample(x, y) >> bit) & 1));
            }
        }
    }
    assert_eq!(compose_masks(&masks, Limits::default()).unwrap(), raster);
}

#[test]
fn sequential_encode_matches_the_seekable_writer_and_checks_completion() {
    let image = reference();
    let options = EncodeOptions { band_rows: 3, plane_order: LayoutOrder::Reverse, ..EncodeOptions::default() };
    let mut memory = Cursor::new(Vec::new());
    let mut rows = RowEncoder::new(&mut memory, 13, 7, 3, options).unwrap();
    assert!(rows.push(&[0; 12]).is_err());
    for y in 0..7 {
        let state = rows.push(image.row(y).unwrap()).unwrap();
        assert_eq!(state.next_row, y + 1);
    }
    assert_eq!(rows.progress().complete_bands, 3);
    rows.finish().unwrap();

    let mut pgm = Vec::new();
    bitcanopy::raster::write_pgm(&mut pgm, &image).unwrap();
    let mut from_image = Cursor::new(Vec::new());
    encode_pgm(Cursor::new(pgm), &mut from_image, options).unwrap();
    let mut direct = Cursor::new(Vec::new());
    encode(&image, &mut direct, options).unwrap();
    assert_eq!(memory.get_ref(), direct.get_ref());
    assert_eq!(from_image.get_ref(), direct.get_ref());

    let mut aborted = Cursor::new(Vec::new());
    let mut partial = RowEncoder::new(&mut aborted, 13, 7, 3, options).unwrap();
    for y in 0..3 {
        partial.push(image.row(y).unwrap()).unwrap();
    }
    assert_eq!(partial.finish().unwrap_err().kind, ErrorKind::IncompleteRaster);
    let error = Archive::open(aborted, DecodeOptions::default()).err().unwrap();
    assert_eq!(error.kind, ErrorKind::Signature);
}

#[test]
fn output_stream_and_canvas_agree_on_recovered_rows() {
    let (mut bytes, _) = setup(Compression::XorRuns);
    let bad = band_start(&bytes, 1);
    bytes[bad + 5] ^= 16;
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let window = Rect::new(4, 1, 6, 6).unwrap();
    let mut writer = PgmSink::new(
        Vec::new(), Some(Vec::new()), window, 3, 7, RecoveryPolicy::FillHoles, Limits::default(),
    ).unwrap();
    let audit = opened.visit_window(window, &mut writer).unwrap();
    assert_eq!(audit.rejected(), 1);
    let (image, coverage, stats) = writer.finish().unwrap();
    assert_eq!((stats.verified_rows, stats.filled_rows), (3, 3));
    let canvas = opened.extract(window, 7).unwrap().image;
    let mut expected = Vec::new();
    let mut expected_coverage = Vec::new();
    bitcanopy::raster::write_pgm(&mut expected, &canvas).unwrap();
    bitcanopy::raster::write_coverage_pgm(&mut expected_coverage, &canvas).unwrap();
    assert_eq!(image, expected);
    assert_eq!(coverage.unwrap(), expected_coverage);
}

#[test]
fn reband_and_compare_support_existing_archives() {
    let (bytes, source) = setup(Compression::ZeroRuns);
    let mut original = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let window = Rect::new(2, 1, 9, 6).unwrap();
    let staged = PreparedRepack::read(&mut original, RepackOptions {
        window: Some(window),
        encode: EncodeOptions { band_rows: 4, ..EncodeOptions::default() },
        ..RepackOptions::default()
    }).unwrap();
    assert!(staged.can_publish());
    let mut output = Cursor::new(Vec::new());
    staged.encode_into(&mut output).unwrap();
    let mut converted = Archive::open(output, DecodeOptions::default()).unwrap();
    assert_eq!(converted.geometry().band_count(), 2);
    assert_eq!(converted.geometry().band_rows(), 4);

    let mut pgm = Vec::new();
    bitcanopy::raster::write_pgm(&mut pgm, &source.view(window).unwrap()).unwrap();
    let mut sink = CompareSink::open(
        Cursor::new(pgm), converted.geometry(), converted.geometry().full_rect(), 3, Limits::default(),
    ).unwrap();
    assert!(converted.visit_window(converted.geometry().full_rect(), &mut sink).unwrap().is_clean());
    let comparison = sink.finish().unwrap();
    assert!(comparison.exact());
    assert_eq!(comparison.compared, 54);
}

#[test]
fn image_and_coverage_never_treat_fill_as_verified() {
    let mut canvas = Canvas::new(Rect::new(1, 1, 2, 1).unwrap(), 3, 5, Limits::default()).unwrap();
    assert_eq!(canvas.pixels(), &[5, 5]);
    assert_eq!(canvas.sample(1, 1), None);
    assert!(canvas.require_complete().is_err());
    use bitcanopy::raster::RasterSink;
    let band = bitcanopy::Geometry::new(3, 2, 3, 1).unwrap().band(1).unwrap();
    canvas.verified(band, canvas.window(), &[5, 5], &[bitcanopy::RowProvenance::Known]).unwrap();
    assert_eq!(canvas.sample(1, 1), Some(5));
    assert!(canvas.require_complete().is_ok());
    assert!(canvas.require_original().is_ok());
}

/// Build a two-band archive whose middle rows are lost, so the source canvas
/// has a hole. The saved coverage then marks those rows as unavailable.
fn holey_source() -> (Raster, Vec<u8>, Rect) {
    let image = reference();
    let mut bytes = Cursor::new(Vec::new());
    let options = EncodeOptions { band_rows: 2, compression: Compression::Raw, ..EncodeOptions::default() };
    encode(&image, &mut bytes, options).unwrap();
    let mut archive_bytes = bytes.into_inner();
    // Damage the directory entry of the second band so it becomes unaddressable.
    archive_bytes[48 + 40] ^= 1;
    let window = Rect::new(0, 0, 13, 7).unwrap();
    (image, archive_bytes, window)
}

#[test]
fn saving_coverage_keeps_unknown_rows_distinguishable_after_reband() {
    let (image, bytes, window) = holey_source();
    let mut source = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();

    // Extract with fill 6; the damaged band 1 (rows 2..4) cannot be resolved.
    let recovered = source.extract(window, 6).unwrap();
    assert!(recovered.audit.events.iter().any(|event| event.fault().is_some()));
    for y in 0..7 {
        if (2..4).contains(&y) {
            assert_eq!(recovered.image.sample(0, y), None);
            assert_eq!(recovered.image.provenance_at(y), Some(RowProvenance::Unknown));
        } else {
            assert_eq!(recovered.image.sample(0, y), image.pixel(0, y));
            assert_eq!(recovered.image.provenance_at(y), Some(RowProvenance::Known));
        }
    }

    // Crop a window across the hole and reband. The new archive must persist
    // the unknown rows, not silently turn fill bytes into original samples.
    let crop = Rect::new(2, 1, 9, 5).unwrap();
    let repack = PreparedRepack::read(&mut source, RepackOptions {
        window: Some(crop),
        fill: 6,
        policy: RecoveryPolicy::FillHoles,
        save_coverage: true,
        encode: EncodeOptions { band_rows: 3, ..EncodeOptions::default() },
    }).unwrap();
    let mut output = Cursor::new(Vec::new());
    let report = repack.encode_into(&mut output).unwrap();
    assert_eq!(report.version, 2);
    assert!(report.coverage_bytes > 0);

    let mut converted = Archive::open(Cursor::new(output.into_inner()), DecodeOptions::default()).unwrap();
    assert!(converted.catalog().has_coverage());
    let crop_recovered = converted.extract(converted.geometry().full_rect(), 0).unwrap();
    assert!(crop_recovered.audit.is_clean(), "a clean source band layout should carry no faults");
    // Cropping rows 1..6 keeps source rows 3..4 (crop-local rows 2..3) unknown.
    for local in 0..5 {
        let source_y = 1 + local;
        let expect_original = !(2..4).contains(&source_y);
        let row = &crop_recovered.image.provenance()[local as usize];
        assert_eq!(row.is_known(), expect_original, "local row {local}");
        if expect_original {
            assert_eq!(crop_recovered.image.sample(0, local), image.pixel(2, source_y));
        } else {
            assert_eq!(crop_recovered.image.sample(0, local), None);
        }
    }

    // Re-splitting the saved samples into bands again yields the same pixels.
    let mut rebanded = Cursor::new(Vec::new());
    let repack2 = PreparedRepack::read(&mut converted, RepackOptions {
        window: None,
        fill: 0,
        policy: RecoveryPolicy::FillHoles,
        save_coverage: true,
        encode: EncodeOptions { band_rows: 2, ..EncodeOptions::default() },
    }).unwrap();
    let report2 = repack2.encode_into(&mut rebanded).unwrap();
    assert_eq!(report2.version, 2);
    let mut third = Archive::open(Cursor::new(rebanded.into_inner()), DecodeOptions::default()).unwrap();
    let third_recovered = third.extract(third.geometry().full_rect(), 0).unwrap();
    for local in 0..5 {
        assert_eq!(
            third_recovered.image.provenance()[local as usize],
            crop_recovered.image.provenance()[local as usize],
            "provenance survives another banding split, local row {local}",
        );
        assert_eq!(
            third_recovered.image.pixels()[local as usize * 9..(local as usize + 1) * 9],
            crop_recovered.image.pixels()[local as usize * 9..(local as usize + 1) * 9],
        );
    }
}

#[test]
fn damaged_coverage_reports_unconfirmed_rows_but_still_reads_pixels() {
    let image = reference();
    let options = EncodeOptions {
        band_rows: 2,
        compression: Compression::Raw,
        save_coverage: true,
        ..EncodeOptions::default()
    };
    let mut file = Cursor::new(Vec::new());
    let report = encode(&image, &mut file, options).unwrap();
    assert_eq!(report.version, 2);
    let mut bytes = file.into_inner();
    // Corrupt the checksum of one stored coverage record on row 4.
    let table_start = 48 + u64::from(report.geometry.band_count()) * 40;
    bytes[table_start as usize + 4 * 5 + 1] ^= 0xff;

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    assert!(opened.catalog().has_coverage());
    let window = Rect::new(0, 3, 13, 3).unwrap();
    let recovered = opened.extract(window, 0).unwrap();
    // Band data is intact, so pixels are still published; only provenance is lost.
    assert!(recovered.audit.events.iter().all(|event| event.fault().is_none()));
    assert!(!recovered.audit.is_clean());
    let faults = &recovered.audit.coverage_faults;
    assert_eq!(faults.len(), 1);
    assert_eq!((faults[0].start, faults[0].end), (4, 5));
    assert_eq!(faults[0].fault.kind, ErrorKind::Coverage);
    assert_eq!(faults[0].fault.stage, Stage::Coverage);
    // The unconfirmed row cannot claim to be an original sample...
    assert_eq!(recovered.image.provenance_at(4), Some(RowProvenance::Unconfirmed));
    assert_eq!(recovered.image.sample(0, 4), None);
    // ...while the intact rows still decode to the exact original values.
    for y in [3, 5] {
        assert_eq!(recovered.image.provenance_at(y), Some(RowProvenance::Known));
        for x in 0..13 {
            assert_eq!(recovered.image.sample(x, y), image.pixel(x, y));
        }
    }
    // The pixel bytes themselves remain readable even on the unconfirmed row.
    let row = &recovered.image.pixels()[(4 - 3) as usize * 13..(4 - 3 + 1) as usize * 13];
    assert_eq!(row, image.row(4).unwrap());
}

#[test]
fn complete_version_1_archives_are_read_as_fully_known() {
    let image = reference();
    let mut file = Cursor::new(Vec::new());
    let report = encode(&image, &mut file, EncodeOptions { band_rows: 3, ..EncodeOptions::default() }).unwrap();
    assert_eq!(report.version, 1);
    assert_eq!(report.coverage_bytes, 0);
    let mut opened = Archive::open(Cursor::new(file.into_inner()), DecodeOptions::default()).unwrap();
    assert!(!opened.catalog().has_coverage());
    let recovered = opened.extract(opened.geometry().full_rect(), 0).unwrap();
    assert!(recovered.audit.is_clean());
    assert!(recovered.image.provenance().iter().all(|state| state.is_known()));
}

#[test]
fn compare_skips_placeholder_rows_instead_of_reporting_them_as_mismatches() {
    // Repack a source with a lost band, filling the hole, into a v2 archive.
    let (image, bytes, _) = holey_source();
    let mut source = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let staged = PreparedRepack::read(&mut source, RepackOptions {
        fill: 7,
        policy: RecoveryPolicy::FillHoles,
        save_coverage: true,
        encode: EncodeOptions { band_rows: 3, ..EncodeOptions::default() },
        ..RepackOptions::default()
    }).unwrap();
    let mut file = Cursor::new(Vec::new());
    staged.encode_into(&mut file).unwrap();
    let mut converted = Archive::open(Cursor::new(file.into_inner()), DecodeOptions::default()).unwrap();
    let rows_unknown: Vec<u32> = (0..7).filter(|&y| {
        converted.catalog().coverage_table().provenance_at(y).is_some_and(|s| !s.is_known())
    }).collect();
    assert_eq!(rows_unknown, vec![2, 3]);

    let mut pgm = Vec::new();
    bitcanopy::raster::write_pgm(&mut pgm, &image).unwrap();
    let mut sink = CompareSink::open(
        Cursor::new(pgm), converted.geometry(), converted.geometry().full_rect(), 8, Limits::default(),
    ).unwrap();
    converted.visit_window(converted.geometry().full_rect(), &mut sink).unwrap();
    let report = sink.finish().unwrap();
    // Rows 2 and 3 are placeholders, so they are skipped rather than compared.
    assert_eq!(report.not_original, 2 * 13);
    assert_eq!(report.unavailable, 0);
    assert!(!report.exact());
    // The corrected original rows still match exactly.
    assert_eq!(report.different, 0);
}

fn band_start(bytes: &[u8], index: usize) -> usize {
    let start = 48 + index * 40;
    u64::from_le_bytes(bytes[start + 8..start + 16].try_into().unwrap()) as usize
}

struct Fragmented {
    data: Cursor<Vec<u8>>,
    fail_start: u64,
}

impl Read for Fragmented {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        if self.data.position() == self.fail_start {
            return Err(io::Error::other("synthetic blocked band transfer"));
        }
        let current = self.data.position();
        let requested = target.len().min(3 - (current % 3) as usize);
        self.data.read(&mut target[..requested])
    }
}

impl Seek for Fragmented {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.data.seek(to)
    }
}
