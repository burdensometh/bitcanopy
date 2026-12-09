use std::io::{self, Cursor, Read, Seek, SeekFrom};

use bitcanopy::encode::{encode_pgm, LayoutOrder, RowEncoder};
use bitcanopy::raster::{
    compose_masks, split_masks, Canvas, CompareSink, PgmSink, PreparedRepack, RecoveryPolicy,
    RepackOptions, SampleRows,
};
use bitcanopy::{
    encode, Archive, BandEvent, Compression, DecodeOptions, EncodeOptions, ErrorKind, Limits,
    Raster, Rect, RowCoverage, Stage,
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

fn sparse_sample(x: u32, y: u32) -> u8 {
    // Bit 1 is identically zero over the whole raster; bits 0 and 2 both vary.
    let low = (x.wrapping_add(y) % 2) as u8;
    let high = u8::from((x ^ y) % 3 != 0);
    low | (high << 2)
}

fn sparse_raster() -> Raster {
    let (width, height) = (9u32, 5u32);
    let pixels = (0..height).flat_map(|y| (0..width).map(move |x| sparse_sample(x, y))).collect();
    Raster::new(width, height, 3, pixels).unwrap()
}

fn sparse_archive(mode: Compression) -> Vec<u8> {
    let image = sparse_raster();
    let mut file = Cursor::new(Vec::new());
    let options = EncodeOptions {
        band_rows: 2,
        compression: mode,
        band_order: LayoutOrder::Reverse,
        plane_order: LayoutOrder::Reverse,
        ..EncodeOptions::default()
    };
    encode(&image, &mut file, options).unwrap();
    file.into_inner()
}

#[test]
fn zero_planes_are_omitted_but_other_weights_and_odd_tails_survive() {
    let image = sparse_raster();
    for mode in [Compression::Raw, Compression::ZeroRuns, Compression::XorRuns, Compression::Adaptive] {
        let options = EncodeOptions {
            band_rows: 2,
            compression: mode,
            band_order: LayoutOrder::Reverse,
            plane_order: LayoutOrder::Reverse,
            ..EncodeOptions::default()
        };
        let mut file = Cursor::new(Vec::new());
        let report = encode(&image, &mut file, options).unwrap();
        let bytes = file.into_inner();

        // The writer reports no plane for the provably zero middle bit.
        for band in &report.bands {
            let bits: Vec<u8> = band.planes().map(|plane| plane.bit).collect();
            assert!(!bits.contains(&1), "{mode:?}: zero middle plane was written");
            assert!(bits.contains(&0) && bits.contains(&2), "{mode:?}: nonzero planes must stay");
        }

        // The band header's stored plane count matches the descriptors actually present.
        for band in &report.bands {
            let offset = band.entry.offset as usize;
            let stored = bytes[offset + 14] as usize;
            assert_eq!(stored, band.planes().count(), "{mode:?} band {} header count", band.entry.band.ordinal);
            assert!(stored < 3, "{mode:?}: omission must shrink the plane table");
        }

        // Full and windowed reconstruction is exact, including the width=9 row tail bits.
        let mut opened = Archive::open(Cursor::new(bytes.clone()), DecodeOptions::default()).unwrap();
        let audit = opened.audit().unwrap();
        assert!(audit.is_clean(), "{mode:?}: {:#?}", audit.faults().collect::<Vec<_>>());
        let full = opened.extract(Rect::new(0, 0, 9, 5).unwrap(), 0).unwrap();
        assert!(full.audit.is_clean());
        for y in 0..5 {
            assert_eq!(full.image.row(y).unwrap(), image.row(y).unwrap(), "{mode:?} full row {y}");
        }
        let window = Rect::new(3, 1, 5, 4).unwrap();
        let mut reopened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
        let recovered = reopened.extract(window, 0).unwrap();
        assert!(recovered.audit.is_clean());
        let expected = image.view(window).unwrap();
        for y in 0..window.height() {
            assert_eq!(recovered.image.row(y).unwrap(), expected.row(y).unwrap(), "{mode:?} row {y}");
        }
    }
}

#[test]
fn damage_to_an_omitted_plane_archive_reports_the_whole_band_missing() {
    let image = sparse_raster();
    let mut bytes = sparse_archive(Compression::Adaptive);
    let damaged = band_start(&bytes, 1) + 24;
    bytes[damaged] ^= 1;

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let recovered = opened.extract(opened.geometry().full_rect(), 6).unwrap();
    assert_eq!(recovered.audit.verified(), 2);
    let faults: Vec<_> = recovered.audit.faults().collect();
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].band, Some(1));
    assert_eq!(faults[0].kind, ErrorKind::Checksum);
    assert_eq!(faults[0].stage, Stage::BandChecksum);

    for y in 0..5 {
        for x in 0..9 {
            if (2..4).contains(&y) {
                assert_eq!(recovered.image.sample(x, y), None);
                assert_eq!(recovered.image.row(y).unwrap(), &[6; 9]);
            } else {
                assert_eq!(recovered.image.sample(x, y), image.pixel(x, y));
            }
        }
    }
    // A later healthy band remains independently readable.
    let later = opened.audit_band(2).unwrap();
    assert!(later.fault().is_none());
}

#[test]
fn an_unverifiable_plane_table_never_implies_zero_planes() {
    let mut bytes = sparse_archive(Compression::ZeroRuns);
    let first = band_start(&bytes, 0);
    // Claim zero stored descriptors; the band checksum fails before any implicit zero inference.
    bytes[first + 14] = 0;
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let event = opened.audit_band(0).unwrap();
    let fault = event.fault().expect("tampered plane count must reject the band");
    assert_eq!(fault.kind, ErrorKind::Checksum);
    assert_eq!(fault.band, Some(0));
    assert!(opened.audit_band(1).unwrap().fault().is_none());
}

#[test]
fn archives_with_explicit_planes_remain_readable() {
    // Every bit position is used somewhere, so the writer stores all planes explicitly.
    let pixels: Vec<u8> = (0..45).map(|index| (index % 8) as u8).collect();
    let image = Raster::new(9, 5, 3, pixels).unwrap();
    let mut file = Cursor::new(Vec::new());
    let options = EncodeOptions { band_rows: 2, ..EncodeOptions::default() };
    encode(&image, &mut file, options).unwrap();
    let bytes = file.into_inner();

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let audit = opened.audit().unwrap();
    assert!(audit.is_clean());
    for event in &audit.events {
        if let BandEvent::Verified(report) = event {
            assert_eq!(report.planes().count(), 3);
        } else {
            panic!("legacy-shaped archive rejected: {:?}", event.fault());
        }
    }
    let recovered = opened.extract(Rect::new(0, 0, 9, 5).unwrap(), 0).unwrap();
    assert!(recovered.audit.is_clean());
    for y in 0..5 {
        assert_eq!(recovered.image.row(y).unwrap(), image.row(y).unwrap());
    }
}

#[test]
fn entirely_zero_raster_round_trips_with_a_single_explicit_plane() {
    let image = Raster::new(9, 5, 3, vec![0u8; 45]).unwrap();
    for mode in [Compression::Raw, Compression::ZeroRuns, Compression::XorRuns, Compression::Adaptive] {
        let mut file = Cursor::new(Vec::new());
        encode(&image, &mut file, EncodeOptions { band_rows: 2, compression: mode, ..EncodeOptions::default() }).unwrap();
        let mut opened = Archive::open(file, DecodeOptions::default()).unwrap();
        let audit = opened.audit().unwrap();
        assert!(audit.is_clean(), "{mode:?}");
        for event in &audit.events {
            if let BandEvent::Verified(report) = event {
                assert_eq!(report.planes().count(), 1, "{mode:?}: band keeps one explicit plane");
            }
        }
        let recovered = opened.extract(Rect::new(0, 0, 9, 5).unwrap(), 7).unwrap();
        assert!(recovered.audit.is_clean());
        assert!(recovered.image.pixels().iter().all(|&sample| sample == 0));
    }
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
