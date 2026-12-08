use std::io::{self, Cursor, Read, Seek, SeekFrom};

use bitcanopy::encode::{encode_pgm, LayoutOrder, RowEncoder};
use bitcanopy::raster::{
    compose_masks, split_masks, Canvas, CompareSink, PgmSink, PreparedRepack, RecoveryPolicy,
    RepackOptions, SampleRows,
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

fn band_start(bytes: &[u8], index: usize) -> usize {
    let start = 48 + index * 40;
    u64::from_le_bytes(bytes[start + 8..start + 16].try_into().unwrap()) as usize
}

fn band_length(bytes: &[u8], index: usize) -> usize {
    let start = 48 + index * 40;
    u64::from_le_bytes(bytes[start + 16..start + 24].try_into().unwrap()) as usize
}

/// Rewrites a directory entry's physical pointer (offset and length) and
/// recomputes the 40-byte entry checksum, leaving the claimed band checksum
/// untouched so the pointer mismatch shows up at band verification time.
fn repoint_entry(bytes: &mut [u8], index: usize, offset: u64, length: u64) {
    let start = 48 + index * 40;
    bytes[start + 8..start + 16].copy_from_slice(&offset.to_le_bytes());
    bytes[start + 16..start + 24].copy_from_slice(&length.to_le_bytes());
    let digest = bitcanopy::format::checksum(&bytes[start..start + 36]);
    bytes[start + 36..start + 40].copy_from_slice(&digest.to_le_bytes());
}

#[test]
fn bad_pointer_into_healthy_band_does_not_quarantine_the_owner() {
    // Band 1's directory entry is repointed into band 2's storage. Band 2's
    // own evidence still confirms identity and integrity, so it must remain
    // readable; only band 1 is rejected, under its original band number.
    let (mut bytes, image) = setup(Compression::Raw);
    let victim: u32 = 2;
    let target_offset = band_start(&bytes, victim as usize) as u64;
    let target_length = band_length(&bytes, victim as usize) as u64;
    repoint_entry(&mut bytes, 1, target_offset, target_length);

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let slot = opened.catalog().slot(victim).unwrap();
    assert!(slot.entry().is_some(), "the confirmed owner stays addressable");
    let bad = opened.catalog().slot(1).unwrap();
    assert!(bad.entry().is_none());
    assert_eq!(bad.fault().unwrap().band, Some(1));

    let recovered = opened.extract(opened.geometry().full_rect(), 6).unwrap();
    assert_eq!(recovered.audit.verified(), 2);
    let faults: Vec<_> = recovered.audit.faults().collect();
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].band, Some(1), "unowned region keeps its original band number");
    for y in 0..7 {
        for x in 0..13 {
            if (3..6).contains(&y) {
                assert_eq!(recovered.image.sample(x, y), None);
            } else {
                assert_eq!(recovered.image.sample(x, y), image.pixel(x, y));
            }
        }
    }
    // The victim band's rows must survive the crop rather than being cut out.
    for y in 6..7 {
        assert_eq!(recovered.image.row(y).unwrap(), image.row(y).unwrap());
    }
}

#[test]
fn overlap_resolution_does_not_depend_on_directory_slot_order() {
    // A repointed band 0 claims storage inside band 1. Reversing which entry
    // sorts first physically must not change which band survives.
    for swap in [false, true] {
        let (mut bytes, _) = setup(Compression::Raw);
        let (bad_ordinal, good_ordinal) = if swap {
            let offset = band_start(&bytes, 0) as u64;
            let length = band_length(&bytes, 0) as u64;
            repoint_entry(&mut bytes, 1, offset, length);
            (1, 0)
        } else {
            let offset = band_start(&bytes, 1) as u64;
            let length = band_length(&bytes, 1) as u64;
            repoint_entry(&mut bytes, 0, offset, length);
            (0, 1)
        };
        let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
        assert!(opened.catalog().slot(good_ordinal).unwrap().entry().is_some());
        let bad = opened.catalog().slot(bad_ordinal).unwrap();
        assert!(bad.entry().is_none());
        assert_eq!(bad.fault().unwrap().band, Some(bad_ordinal));
        let audit = opened.audit().unwrap();
        assert_eq!(audit.verified(), 2);
        assert_eq!(audit.rejected(), 1);
    }
}

#[test]
fn genuinely_conflicting_evidence_keeps_both_claimants_ambiguous() {
    // Two entries overlap physically and each points at storage whose BNDC
    // identity matches that entry's slot and whose CRC matches that entry's
    // digest: the inner band-1 payload is nested inside band 0's extent. Both
    // claims are equally valid evidence, so neither side may win by slot order.
    let bytes = nested_band_archive();
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let report = opened.audit().unwrap();
    let rejected: Vec<u32> = report
        .faults()
        .filter(|fault| fault.kind == ErrorKind::DirectoryConflict)
        .filter_map(|fault| fault.band)
        .collect();
    assert_eq!(rejected, vec![0, 1], "both claimants stay ambiguous, no side is picked");
    for fault in report.faults().filter(|fault| fault.kind == ErrorKind::DirectoryConflict) {
        assert_eq!(fault.claimants, vec![0, 1], "claimants are sorted and order-independent");
    }
    assert_eq!(report.verified(), 0);
}

/// Builds a 2-band archive in which band 1's complete, checksum-valid payload
/// is nested inside band 0's physical extent, so both directory entries find
/// confirming checksum and identity evidence over the same shared bytes.
fn nested_band_archive() -> Vec<u8> {
    use bitcanopy::format::{checksum, BandGeometry, BandHeader, Entry, Header, Geometry};

    let geometry = Geometry::new(8, 2, 1, 1).unwrap();
    let header = Header::new(geometry);
    let payload_start = header.payload_start();

    fn raw_descriptor(relative_start: u32, row: u8) -> [u8; 20] {
        let mut record = [0u8; 20];
        record[0] = 0; // bit 0
        record[1] = 0; // raw codec
        record[4..8].copy_from_slice(&relative_start.to_le_bytes());
        record[8..12].copy_from_slice(&1u32.to_le_bytes());
        record[12..16].copy_from_slice(&1u32.to_le_bytes());
        record[16..20].copy_from_slice(&checksum(&[row]).to_le_bytes());
        record
    }

    // Inner band 1: prefix + descriptor + one packed row, fully self-consistent.
    let band1_geometry = geometry.band(1).unwrap();
    let band1_descriptor = raw_descriptor(40, 0xaa);
    let band1_prefix = BandHeader {
        band: band1_geometry,
        planes: 1,
        descriptors_digest: checksum(&band1_descriptor),
    }
    .encode();
    let mut band1_payload = Vec::new();
    band1_payload.extend_from_slice(&band1_prefix);
    band1_payload.extend_from_slice(&band1_descriptor);
    band1_payload.push(0xaa);

    // Outer band 0 is itself a complete, checksum-valid band whose extent
    // contains band 1. Its own row byte sits before the nested payload.
    let nested_at = 64u32;
    let band0_descriptor = raw_descriptor(40, 0x55);
    let band0_geometry = geometry.band(0).unwrap();
    let band0_prefix = BandHeader {
        band: band0_geometry,
        planes: 1,
        descriptors_digest: checksum(&band0_descriptor),
    }
    .encode();
    let band0_length = nested_at + band1_payload.len() as u32 + 32;
    let mut payload = vec![0u8; band0_length as usize];
    payload[..20].copy_from_slice(&band0_prefix);
    payload[20..40].copy_from_slice(&band0_descriptor);
    payload[40] = 0x55;
    payload[nested_at as usize..nested_at as usize + band1_payload.len()]
        .copy_from_slice(&band1_payload);
    let band0_digest = checksum(&payload);

    let band0_offset = payload_start;
    let band1_offset = band0_offset + u64::from(nested_at);
    let entry0 = Entry {
        band: BandGeometry { ordinal: 0, y: 0, rows: 1 },
        offset: band0_offset,
        length: u64::from(band0_length),
        digest: band0_digest,
    };
    let entry1 = Entry {
        band: band1_geometry,
        offset: band1_offset,
        length: band1_payload.len() as u64,
        digest: checksum(&band1_payload),
    };

    let mut out = Vec::new();
    out.extend_from_slice(&header.encode());
    out.extend_from_slice(&entry0.encode());
    out.extend_from_slice(&entry1.encode());
    assert_eq!(out.len() as u64, payload_start);
    out.extend_from_slice(&payload);
    assert_eq!(out.len() as u64, band0_offset + u64::from(band0_length));
    out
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
