//! Behavioral tests for the version 2 windowed XOR anchor codec: bounded
//! neighborhood reconstruction and row-local corruption isolation, while
//! version 1 archives keep the original whole-band validation behavior.

use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::process::Command;

use bitcanopy::raster::{Raster, SampleRows};
use bitcanopy::{
    encode, Archive, Compression, DecodeOptions, EncodeOptions, ErrorKind, FormatVersion, Rect,
    RowCoverage, Stage,
};

fn u16le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn u32le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn u64le(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

/// Deterministic one-bit raster with varied runs so packet compression and
/// XOR deltas both exercise realistic row content.
fn one_bit_raster(width: u32, height: u32, seed: u32) -> Raster {
    let pixels: Vec<u8> = (0..height)
        .flat_map(|y| {
            (0..width).map(move |x| {
                let mixed = x
                    .wrapping_mul(31)
                    .wrapping_add(y.wrapping_mul(17))
                    .wrapping_add(seed)
                    ^ (x.wrapping_mul(y.wrapping_add(3)) >> 1);
                ((mixed >> ((x + y) % 8)) & 1) as u8
            })
        })
        .collect();
    Raster::new(width, height, 1, pixels).unwrap()
}

fn encode_xor(image: &Raster, band_rows: u16, format: FormatVersion, interval: u16) -> Vec<u8> {
    let options = EncodeOptions {
        band_rows,
        compression: Compression::XorRuns,
        format,
        xor_anchor_rows: interval,
        ..EncodeOptions::default()
    };
    let mut output = Cursor::new(Vec::new());
    let report = encode(image, &mut output, options).unwrap();
    assert!(report.geometry.band_count() >= 1);
    output.into_inner()
}

#[derive(Debug, Clone, Copy)]
struct PlaneLoc {
    band_offset: u64,
    band_len: u64,
    plane_abs: u64,
    plane_len: u32,
    codec: u8,
    interval: u16,
}

fn sole_plane(bytes: &[u8], ordinal: u32) -> PlaneLoc {
    let slot = 48 + ordinal as usize * 40;
    let band_offset = u64le(bytes, slot + 8);
    let band_len = u64le(bytes, slot + 16);
    let descriptor = band_offset as usize + 20;
    let codec = bytes[descriptor + 1];
    let interval = u16le(bytes, descriptor + 2);
    let plane_offset = u32le(bytes, descriptor + 4);
    let plane_len = u32le(bytes, descriptor + 8);
    PlaneLoc {
        band_offset,
        band_len,
        plane_abs: band_offset + u64::from(plane_offset),
        plane_len,
        codec,
        interval,
    }
}

/// Absolute archive offset of the framed record for band-relative row `row`,
/// jumping to the nearest anchor via the index and walking its records.
fn record_start(bytes: &[u8], loc: PlaneLoc, row: u32, interval: u32) -> u64 {
    let start = loc.plane_abs as usize;
    let payload = &bytes[start..start + loc.plane_len as usize];
    let count = u32le(payload, 0) as usize;
    let mut offsets = Vec::with_capacity(count);
    for index in 0..count {
        offsets.push(u32le(payload, 4 + 4 * index));
    }
    let anchor_row = (row / interval) * interval;
    let anchor_index = (anchor_row / interval) as usize;
    let mut relative = offsets[anchor_index] as usize;
    let mut current = anchor_row;
    while current < row {
        let body_len = u16le(payload, relative) as usize;
        relative += 2 + body_len + 4;
        current += 1;
    }
    loc.plane_abs + relative as u64
}

fn open_extract(bytes: &[u8], window: Rect) -> (bitcanopy::Recovered, bitcanopy::meter::WorkDelta) {
    let mut archive = Archive::open(Cursor::new(bytes.to_vec()), DecodeOptions::default()).unwrap();
    let before = archive.metrics();
    let recovered = archive.extract(window, 0).unwrap();
    let after = archive.metrics();
    (recovered, after.since(before).unwrap())
}

#[test]
fn tail_two_rows_of_thousand_row_band_rebuilds_at_most_96_plane_rows() {
    let (width, height) = (16u32, 1000u32);
    let image = one_bit_raster(width, height, 11);
    let bytes = encode_xor(&image, 1000, FormatVersion::V2, 96);

    // The new archive is generation 2 and uses the anchor codec with the
    // documented 96-row interval.
    assert_eq!(u16le(&bytes, 8), 2);
    let loc = sole_plane(&bytes, 0);
    assert_eq!(loc.codec, 3);
    assert_eq!(loc.interval, 96);

    let window = Rect::new(0, 998, width, 2).unwrap();
    let (recovered, work) = open_extract(&bytes, window);
    assert!(
        recovered.audit.is_clean(),
        "{}",
        unexpected_faults(&recovered.audit)
    );
    // Anchor grid 0,96,...,960; the tail window starts at relative row 998,
    // so the decoder rebuilds rows 960..999 = 40 plane rows (depth 1).
    assert_eq!(work.rows_started, 40);
    assert_eq!(work.rows_completed, 40);
    assert!(work.rows_completed <= 96, "bound in the task statement");
    assert_eq!(work.bands_verified, 1);

    let expected = image.view(window).unwrap();
    for row in 0..2 {
        assert_eq!(
            recovered.image.row(row).unwrap(),
            expected.row(row).unwrap(),
            "tail row {row} pixels"
        );
    }
    assert_eq!(
        recovered.image.coverage(),
        &[RowCoverage::Verified(0), RowCoverage::Verified(0)]
    );
}

#[test]
fn reconstructed_row_count_varies_with_the_window_neighborhood() {
    let width = 8u32;
    let image = one_bit_raster(width, 1000, 23);
    let bytes = encode_xor(&image, 1000, FormatVersion::V2, 96);

    // First two rows: anchor at 0, only two records rebuilt.
    let top = Rect::new(0, 0, width, 2).unwrap();
    let (top_result, top_work) = open_extract(&bytes, top);
    assert!(top_result.audit.is_clean());
    assert_eq!(top_work.rows_completed, 2);
    assert_eq!(top_result.image.row(0).unwrap(), image.row(0).unwrap());
    assert_eq!(top_result.image.row(1).unwrap(), image.row(1).unwrap());

    // A two-row window exactly on an anchor grid point rebuilds just the pair.
    let on_anchor = Rect::new(0, 96, width, 2).unwrap();
    let (anchor_result, anchor_work) = open_extract(&bytes, on_anchor);
    assert!(anchor_result.audit.is_clean());
    assert_eq!(anchor_work.rows_completed, 2);

    // The full band rebuilds every row through every anchor segment.
    let full = Rect::new(0, 0, width, 1000).unwrap();
    let (full_result, full_work) = open_extract(&bytes, full);
    assert!(full_result.audit.is_clean(), "{}", unexpected_faults(&full_result.audit));
    assert_eq!(full_work.rows_completed, 1000);
    for y in 0..1000 {
        assert_eq!(full_result.image.row(y).unwrap(), image.row(y).unwrap(), "row {y}");
    }
}

#[test]
fn corruption_outside_the_anchor_neighborhood_does_not_taint_the_window() {
    let width = 16u32;
    let image = one_bit_raster(width, 1000, 31);
    let mut bytes = encode_xor(&image, 1000, FormatVersion::V2, 96);
    let loc = sole_plane(&bytes, 0);

    // Damage the very first anchor record (row 0), far before the tail anchor
    // at row 960. The tail read seeks directly to anchor 960 and never reads it.
    let row0 = record_start(&bytes, loc, 0, 96);
    bytes[(row0 + 2) as usize] ^= 0xFF;

    let window = Rect::new(0, 998, width, 2).unwrap();
    let (recovered, work) = open_extract(&bytes, window);
    assert!(recovered.audit.is_clean(), "{}", unexpected_faults(&recovered.audit));
    assert_eq!(work.rows_completed, 40);
    assert_eq!(
        recovered.image.coverage(),
        &[RowCoverage::Verified(0), RowCoverage::Verified(0)]
    );
    assert_eq!(recovered.image.sample(0, 998), image.pixel(0, 998));
    assert_eq!(recovered.image.sample(0, 999), image.pixel(0, 999));
}

#[test]
fn corrupt_tail_record_rejects_only_that_row_and_keeps_the_good_row() {
    let width = 16u32;
    let image = one_bit_raster(width, 1000, 47);
    let mut bytes = encode_xor(&image, 1000, FormatVersion::V2, 96);
    let loc = sole_plane(&bytes, 0);

    // Flip the CRC byte of the final record (band-relative row 999).
    let last = record_start(&bytes, loc, 999, 96);
    let body_len = u16le(&bytes, last as usize) as u64;
    let crc_index = last + 2 + body_len + 3;
    bytes[crc_index as usize] ^= 0x01;

    let window = Rect::new(0, 998, width, 2).unwrap();
    let (recovered, _work) = open_extract(&bytes, window);
    assert!(!recovered.audit.is_clean());
    assert_eq!(
        recovered.image.coverage(),
        &[RowCoverage::Verified(0), RowCoverage::Rejected(0)]
    );
    // Row 998 is independently confirmable from the intact chain.
    assert_eq!(recovered.image.sample(3, 998), image.pixel(3, 998));
    assert_eq!(recovered.image.sample(15, 998), image.pixel(15, 998));
    // Row 999's bits must not be published.
    assert_eq!(recovered.image.sample(0, 999), None);
    assert_eq!(recovered.image.sample(15, 999), None);

    let faults: Vec<_> = recovered.audit.faults().collect();
    assert_eq!(faults.len(), 1, "expected one row fault, got {faults:?}");
    assert_eq!(faults[0].kind, ErrorKind::Checksum);
    assert_eq!(faults[0].band, Some(0));
    assert_eq!(faults[0].plane, Some(0));
    assert_eq!(faults[0].row, Some(999));
    let row_faults: Vec<_> = recovered.audit.row_faults().collect();
    assert_eq!(row_faults.len(), 1);
    assert_eq!(row_faults[0].row, 999);
}

#[test]
fn corrupt_context_row_in_the_dependency_cone_rejects_all_window_rows() {
    let width = 16u32;
    let image = one_bit_raster(width, 1000, 53);
    let mut bytes = encode_xor(&image, 1000, FormatVersion::V2, 96);
    let loc = sole_plane(&bytes, 0);

    // Damage record for row 980: it lies between the tail anchor (960) and the
    // window (998..999), so every window row's XOR chain depends on it.
    let damaged = record_start(&bytes, loc, 980, 96);
    bytes[(damaged + 2) as usize] ^= 0x5A;

    let window = Rect::new(0, 998, width, 2).unwrap();
    let (recovered, _work) = open_extract(&bytes, window);
    assert!(!recovered.audit.is_clean());
    assert_eq!(
        recovered.image.coverage(),
        &[RowCoverage::Rejected(0), RowCoverage::Rejected(0)]
    );
    let rows: Vec<u32> = recovered.audit.row_faults().map(|fault| fault.row).collect();
    assert_eq!(rows, vec![998, 999]);
    for fault in recovered.audit.faults() {
        assert_eq!(fault.kind, ErrorKind::Checksum);
    }
}

#[test]
fn damage_in_another_band_does_not_drag_down_the_selected_tail_band() {
    let width = 16u32;
    let image = one_bit_raster(width, 1000, 61);
    // Two 500-row bands; the tail window lives in ordinal 1.
    let bytes = encode_xor(&image, 500, FormatVersion::V2, 96);
    let mut bytes = bytes;
    let band0 = sole_plane(&bytes, 0);
    let band1 = sole_plane(&bytes, 1);
    assert_eq!(band1.band_offset, band0.band_offset + band0.band_len);

    // Corrupt row 0 anchor record of band 0 (never selected by the window).
    let row0 = record_start(&bytes, band0, 0, 96);
    bytes[(row0 + 2) as usize] ^= 0xFF;

    let window = Rect::new(0, 998, width, 2).unwrap();
    let (recovered, work) = open_extract(&bytes, window);
    assert!(recovered.audit.is_clean(), "{}", unexpected_faults(&recovered.audit));
    assert_eq!(work.bands_started, 1);
    assert_eq!(work.bands_verified, 1);
    // Band 1 tail anchor is relative row 480 (absolute 980); span 480..500 = 20.
    assert_eq!(work.rows_completed, 20);
    assert_eq!(
        recovered.image.coverage(),
        &[RowCoverage::Verified(1), RowCoverage::Verified(1)]
    );
    assert_eq!(recovered.image.sample(7, 998), image.pixel(7, 998));
    assert_eq!(recovered.image.sample(7, 999), image.pixel(7, 999));
}

#[test]
fn version_1_archives_keep_the_full_band_validation_behavior() {
    let width = 16u32;
    let image = one_bit_raster(width, 1000, 71);

    // Clean version 1 XOR archive: a tail read still rebuilds all 1000 rows and
    // passes the whole-band and plane checksums.
    let v1 = encode_xor(&image, 1000, FormatVersion::V1, 96);
    assert_eq!(u16le(&v1, 8), 1);
    let loc = sole_plane(&v1, 0);
    assert_eq!(loc.codec, 2);
    let window = Rect::new(0, 998, width, 2).unwrap();
    let (recovered, work) = open_extract(&v1, window);
    assert!(recovered.audit.is_clean(), "{}", unexpected_faults(&recovered.audit));
    assert_eq!(work.rows_completed, 1000);
    assert_eq!(recovered.image.row(0).unwrap(), image.row(998).unwrap());
    assert_eq!(recovered.image.row(1).unwrap(), image.row(999).unwrap());

    // Any payload damage triggers the original whole-band checksum gate: the
    // entire band intersection is rejected before a plane row is rebuilt.
    let mut damaged = v1.clone();
    let payload_damage = loc.band_offset + 40 + 5; // inside the XOR plane payload
    damaged[payload_damage as usize] ^= 0x01;
    let mut archive = Archive::open(Cursor::new(damaged), DecodeOptions::default()).unwrap();
    let before = archive.metrics();
    let recovered = archive.extract(window, 0).unwrap();
    let work = archive.metrics().since(before).unwrap();
    assert!(!recovered.audit.is_clean());
    assert_eq!(work.rows_started, 0);
    assert_eq!(
        recovered.image.coverage(),
        &[RowCoverage::Rejected(0), RowCoverage::Rejected(0)]
    );
    let fault = recovered.audit.faults().next().unwrap();
    assert_eq!(fault.kind, ErrorKind::Checksum);
    assert_eq!(fault.stage, Stage::BandChecksum);
    assert_eq!(fault.band, Some(0));
}

#[test]
fn depth_three_planes_combine_row_status_per_raster_row() {
    let width = 13u32;
    let height = 1000u32;
    let pixels: Vec<u8> = (0..height)
        .flat_map(|y| {
            (0..width).map(move |x| ((x + 5 * y + ((x ^ y) >> 1)) % 8) as u8)
        })
        .collect();
    let image = Raster::new(width, height, 3, pixels).unwrap();
    let mut bytes = encode_xor(&image, 1000, FormatVersion::V2, 96);

    // Clean tail read is pixel-exact across all three bit planes.
    let window = Rect::new(0, 998, width, 2).unwrap();
    let (clean, clean_work) = open_extract(&bytes, window);
    assert!(clean.audit.is_clean(), "{}", unexpected_faults(&clean.audit));
    assert_eq!(clean_work.rows_completed, 40 * 3);
    for y in 0..2 {
        assert_eq!(clean.image.row(y).unwrap(), image.view(window).unwrap().row(y).unwrap());
    }

    // Damage the final CRC byte of the last plane (bit 2) last row record.
    let slot = 48usize; // one band -> directory entry 0
    let band_offset = u64le(&bytes, slot + 8) as usize;
    let band_len = u64le(&bytes, slot + 16) as usize;
    bytes[band_offset + band_len - 1] ^= 0x01;

    let (damaged, _work) = open_extract(&bytes, window);
    assert!(!damaged.audit.is_clean());
    assert_eq!(
        damaged.image.coverage(),
        &[RowCoverage::Verified(0), RowCoverage::Rejected(0)]
    );
    // Row 998 has all three planes intact.
    assert_eq!(damaged.image.sample(4, 998), image.pixel(4, 998));
    // Row 999 lacks bit 2, so the whole sample row is unpublished.
    assert_eq!(damaged.image.sample(4, 999), None);
    let faults: Vec<_> = damaged.audit.faults().collect();
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].plane, Some(2));
    assert_eq!(faults[0].row, Some(999));
}

#[test]
fn cli_pack_and_tail_extract_report_the_bounded_row_count() {
    let dir = std::env::temp_dir().join(format!(
        "bitcanopy-windowed-test-{}-{}",
        std::process::id(),
        "cli"
    ));
    fs::create_dir_all(&dir).unwrap();
    let pgm: PathBuf = dir.join("long.pgm");
    let btc: PathBuf = dir.join("long.btc");
    let crop: PathBuf = dir.join("tail.pgm");
    let mut pgm_bytes = Vec::new();
    pgm_bytes.extend_from_slice(b"P5\n16 1000\n1\n");
    pgm_bytes.extend(std::iter::repeat_n(0u8, 8000));
    pgm_bytes.extend(std::iter::repeat_n(1u8, 8000));
    fs::write(&pgm, &pgm_bytes).unwrap();

    let bin = env!("CARGO_BIN_EXE_bitcanopy");
    let pack = Command::new(bin)
        .args(["pack", pgm.to_str().unwrap(), btc.to_str().unwrap(), "--band-rows", "1000", "--codec", "xor-runs"])
        .output()
        .unwrap();
    assert!(pack.status.success(), "pack failed: {}", String::from_utf8_lossy(&pack.stderr));

    let extract = Command::new(bin)
        .args(["extract", btc.to_str().unwrap(), crop.to_str().unwrap(), "--window", "0,998,16,2", "--metrics"])
        .output()
        .unwrap();
    assert!(extract.status.success(), "extract failed: {}", String::from_utf8_lossy(&extract.stderr));
    let stdout = String::from_utf8_lossy(&extract.stdout);
    assert!(stdout.contains("plane_rows_completed=40"), "metrics:\n{stdout}");

    // Explicit version 1 output retains the old full rebuild.
    let v1_btc = dir.join("v1.btc");
    let v1_crop = dir.join("v1-tail.pgm");
    let pack_v1 = Command::new(bin)
        .args([
            "pack", pgm.to_str().unwrap(), v1_btc.to_str().unwrap(), "--band-rows", "1000",
            "--codec", "xor-runs", "--format", "1",
        ])
        .output()
        .unwrap();
    assert!(pack_v1.status.success(), "pack v1 failed: {}", String::from_utf8_lossy(&pack_v1.stderr));
    let extract_v1 = Command::new(bin)
        .args(["extract", v1_btc.to_str().unwrap(), v1_crop.to_str().unwrap(), "--window", "0,998,16,2", "--metrics"])
        .output()
        .unwrap();
    assert!(extract_v1.status.success(), "extract v1 failed: {}", String::from_utf8_lossy(&extract_v1.stderr));
    let stdout_v1 = String::from_utf8_lossy(&extract_v1.stdout);
    assert!(stdout_v1.contains("plane_rows_completed=1000"), "v1 metrics:\n{stdout_v1}");

    let _ = fs::remove_dir_all(&dir);
}

fn unexpected_faults(report: &bitcanopy::AuditReport) -> String {
    report
        .faults()
        .map(|fault| fault.to_string())
        .collect::<Vec<_>>()
        .join("; ")
}
