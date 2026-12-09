//! Bit-plane-level salvage tests for the E04 recovery contract:
//! a crop crossing three bands must keep delivering every independently
//! verifiable bit of a band that lost a single plane, with a per-pixel known-bit
//! mask that separates unknown bits from verified zeros, while healthy bands
//! keep their full, in-position delivery.

use std::io::Cursor;

use bitcanopy::encode::{encode, LayoutOrder};
use bitcanopy::raster::{
    write_bit_coverage_pgm, write_coverage_pgm, write_pgm, CompareSink, PgmReader, PgmSink,
    RecoveryPolicy, SampleRows,
};
use bitcanopy::{
    Archive, Compression, DecodeOptions, EncodeOptions, ErrorKind, Limits, Raster, Rect,
    RowCoverage,
};

fn reference() -> Raster {
    let pixels = (0..7).flat_map(|y| (0..13).map(move |x| reference_sample(x, y))).collect();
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
    (file.into_inner(), reference)
}

fn band_start(bytes: &[u8], index: usize) -> usize {
    let start = 48 + index * 40;
    u64::from_le_bytes(bytes[start + 8..start + 16].try_into().unwrap()) as usize
}

/// Returns the absolute payload start of descriptor `bit` in the given band,
/// reading the checksummed plane table directly.
fn plane_payload_start(bytes: &[u8], ordinal: u32, want_bit: u8) -> u64 {
    let offset = band_start(bytes, ordinal as usize) as u64;
    let plane_count = bytes[offset as usize + 14] as usize;
    let table_start = offset as usize + 20;
    let table = &bytes[table_start..table_start + plane_count * 20];
    for record in table.chunks_exact(20) {
        if record[0] == want_bit {
            let relative = u32::from_le_bytes(record[4..8].try_into().unwrap());
            return offset + u64::from(relative);
        }
    }
    panic!("band {ordinal} has no plane descriptor for bit {want_bit}");
}

/// Corrupts one byte of the bit-0 plane payload of middle band ordinal 1.
fn corrupt_middle_bit0(bytes: &mut Vec<u8>, mode: Compression) {
    let start = plane_payload_start(bytes, 1, 0) as usize;
    // For raw planes the chosen byte is reconstructed sample data; for packet
    // codecs it sits in the row stream and may also break syntax. Either way
    // the plane's own verification fails and only that plane is withheld.
    let offset = match mode {
        Compression::Raw => 2usize,
        _ => 0,
    };
    bytes[start + offset] ^= 0x01;
}

fn read_pgm_samples(bytes: &[u8]) -> (u32, u32, u8, Vec<u8>) {
    let mut reader = PgmReader::open(Cursor::new(bytes)).unwrap();
    let header = reader.header();
    let width = header.width as usize;
    let height = header.height as usize;
    let mut samples = Vec::with_capacity(width * height);
    let mut row = vec![0u8; width];
    while reader.next_row(&mut row).unwrap() {
        samples.extend_from_slice(&row);
    }
    reader.finish().unwrap();
    (header.width, header.height, header.max_sample, samples)
}

fn full_rect() -> Rect {
    Rect::new(0, 0, 13, 7).unwrap()
}
/// A crop crossing all three bands: rows 1-2 (band 0), 3-5 (band 1), row 6 (band 2).
fn crop3_rect() -> Rect {
    Rect::new(2, 1, 9, 6).unwrap()
}
const DEPTH_MASK: u8 = 0b111;
/// Middle band loses bit plane 0; bits 1 and 2 remain independently verified.
const MIDDLE_MASK: u8 = 0b110;

#[test]
fn one_dead_plane_keeps_other_bits_with_per_pixel_known_mask() {
    let (mut bytes, image) = setup(Compression::Raw);
    corrupt_middle_bit0(&mut bytes, Compression::Raw);

    let mut opened = Archive::open(Cursor::new(bytes.clone()), DecodeOptions::default()).unwrap();
    let recovered = opened.extract(full_rect(), 0).unwrap();
    let audit = &recovered.audit;

    // The middle band is delivered as a verified report with isolated faults.
    assert_eq!(audit.events.len(), 3);
    assert_eq!(audit.verified(), 2, "outer bands are fully clean");
    assert_eq!(audit.partial(), 1);
    assert_eq!(audit.rejected(), 0);
    assert!(!audit.is_clean());
    let middle = audit.events[1].report().expect("middle band still contributes");
    assert_eq!(middle.entry.band.ordinal, 1);
    assert_eq!(middle.known_mask(), MIDDLE_MASK);
    assert!(!middle.is_complete());
    assert_eq!(middle.planes().map(|plane| plane.bit).collect::<Vec<_>>(), vec![1, 2]);
    let plane_fault = middle.plane_faults().find(|f| f.plane == Some(0)).expect("bit-0 plane fault");
    assert_eq!(plane_fault.kind, ErrorKind::Checksum);
    assert!(audit
        .all_faults()
        .any(|f| f.band == Some(1) && f.stage == bitcanopy::Stage::BandChecksum));

    let canvas = &recovered.image;
    assert_eq!(canvas.known_bits().len(), 13 * 7);
    assert_eq!(
        canvas.coverage(),
        &[
            RowCoverage::Verified(0),
            RowCoverage::Verified(0),
            RowCoverage::Verified(0),
            RowCoverage::Partial { band: 1, known: MIDDLE_MASK },
            RowCoverage::Partial { band: 1, known: MIDDLE_MASK },
            RowCoverage::Partial { band: 1, known: MIDDLE_MASK },
            RowCoverage::Verified(2),
        ],
    );

    for y in 0..7u32 {
        for x in 0..13u32 {
            let mask = canvas.known_mask(x, y).unwrap();
            let expected_mask = if (3..6).contains(&y) { MIDDLE_MASK } else { DEPTH_MASK };
            assert_eq!(mask, expected_mask, "mask at x={x} y={y}");
            let delivered = canvas.sample(x, y).unwrap();
            let truth = image.pixel(x, y).unwrap();
            for bit in 0..3u8 {
                if mask & (1 << bit) != 0 {
                    assert_eq!(
                        (delivered >> bit) & 1,
                        (truth >> bit) & 1,
                        "verified bit {bit} mismatch at x={x} y={y}"
                    );
                }
            }
            if (3..6).contains(&y) {
                assert_eq!(delivered & !MIDDLE_MASK, 0);
                assert!(!canvas.is_bit_known(x, y, 0).unwrap());
                assert!(canvas.is_bit_known(x, y, 1).unwrap());
                assert!(canvas.is_bit_known(x, y, 2).unwrap());
                let evidence = canvas.evidence(x, y).unwrap();
                assert_eq!(evidence.known_value(), truth & MIDDLE_MASK);
                // Unknown bit 0 is distinct from a verified zero: the mask must
                // not claim it even when the assembled byte reads zero there.
                if (truth & 1) == 0 {
                    assert_eq!(delivered & 1, 0);
                    assert_eq!(mask & 1, 0);
                } else {
                    assert_eq!(delivered & 1, 0, "an unknown one must not be reconstructed as one");
                }
            } else {
                assert_eq!(delivered, truth, "outer band pixel x={x} y={y}");
            }
        }
    }
    assert!(canvas.has_holes());
    assert!(canvas.require_complete().is_err());
    assert_eq!(canvas.partial_rows(), 3);

    // The bit-coverage PGM round-trips to exactly the per-pixel mask map.
    let mut bit_pgm = Vec::new();
    write_bit_coverage_pgm(&mut bit_pgm, canvas).unwrap();
    let (w, h, max, samples) = read_pgm_samples(&bit_pgm);
    assert_eq!((w, h, max), (13, 7, 255));
    assert_eq!(samples, canvas.known_bits());
}

#[test]
fn cross_three_band_crop_delivers_partial_middle_in_window_coordinates() {
    let (mut bytes, image) = setup(Compression::Raw);
    corrupt_middle_bit0(&mut bytes, Compression::Raw);
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let recovered = opened.extract(crop3_rect(), 0).unwrap();
    let canvas = &recovered.image;

    assert_eq!(canvas.window(), crop3_rect());
    for wy in 0..crop3_rect().height() {
        let y = crop3_rect().y() + wy;
        for wx in 0..crop3_rect().width() {
            let x = crop3_rect().x() + wx;
            let mask = canvas.known_mask(x, y).unwrap();
            let expected_mask = if (3..6).contains(&y) { MIDDLE_MASK } else { DEPTH_MASK };
            assert_eq!(mask, expected_mask, "crop wx={wx} wy={wy} (x={x} y={y})");
            let delivered = canvas.row(wy).unwrap()[wx as usize];
            let truth = image.pixel(x, y).unwrap();
            assert_eq!(delivered & mask, truth & mask);
            if mask == DEPTH_MASK {
                assert_eq!(delivered, truth);
            }
        }
    }
    assert_eq!(
        canvas.coverage(),
        &[
            RowCoverage::Verified(0),
            RowCoverage::Verified(0),
            RowCoverage::Partial { band: 1, known: MIDDLE_MASK },
            RowCoverage::Partial { band: 1, known: MIDDLE_MASK },
            RowCoverage::Partial { band: 1, known: MIDDLE_MASK },
            RowCoverage::Verified(2),
        ],
    );
}

#[test]
fn plane_salvage_works_for_every_codec() {
    for mode in [Compression::Raw, Compression::ZeroRuns, Compression::XorRuns, Compression::Adaptive] {
        let (mut bytes, image) = setup(mode);
        corrupt_middle_bit0(&mut bytes, mode);
        let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
        let recovered = opened.extract(full_rect(), 0).unwrap();
        let middle = recovered.audit.events[1].report().expect("middle band contributes");
        assert_eq!(middle.known_mask(), MIDDLE_MASK, "{mode:?}");
        assert_eq!(middle.planes().count(), 2, "{mode:?}");
        for y in 3..6u32 {
            let row = recovered.image.row(y).unwrap();
            for x in 0..13u32 {
                let delivered = row[x as usize];
                let truth = image.pixel(x, y).unwrap();
                assert_eq!(delivered & MIDDLE_MASK, truth & MIDDLE_MASK, "{mode:?} x={x} y={y}");
                assert_eq!(recovered.image.known_mask(x, y), Some(MIDDLE_MASK), "{mode:?}");
            }
        }
        for y in [0u32, 1, 2, 6] {
            assert_eq!(recovered.image.row(y).unwrap(), image.row(y).unwrap(), "{mode:?} y={y}");
        }
    }
}

#[test]
fn unconfirmable_identity_or_table_keeps_whole_band_unknown() {
    // (a) Corrupt the band prefix spatial identity: coordinates/ownership cannot
    // be confirmed -> the entire middle band stays unknown, mask all zero.
    let (mut bytes, _image) = setup(Compression::Raw);
    let middle = band_start(&bytes, 1);
    bytes[middle + 4] ^= 0x01; // ordinal low byte of the BNDC prefix
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let recovered = opened.extract(full_rect(), 6).unwrap();
    assert_eq!(recovered.audit.rejected(), 1);
    let fault = recovered.audit.faults().next().unwrap();
    assert_eq!(fault.band, Some(1));
    assert!(matches!(fault.kind, ErrorKind::BandIdentity | ErrorKind::Checksum));
    let canvas = &recovered.image;
    for y in 3..6u32 {
        for x in 0..13u32 {
            assert_eq!(canvas.known_mask(x, y), Some(0), "no bit weight is trustworthy");
            assert_eq!(canvas.sample(x, y), None);
        }
        assert_eq!(canvas.row(y).unwrap(), &[6u8; 13]);
    }
    assert_eq!(canvas.coverage_at(4), Some(RowCoverage::Rejected(1)));
    assert_eq!(canvas.coverage_at(6), Some(RowCoverage::Verified(2)));

    // (b) Corrupt a plane-table byte so the table checksum fails: bit weights
    // and ranges are unconfirmable -> whole band rejected.
    let (mut bytes, image) = setup(Compression::Raw);
    let table_start = band_start(&bytes, 1) + 20;
    bytes[table_start + 2] ^= 0xFF; // inside the first descriptor
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let recovered = opened.extract(full_rect(), 0).unwrap();
    assert_eq!(recovered.audit.rejected(), 1);
    let fault = recovered.audit.faults().next().unwrap();
    assert_eq!(fault.band, Some(1));
    assert_eq!(fault.stage, bitcanopy::Stage::PlaneDescriptor);
    for y in 3..6u32 {
        for x in 0..13u32 {
            assert_eq!(recovered.image.known_mask(x, y), Some(0));
            assert_eq!(recovered.image.sample(x, y), None);
        }
    }
    for y in [0u32, 6] {
        assert_eq!(recovered.image.row(y).unwrap(), image.row(y).unwrap());
    }
}

#[test]
fn streaming_sink_matches_canvas_for_partial_band_and_writes_bit_coverage() {
    let (mut bytes, _image) = setup(Compression::Raw);
    corrupt_middle_bit0(&mut bytes, Compression::Raw);

    let canvas_recovered = Archive::open(Cursor::new(bytes.clone()), DecodeOptions::default())
        .unwrap()
        .extract(full_rect(), 0)
        .unwrap();
    let canvas = &canvas_recovered.image;

    let mut pixel_out = Vec::new();
    let mut coverage_out = Vec::new();
    let mut bit_out = Vec::new();
    {
        let bit_writer: Option<Box<dyn std::io::Write + '_>> = Some(Box::new(&mut bit_out));
        let mut sink = PgmSink::new_with_bit_coverage(
            &mut pixel_out,
            Some(&mut coverage_out),
            bit_writer,
            full_rect(),
            3,
            0,
            RecoveryPolicy::FillHoles,
            Limits::default(),
        )
        .unwrap();
        let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
        let audit = opened.visit_window(full_rect(), &mut sink).unwrap();
        assert_eq!(audit.partial(), 1);
        let (_, _, stats) = sink.finish().unwrap();
        assert_eq!(stats.verified_rows, 7);
        assert_eq!(stats.filled_rows, 0);
    }

    let mut canvas_pgm = Vec::new();
    write_pgm(&mut canvas_pgm, canvas).unwrap();
    assert_eq!(pixel_out, canvas_pgm);

    let mut expected_cov = Vec::new();
    write_coverage_pgm(&mut expected_cov, canvas).unwrap();
    assert_eq!(coverage_out, expected_cov);

    let mut expected_bit = Vec::new();
    write_bit_coverage_pgm(&mut expected_bit, canvas).unwrap();
    assert_eq!(bit_out, expected_bit);
    let (_, _, max, samples) = read_pgm_samples(&bit_out);
    assert_eq!(max, 255);
    assert_eq!(samples, canvas.known_bits());
}

#[test]
fn compare_sink_checks_only_known_bits_and_counts_partial_pixels() {
    let (mut bytes, image) = setup(Compression::Raw);
    corrupt_middle_bit0(&mut bytes, Compression::Raw);

    let mut reference_pgm = Vec::new();
    write_pgm(&mut reference_pgm, &image).unwrap();

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let mut sink = CompareSink::open(
        Cursor::new(reference_pgm),
        opened.geometry(),
        full_rect(),
        16,
        Limits::default(),
    )
    .unwrap();
    let audit = opened.visit_window(full_rect(), &mut sink).unwrap();
    assert_eq!(audit.partial(), 1);
    let report = sink.finish().unwrap();
    assert_eq!(report.compared, 13 * 7);
    assert_eq!(report.different, 0, "known planes still match the reference");
    assert_eq!(report.unavailable, 0);
    assert_eq!(report.partial, 13 * 3, "three middle rows are partially known");
    assert!(!report.exact());
    assert!(report.matches_where_available());
}

#[test]
fn legacy_damage_offset_in_middle_plane_now_salvages_sibling_bits() {
    // The exact mutation the baseline strict test used at band_start(1)+96:
    // it lands inside band 1's bit-0 raw payload (relative 92..98). The new
    // contract keeps planes 1 and 2 instead of discarding the whole band.
    let (mut bytes, image) = setup(Compression::Raw);
    let legacy_offset = band_start(&bytes, 1) + 96;
    bytes[legacy_offset] ^= 1;

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let recovered = opened.extract(full_rect(), 6).unwrap();
    let canvas = &recovered.image;
    for y in 3..6u32 {
        for x in 0..13u32 {
            assert_eq!(canvas.known_mask(x, y), Some(MIDDLE_MASK));
            let delivered = canvas.sample(x, y).unwrap();
            let truth = image.pixel(x, y).unwrap();
            assert_eq!(delivered & MIDDLE_MASK, truth & MIDDLE_MASK);
        }
        // Fill=6 only occupies the unknown bit 0; fill's bit 0 is 0 (6=110),
        // so the row's known bits equal the reference's high bits.
        assert_eq!(canvas.row(y).unwrap()[..], image.row(y).unwrap().iter().map(|v| v & MIDDLE_MASK).collect::<Vec<_>>());
    }
    for y in [0u32, 1, 2, 6] {
        assert_eq!(canvas.row(y).unwrap(), image.row(y).unwrap());
    }
}

#[test]
fn invalid_bit_weight_descriptor_leaves_that_bit_unknown_but_others_deliver() {
    use bitcanopy::format::checksum;

    let (mut bytes, image) = setup(Compression::Raw);
    let offset = band_start(&bytes, 1) as u64;
    let plane_count = bytes[offset as usize + 14] as usize;
    let table_start = offset as usize + 20;
    let table_len = plane_count * 20;

    // Rewrite the bit-0 descriptor's sample-bit index to an out-of-depth value
    // and recompute the plane-table checksum in the band prefix, so the table
    // itself is trustworthy but that plane's bit weight is not attributable.
    let mut patched = false;
    for record_index in 0..plane_count {
        let rec = table_start + record_index * 20;
        if bytes[rec] == 0 {
            bytes[rec] = 5; // depth is 3: bit 5 is impossible
            patched = true;
            break;
        }
    }
    assert!(patched);
    let digest = checksum(&bytes[table_start..table_start + table_len]);
    bytes[offset as usize + 16..offset as usize + 20].copy_from_slice(&digest.to_le_bytes());

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let recovered = opened.extract(full_rect(), 0).unwrap();
    let middle = recovered.audit.events[1].report().expect("middle band contributes");
    assert_eq!(middle.known_mask(), MIDDLE_MASK);
    assert_eq!(middle.planes().count(), 2);
    assert!(middle.faults().any(|f| f.plane == Some(5) && f.kind == ErrorKind::PlaneIdentity));
    for y in 3..6u32 {
        for x in 0..13u32 {
            assert_eq!(recovered.image.known_mask(x, y), Some(MIDDLE_MASK));
            let delivered = recovered.image.sample(x, y).unwrap();
            assert_eq!(delivered & MIDDLE_MASK, image.pixel(x, y).unwrap() & MIDDLE_MASK);
        }
    }
}

#[test]
fn fill_value_occupies_only_unknown_bits_and_mask_stays_truthful() {
    let (mut bytes, _image) = setup(Compression::Raw);
    corrupt_middle_bit0(&mut bytes, Compression::Raw);
    let recovered = Archive::open(Cursor::new(bytes), DecodeOptions::default())
        .unwrap()
        .extract(full_rect(), 7)
        .unwrap();
    let canvas = &recovered.image;
    for y in 3..6u32 {
        for x in 0..13u32 {
            assert_eq!(canvas.known_mask(x, y), Some(MIDDLE_MASK));
            let evidence = canvas.evidence(x, y).unwrap();
            assert_eq!(evidence.sample & MIDDLE_MASK, evidence.known_value());
            assert_eq!(evidence.sample & 1, 1, "fill supplies the unknown bit");
        }
    }
    assert_eq!(canvas.sample(0, 0), Some(reference().pixel(0, 0).unwrap()));
}
