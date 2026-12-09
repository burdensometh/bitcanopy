use std::io::{self, Cursor, Read, Seek, SeekFrom};

use bitcanopy::encode::{encode_pgm, LayoutOrder, RowEncoder};
use bitcanopy::raster::{
    compose_masks, split_masks, Canvas, CompareSink, PgmSink, PreparedRepack, RecoveryPolicy,
    RepackOptions, RepackSink, SampleRows,
};
use bitcanopy::{
    encode, Archive, Compression, DecodeOptions, EncodeOptions, ErrorKind, Limits, Raster, Rect,
    RowCoverage, Stage,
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
    canvas.verified(band, canvas.window(), &[5, 5]).unwrap();
    assert_eq!(canvas.sample(1, 1), Some(5));
    assert!(canvas.require_complete().is_ok());
}

fn patterned_raster(width: u32, height: u32, depth: u8) -> Raster {
    let mask = (1u16 << depth) - 1;
    let pixels = (0..height)
        .flat_map(|y| (0..width).map(move |x| ((x.wrapping_mul(7) + y.wrapping_mul(13) + (x ^ y)) as u16 % mask) as u8))
        .collect();
    Raster::new(width, height, depth, pixels).unwrap()
}

fn archive_of(image: &Raster, band_rows: u16, mode: Compression) -> Vec<u8> {
    let mut file = Cursor::new(Vec::new());
    let options = EncodeOptions {
        band_rows,
        compression: mode,
        band_order: LayoutOrder::Forward,
        plane_order: LayoutOrder::Forward,
        ..EncodeOptions::default()
    };
    encode(image, &mut file, options).unwrap();
    file.into_inner()
}

#[test]
fn streaming_reband_keeps_every_pixel_in_place_across_both_boundaries() {
    // Source bands of 3 rows, output bands of 4 rows: neither boundary aligns.
    let image = patterned_raster(11, 10, 3);
    let bytes = archive_of(&image, 3, Compression::ZeroRuns);
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let window = opened.geometry().full_rect();
    let mut output = Cursor::new(Vec::new());
    let mut sink = RepackSink::new(
        &mut output,
        window,
        3,
        0,
        RecoveryPolicy::RequireComplete,
        EncodeOptions { band_rows: 4, ..EncodeOptions::default() },
        opened.limits(),
    )
    .unwrap();
    let audit = opened.visit_window(window, &mut sink).unwrap();
    assert!(audit.is_clean());
    let staging = sink.staging();
    sink.finish().unwrap();

    let mut rebuilt = Archive::open(Cursor::new(output.into_inner()), DecodeOptions::default()).unwrap();
    assert_eq!(rebuilt.geometry().band_rows(), 4);
    assert_eq!(rebuilt.geometry().band_count(), 3);
    let recovered = rebuilt.extract(rebuilt.geometry().full_rect(), 0).unwrap();
    assert!(recovered.audit.is_clean());
    // Pointwise check of every row, in particular rows straddling source
    // boundaries (2, 3, 5, 6, 8, 9) and output boundaries (3, 4, 7, 8).
    for y in 0..10 {
        assert_eq!(recovered.image.row(y).unwrap(), image.row(y).unwrap(), "row {y}");
    }
    // Only one source band (3 rows x 11) and one output band (4 rows x 11)
    // are ever staged, regardless of the ten-row image height.
    assert_eq!(staging.source_peak, 3 * 11);
    assert_eq!(staging.output_peak, 4 * 11);
    assert_eq!(staging.verified_rows, 10);
    assert_eq!(staging.filled_rows, 0);
}

#[test]
fn staging_peaks_stay_bounded_when_height_doubles_to_8192_rows() {
    const WIDTH: u32 = 96;
    const SOURCE_BANDS: u16 = 8;
    const OUTPUT_BANDS: u16 = 4;
    let measure = |height: u32| {
        let image = patterned_raster(WIDTH, height, 2);
        let bytes = archive_of(&image, SOURCE_BANDS, Compression::Raw);
        let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
        let window = opened.geometry().full_rect();
        let mut output = Cursor::new(Vec::new());
        let mut sink = RepackSink::new(
            &mut output,
            window,
            2,
            0,
            RecoveryPolicy::RequireComplete,
            EncodeOptions { band_rows: OUTPUT_BANDS, ..EncodeOptions::default() },
            opened.limits(),
        )
        .unwrap();
        opened.visit_window(window, &mut sink).unwrap();
        let staging = sink.staging();
        sink.finish().unwrap();
        assert_eq!(staging.verified_rows, height);
        staging
    };

    let small = measure(4096);
    let large = measure(8192);
    // Doubling the image height must not enlarge either pixel staging area,
    // only the number of rows that stream through it.
    assert_eq!(small.source_peak, large.source_peak);
    assert_eq!(small.output_peak, large.output_peak);
    const MIB: u64 = 1024 * 1024;
    assert!(large.source_peak < MIB, "source peak {} bytes", large.source_peak);
    assert!(large.output_peak < MIB, "output peak {} bytes", large.output_peak);
    assert_eq!(large.source_peak, u64::from(SOURCE_BANDS) * u64::from(WIDTH));
    assert_eq!(large.output_peak, u64::from(OUTPUT_BANDS) * u64::from(WIDTH));
}

#[test]
fn staging_peaks_stay_bounded_when_output_bands_are_taller() {
    const WIDTH: u32 = 96;
    let image = patterned_raster(WIDTH, 8192, 2);
    let bytes = archive_of(&image, 4, Compression::Raw);
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let window = opened.geometry().full_rect();
    let mut output = Cursor::new(Vec::new());
    let mut sink = RepackSink::new(
        &mut output,
        window,
        2,
        0,
        RecoveryPolicy::RequireComplete,
        EncodeOptions { band_rows: 8, ..EncodeOptions::default() },
        opened.limits(),
    )
    .unwrap();
    opened.visit_window(window, &mut sink).unwrap();
    let staging = sink.staging();
    sink.finish().unwrap();
    const MIB: u64 = 1024 * 1024;
    assert!(staging.source_peak < MIB);
    assert!(staging.output_peak < MIB);
    assert_eq!(staging.source_peak, 4 * u64::from(WIDTH));
    assert_eq!(staging.output_peak, 8 * u64::from(WIDTH));
}

#[test]
fn strict_streaming_reband_publishes_nothing_when_a_band_is_bad() {
    let image = patterned_raster(9, 9, 3);
    let mut bytes = archive_of(&image, 3, Compression::Raw);
    // Corrupt the last band so the failure is only discovered at the tail.
    let last = band_start(&bytes, 2);
    bytes[last + 20] ^= 1;

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let window = opened.geometry().full_rect();
    let mut output = Cursor::new(Vec::new());
    let mut sink = RepackSink::new(
        &mut output,
        window,
        3,
        0,
        RecoveryPolicy::RequireComplete,
        EncodeOptions { band_rows: 4, ..EncodeOptions::default() },
        opened.limits(),
    )
    .unwrap();
    let result = opened.visit_window(window, &mut sink);
    let fault = result.unwrap_err();
    assert_eq!(fault.band, Some(2));
    // Nothing finalizable: the destination must not contain a valid archive.
    assert!(sink.finish().is_err());
    assert!(Archive::open(Cursor::new(output.into_inner()), DecodeOptions::default()).is_err());
}

#[test]
fn fill_streaming_reband_replaces_only_the_rows_covered_by_bad_bands() {
    let image = patterned_raster(9, 9, 3);
    let mut bytes = archive_of(&image, 3, Compression::Raw);
    let bad_band = 1;
    let bad_start = band_start(&bytes, bad_band);
    bytes[bad_start + 12] ^= 1;

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let window = opened.geometry().full_rect();
    let mut output = Cursor::new(Vec::new());
    let mut coverage = Vec::new();
    let mut sink = RepackSink::new(
        &mut output,
        window,
        3,
        5,
        RecoveryPolicy::FillHoles,
        EncodeOptions { band_rows: 4, ..EncodeOptions::default() },
        opened.limits(),
    )
    .unwrap()
    .with_coverage(&mut coverage)
    .unwrap();
    let audit = opened.visit_window(window, &mut sink).unwrap();
    assert_eq!(audit.rejected(), 1);
    let staging = sink.staging();
    assert_eq!(staging.verified_rows, 6);
    assert_eq!(staging.filled_rows, 3);
    sink.finish().unwrap();

    let mut rebuilt = Archive::open(Cursor::new(output.into_inner()), DecodeOptions::default()).unwrap();
    let recovered = rebuilt.extract(rebuilt.geometry().full_rect(), 0).unwrap();
    for y in 0..9 {
        for x in 0..9 {
            let got = recovered.image.sample(x, y).unwrap();
            if (3..6).contains(&y) {
                // Only the rejected band's rows carry the fill value.
                assert_eq!(got, 5, "filled pixel at {x},{y}");
            } else {
                assert_eq!(got, image.pixel(x, y).unwrap(), "healthy pixel at {x},{y}");
            }
        }
    }

    // Coverage sidecar: ones outside the bad band, zeroes exactly on rows 3..6.
    let parsed = bitcanopy::raster::load_pgm(Cursor::new(coverage), Limits::default()).unwrap();
    for y in 0..9 {
        let expected = if (3..6).contains(&y) { 0 } else { 1 };
        for x in 0..9 {
            assert_eq!(parsed.pixel(x, y), Some(expected), "coverage at {x},{y}");
        }
    }
}

#[test]
fn streaming_reband_works_with_every_output_codec_and_plane_order() {
    for mode in [Compression::Raw, Compression::ZeroRuns, Compression::XorRuns, Compression::Adaptive] {
        for plane_order in [LayoutOrder::Forward, LayoutOrder::Reverse] {
            let image = patterned_raster(13, 11, 3);
            let bytes = archive_of(&image, 5, Compression::ZeroRuns);
            let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
            let window = opened.geometry().full_rect();
            let mut output = Cursor::new(Vec::new());
            let mut sink = RepackSink::new(
                &mut output,
                window,
                3,
                0,
                RecoveryPolicy::RequireComplete,
                EncodeOptions {
                    band_rows: 4,
                    compression: mode,
                    plane_order,
                    ..EncodeOptions::default()
                },
                opened.limits(),
            )
            .unwrap();
            opened.visit_window(window, &mut sink).unwrap();
            sink.finish().unwrap();

            let mut rebuilt =
                Archive::open(Cursor::new(output.into_inner()), DecodeOptions::default()).unwrap();
            let recovered = rebuilt.extract(rebuilt.geometry().full_rect(), 0).unwrap();
            assert!(recovered.audit.is_clean(), "{mode:?} {plane_order:?}");
            for y in 0..11 {
                assert_eq!(recovered.image.row(y).unwrap(), image.row(y).unwrap(), "{mode:?} {plane_order:?} row {y}");
            }
        }
    }
}

#[test]
fn streaming_reband_rejects_reverse_band_order_upfront() {
    let image = patterned_raster(7, 7, 2);
    let bytes = archive_of(&image, 3, Compression::Raw);
    let opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let window = opened.geometry().full_rect();
    let mut output = Cursor::new(Vec::new());
    let fault = RepackSink::new(
        &mut output,
        window,
        2,
        0,
        RecoveryPolicy::RequireComplete,
        EncodeOptions {
            band_rows: 4,
            band_order: LayoutOrder::Reverse,
            ..EncodeOptions::default()
        },
        opened.limits(),
    )
    .err()
    .unwrap();
    assert_eq!(fault.kind, ErrorKind::InvalidRaster);
    assert_eq!(fault.stage, Stage::Encode);
    assert_eq!(output.into_inner().len(), 0);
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
