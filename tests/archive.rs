use std::io::{self, Cursor, Read, Seek, SeekFrom};

use bitcanopy::encode::{encode_pgm, LayoutOrder, RowEncoder};
use bitcanopy::raster::{
    compose_masks, split_masks, Canvas, CompareSink, DepthFit, PgmSink, PreparedRepack,
    RecoveryPolicy, RepackOptions, SampleRows,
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

fn shallow_window() -> Rect {
    Rect::new(0, 0, 4, 3).unwrap()
}

fn low_raster() -> Raster {
    // Every sample stays in 0..=3, so a depth-2 copy is exactly lossless.
    Raster::new(
        13,
        7,
        3,
        (0..7).flat_map(|y| (0..13).map(move |x| ((x + 2 * y) % 4) as u8)).collect(),
    ).unwrap()
}

fn encode_low() -> Vec<u8> {
    let mut packed = Cursor::new(Vec::new());
    encode(
        &low_raster(),
        &mut packed,
        EncodeOptions { band_rows: 3, compression: Compression::Raw, ..EncodeOptions::default() },
    ).unwrap();
    packed.into_inner()
}

#[test]
fn shallower_repack_is_lossless_and_reopens_with_identical_samples() {
    let source = low_raster();
    let bytes = encode_low();
    let window = shallow_window();
    let mut original = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let staged = PreparedRepack::read(&mut original, RepackOptions {
        window: Some(window),
        target_depth: Some(2),
        encode: EncodeOptions { band_rows: 4, ..EncodeOptions::default() },
        ..RepackOptions::default()
    }).unwrap();
    let fit = staged.depth_fit().expect("depth audit exists");
    assert_eq!(
        *fit,
        DepthFit {
            source_depth: 3,
            target_depth: 2,
            overflow_pixels: 0,
            unverifiable_pixels: 0,
            first_overflow: None,
            first_unverifiable: None,
        },
    );
    assert!(fit.is_certified());
    assert_eq!(staged.output_geometry().unwrap().depth(), 2);

    let mut output = Cursor::new(Vec::new());
    staged.encode_into(&mut output).unwrap();
    let mut reopened = Archive::open(output, DecodeOptions::default()).unwrap();
    assert_eq!(reopened.geometry().depth(), 2);
    let recovered = reopened.extract(reopened.geometry().full_rect(), 0).unwrap();
    assert!(recovered.audit.is_clean());
    let expected = source.view(window).unwrap();
    for y in 0..window.height() {
        assert_eq!(recovered.image.row(y).unwrap(), expected.row(y).unwrap(), "row {y} changed");
    }
}

#[test]
fn first_real_high_bit_fails_at_its_source_coordinate_without_publishing() {
    let (bytes, _) = setup(Compression::Raw);
    // Row 0 is [0, 1, 3, 4, ...], so within window (2,0,6,3) the first
    // sample that needs bit 2 is value 4 at source coordinate (3, 0).
    let window = Rect::new(2, 0, 6, 3).unwrap();
    let mut original = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let fault = PreparedRepack::read(&mut original, RepackOptions {
        window: Some(window),
        target_depth: Some(2),
        ..RepackOptions::default()
    }).unwrap_err();
    assert_eq!(fault.kind, ErrorKind::PixelRange);
    assert_eq!(fault.stage, Stage::Assemble);
    assert_eq!(fault.row, Some(0));
    assert!(fault.detail().contains("x=3 y=0"), "{}", fault.detail());
    assert!(fault.detail().contains("depth 2"));
    assert!(fault.detail().contains('4'));
}

#[test]
fn damage_creates_unverifiable_pixels_that_never_certify_losslessness() {
    // Every sample stays below 4, so depth 2 can only be blocked by the
    // damaged rows, never by a real high bit. Corrupt band 1's directory slot
    // (slot 1 starts at 48 + 40), which the existing damage tests rely on to
    // mark exactly that band unavailable.
    let mut bytes = encode_low();
    let directory_slot_1 = 48 + 40;
    bytes[directory_slot_1] ^= 1;
    let window = Rect::new(0, 0, 13, 7).unwrap();
    let mut original = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();

    // Without a fill the holes block publication entirely; the fit still
    // distinguishes "could not check" from a confirmed high-bit overflow.
    let blocked = PreparedRepack::read(&mut original, RepackOptions {
        window: Some(window),
        target_depth: Some(2),
        ..RepackOptions::default()
    }).unwrap();
    assert!(!blocked.can_publish());
    let fit = blocked.depth_fit().unwrap();
    assert!(fit.is_lossless(), "no verified sample overflows");
    assert!(!fit.is_certified());
    assert_eq!(fit.unverifiable_pixels, 13 * 3);
    assert_eq!(fit.first_unverifiable, Some((0, 3)));
    assert_eq!(fit.first_overflow, None);
    let err = blocked.encode_into(&mut Cursor::new(Vec::new())).unwrap_err();
    assert_eq!(err.kind, ErrorKind::IncompleteRaster);

    // With an explicit fill the archive may publish, but the provisional fill
    // is still reported as unverifiable rather than counted as proof.
    let filled = PreparedRepack::read(&mut original, RepackOptions {
        window: Some(window),
        fill: 1,
        policy: RecoveryPolicy::FillHoles,
        target_depth: Some(2),
        ..RepackOptions::default()
    }).unwrap();
    assert!(filled.can_publish());
    let fit = filled.depth_fit().unwrap();
    assert!(fit.is_lossless() && !fit.is_certified());
    assert_eq!(fit.unverifiable_pixels, 13 * 3);
    let mut output = Cursor::new(Vec::new());
    filled.encode_into(&mut output).unwrap();
    let mut reopened = Archive::open(output, DecodeOptions::default()).unwrap();
    assert_eq!(reopened.geometry().depth(), 2);
    let recovered = reopened.extract(reopened.geometry().full_rect(), 0).unwrap();
    // The provisional fill becomes an ordinary value in the new archive; its
    // unavailability is preserved only in the depth-fit report above, never
    // counted as lossless evidence.
    assert_eq!(recovered.image.sample(0, 3), Some(1));
}

#[test]
fn overflow_is_reported_before_unverifiable_holes_and_keeps_depth_inherited() {
    let (mut bytes, _) = setup(Compression::Raw);
    bytes[48 + 40] ^= 1;
    // Window reaches a verified value of 4 at (3, 0) before the damaged rows.
    let window = Rect::new(2, 0, 6, 7).unwrap();
    let mut original = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let fault = PreparedRepack::read(&mut original, RepackOptions {
        window: Some(window),
        fill: 1,
        policy: RecoveryPolicy::FillHoles,
        target_depth: Some(2),
        ..RepackOptions::default()
    }).unwrap_err();
    assert_eq!(fault.kind, ErrorKind::PixelRange);
    assert!(fault.detail().contains("x=3 y=0"), "{}", fault.detail());

    // Without --depth the same source repacks at the inherited depth.
    let inherited = PreparedRepack::read(&mut original, RepackOptions {
        window: Some(window),
        fill: 1,
        policy: RecoveryPolicy::FillHoles,
        ..RepackOptions::default()
    }).unwrap();
    assert!(inherited.depth_fit().is_none());
    assert_eq!(inherited.output_geometry().unwrap().depth(), 3);
}

#[test]
fn target_depth_validation_rejects_equal_or_deeper_depths_and_oversized_fill() {
    let bytes = encode_low();
    let mut original = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let window = shallow_window();
    let equal = PreparedRepack::read(&mut original, RepackOptions {
        window: Some(window),
        target_depth: Some(3),
        ..RepackOptions::default()
    }).unwrap_err();
    assert_eq!(equal.kind, ErrorKind::Dimensions);
    let oversized_fill = PreparedRepack::read(&mut original, RepackOptions {
        window: Some(window),
        fill: 3,
        policy: RecoveryPolicy::FillHoles,
        target_depth: Some(1),
        ..RepackOptions::default()
    }).unwrap_err();
    assert_eq!(oversized_fill.kind, ErrorKind::PixelRange);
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
