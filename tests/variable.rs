use std::io::Cursor;

use bitcanopy::encode::{encode_variable, LayoutOrder, RowEncoder};
use bitcanopy::raster::{PreparedRepack, RepackOptions, SampleRows};
use bitcanopy::{
    Archive, Compression, DecodeOptions, EncodeOptions, ErrorKind, Geometry, Limits, Raster, Rect,
    RowCoverage, Stage,
};

fn reference(width: u32, height: u32, depth: u8) -> Raster {
    let mask = (1u16 << depth) - 1;
    let pixels = (0..height)
        .flat_map(|y| (0..width).map(move |x| ((x + 7 * y + ((x ^ y) >> 2)) % u32::from(mask)) as u8))
        .collect();
    Raster::new(width, height, depth, pixels).unwrap()
}

fn variable_heights() -> Vec<u16> {
    // Alternating short and tall bands, including the 1024-row write ceiling.
    vec![1, 1024, 3, 500, 7, 29]
}

#[test]
fn variable_geometry_tracks_every_band_extent() {
    let heights = variable_heights();
    let total: u32 = heights.iter().map(|rows| u32::from(*rows)).sum();
    let geometry = Geometry::from_heights(11, total, 3, &heights).unwrap();
    assert!(geometry.variable());
    assert_eq!(geometry.band_rows(), 0);
    assert_eq!(geometry.band_count(), heights.len() as u32);
    let mut cursor = 0u32;
    for (ordinal, rows) in heights.iter().enumerate() {
        let band = geometry.band(ordinal as u32).unwrap();
        assert_eq!((band.y, band.rows), (cursor, *rows));
        assert_eq!(geometry.band_height(ordinal as u32), Some(*rows));
        cursor += u32::from(*rows);
    }
    assert_eq!(cursor, total);
}

#[test]
fn variable_layout_is_rejected_unless_heights_partition_the_raster() {
    let error = Geometry::from_heights(4, 10, 1, &[4, 5]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Dimensions);
    let error = Geometry::from_heights(4, 10, 1, &[4, 0, 6]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Dimensions);
    let error = Geometry::from_heights(4, 10, 1, &[4, 1025, 6]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Dimensions);
    let error = Geometry::from_heights(4, 10, 1, &[]).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Dimensions);
}

fn pack_variable(mode: Compression, heights: &[u16]) -> (Vec<u8>, Raster) {
    let total: u32 = heights.iter().map(|rows| u32::from(*rows)).sum();
    let image = reference(13, total, 3);
    let options = EncodeOptions {
        compression: mode,
        band_order: LayoutOrder::Reverse,
        plane_order: LayoutOrder::Reverse,
        ..EncodeOptions::default()
    };
    let mut file = Cursor::new(Vec::new());
    encode_variable(&image, &mut file, options, heights).unwrap();
    (file.into_inner(), image)
}

#[test]
fn variable_archive_round_trips_under_every_codec_and_physical_order() {
    for mode in [Compression::Raw, Compression::ZeroRuns, Compression::XorRuns, Compression::Adaptive] {
        let heights = variable_heights();
        let (bytes, image) = pack_variable(mode, &heights);
        // Version 2 marker: version field 2 and a zero nominal band height.
        assert_eq!(u16::from_le_bytes(bytes[8..10].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 0);
        let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
        assert!(opened.geometry().variable());
        assert_eq!(opened.geometry().band_count(), heights.len() as u32);

        let full = opened.extract(opened.geometry().full_rect(), 0).unwrap();
        assert!(full.audit.is_clean(), "{mode:?}: {:?}", full.audit.faults().collect::<Vec<_>>());
        for y in 0..image.height() {
            assert_eq!(full.image.row(y).unwrap(), image.row(y).unwrap(), "{mode:?} row {y}");
        }
    }
}

#[test]
fn windows_crossing_band_boundaries_land_every_pixel_on_its_row() {
    let heights = variable_heights();
    let total: u32 = heights.iter().map(|rows| u32::from(*rows)).sum();
    let (bytes, image) = pack_variable(Compression::Adaptive, &heights);
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();

    // Boundary between the 1-row band and the 1024-row band.
    let window = Rect::new(3, 0, 9, 4).unwrap();
    let recovered = opened.extract(window, 0).unwrap();
    assert!(recovered.audit.is_clean());
    let expected = image.view(window).unwrap();
    for y in 0..window.height() {
        assert_eq!(recovered.image.row(y).unwrap(), expected.row(y).unwrap(), "top window row {y}");
    }

    // A window straddling several short/tall boundaries near the tail.
    let tail_start = total - 40;
    let window = Rect::new(1, tail_start, 11, 37).unwrap();
    let recovered = opened.extract(window, 0).unwrap();
    assert!(recovered.audit.is_clean());
    let expected = image.view(window).unwrap();
    for y in 0..window.height() {
        assert_eq!(recovered.image.row(y).unwrap(), expected.row(y).unwrap(), "tail window row {y}");
    }

    // The plan must select every band owning a window row, including the tall one.
    let plan = opened.catalog().plan(window).unwrap();
    assert_eq!(plan.range().start, 3);
    assert_eq!(plan.range().end, 6);
    assert_eq!(recovered.image.coverage().iter().filter(|row| row.is_verified()).count(), 37);
}

#[test]
fn a_damaged_middle_band_marks_exactly_its_row_interval() {
    let heights = variable_heights();
    let (mut bytes, image) = pack_variable(Compression::Raw, &heights);
    // Corrupt the payload of the middle band (ordinal 2, three rows).
    let damaged_start = band_start(&bytes, 2);
    bytes[damaged_start + 64] ^= 0x55;

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let recovered = opened.extract(opened.geometry().full_rect(), 5).unwrap();
    assert_eq!(recovered.audit.verified(), heights.len() as usize - 1);
    let faults: Vec<_> = recovered.audit.faults().collect();
    assert_eq!(faults.len(), 1);
    assert_eq!(faults[0].band, Some(2));

    let damaged_y: u32 = heights[..2].iter().map(|rows| u32::from(*rows)).sum();
    let damaged_end = damaged_y + u32::from(heights[2]);
    for y in 0..image.height() {
        let row = recovered.image.row(y).unwrap();
        if (damaged_y..damaged_end).contains(&y) {
            assert_eq!(recovered.image.coverage_at(y), Some(RowCoverage::Rejected(2)));
            assert!(row.iter().all(|&sample| sample == 5), "damaged rows use the fill value");
        } else {
            assert!(recovered.image.coverage_at(y).unwrap().is_verified());
            assert_eq!(row, image.row(y).unwrap(), "healthy row {y} survives");
        }
    }

    // A window confined to healthy bands never touches the damaged one.
    let healthy_window = Rect::new(0, damaged_end, 8, 10).unwrap();
    let clean = opened.extract(healthy_window, 0).unwrap();
    assert!(clean.audit.is_clean());
}

#[test]
fn corrupt_directory_slot_still_identifies_its_rows() {
    let heights = vec![4u16, 2, 6, 3];
    let (mut bytes, _) = pack_variable(Compression::ZeroRuns, &heights);
    // Flip a byte inside the third directory slot (its checksum then fails).
    let slot = 48 + 2 * 40;
    bytes[slot + 12] ^= 1;

    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let recovered = opened.extract(opened.geometry().full_rect(), 0).unwrap();
    assert_eq!(recovered.audit.rejected(), 1);
    let fault = recovered.audit.faults().next().unwrap();
    assert_eq!(fault.band, Some(2));
    assert_eq!(fault.kind, ErrorKind::Checksum);
    assert_eq!(fault.stage, Stage::Directory);
    let damaged_y: u32 = heights[..2].iter().map(|rows| u32::from(*rows)).sum();
    for row in 0..heights[2] {
        assert_eq!(recovered.image.coverage_at(damaged_y + u32::from(row)), Some(RowCoverage::Rejected(2)));
    }
    // Bands before and after the broken slot remain fully readable.
    assert_eq!(recovered.audit.verified(), 3);
    assert!(recovered.image.coverage_at(0).unwrap().is_verified());
    let last_y: u32 = heights[..3].iter().map(|rows| u32::from(*rows)).sum();
    assert!(recovered.image.coverage_at(last_y).unwrap().is_verified());
}

#[test]
fn malformed_variable_layouts_are_refused_at_open() {
    let heights = vec![3u16, 4];
    let (mut bytes, _) = pack_variable(Compression::Raw, &heights);

    // Lie about the raster height so the directory extents no longer tile it.
    bytes[16..20].copy_from_slice(&8u32.to_le_bytes());
    let checksum = bitcanopy::format::checksum(&bytes[..44]);
    bytes[44..48].copy_from_slice(&checksum.to_le_bytes());
    let error = match Archive::open(Cursor::new(bytes), DecodeOptions::default()) {
        Err(fault) => fault,
        Ok(_) => panic!("corrupt variable layout must fail to open"),
    };
    assert_eq!(error.kind, ErrorKind::Dimensions);
}

#[test]
fn sequential_variable_encoder_matches_the_seekable_writer() {
    let heights = vec![2u16, 5, 1, 4];
    let total: u32 = heights.iter().map(|rows| u32::from(*rows)).sum();
    let image = reference(7, total, 2);
    let options = EncodeOptions::default();

    let mut seekable = Cursor::new(Vec::new());
    encode_variable(&image, &mut seekable, options, &heights).unwrap();

    let mut streamed = Cursor::new(Vec::new());
    let mut rows = RowEncoder::new_variable(
        &mut streamed,
        image.width(),
        image.height(),
        image.depth(),
        &heights,
        options,
        0,
    )
    .unwrap();
    for y in 0..image.height() {
        rows.push(image.row(y).unwrap()).unwrap();
    }
    rows.finish().unwrap();
    assert_eq!(streamed.get_ref(), seekable.get_ref());
}

#[test]
fn variable_repack_preserves_samples_and_reports_holes() {
    let heights = vec![3u16, 4, 2, 5];
    let (mut bytes, image) = pack_variable(Compression::ZeroRuns, &heights);
    let damaged = band_start(&bytes, 1);
    bytes[damaged + 20] ^= 1;

    let mut source = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let repacked = PreparedRepack::read(
        &mut source,
        RepackOptions {
            fill: 7,
            policy: bitcanopy::raster::RecoveryPolicy::FillHoles,
            band_heights: Some(vec![6u16, 1, 7]),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(repacked.can_publish());
    let mut output = Cursor::new(Vec::new());
    repacked.encode_into(&mut output).unwrap();

    let mut reopened = Archive::open(output, DecodeOptions::default()).unwrap();
    assert!(reopened.geometry().variable());
    assert_eq!(reopened.geometry().band_count(), 3);
    let recovered = reopened.extract(reopened.geometry().full_rect(), 0).unwrap();
    assert!(recovered.audit.is_clean());
    // Filled holes become ordinary values; healthy samples remain byte-identical.
    let audit = repacked.audit();
    for y in 0..image.height() {
        for x in 0..image.width() {
            let expected = match repacked.canvas().coverage_at(y) {
                Some(RowCoverage::Verified(_)) => image.pixel(x, y).unwrap(),
                _ => 7,
            };
            assert_eq!(recovered.image.sample(x, y), Some(expected));
        }
    }
    assert!(audit.rejected() == 1);
}

#[test]
fn window_inside_a_tall_band_selects_only_that_band() {
    let heights = variable_heights();
    let (bytes, image) = pack_variable(Compression::ZeroRuns, &heights);
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    // Band 1 spans rows 1..1025; a window well inside it must not touch its neighbours.
    let window = Rect::new(2, 500, 6, 12).unwrap();
    let plan = opened.catalog().plan(window).unwrap();
    assert_eq!(plan.range().start, 1);
    assert_eq!(plan.range().end, 2);
    let recovered = opened.extract(window, 0).unwrap();
    assert_eq!(recovered.audit.verified(), 1);
    let expected = image.view(window).unwrap();
    for y in 0..window.height() {
        assert_eq!(recovered.image.row(y).unwrap(), expected.row(y).unwrap());
    }

    // Direct geometry ownership checks across every boundary.
    let geometry = opened.geometry();
    let range = geometry.bands_for(Rect::new(0, 0, 1, geometry.height()).unwrap()).unwrap();
    assert_eq!((range.start, range.end), (0, heights.len() as u32));
}

#[test]
fn resource_limits_apply_to_variable_bands_and_buffers_are_released() {
    let heights = vec![2u16, 4, 3];
    let (bytes, _) = pack_variable(Compression::XorRuns, &heights);
    let total_rows: u64 = heights.iter().map(|rows| u64::from(*rows)).sum();
    let options = DecodeOptions {
        limits: Limits { max_plane_rows: 5, ..Limits::default() },
    };
    let mut opened = Archive::open(Cursor::new(bytes.clone()), options).unwrap();
    let fault = opened.extract(opened.geometry().full_rect(), 0).unwrap_err();
    assert_eq!(fault.kind, ErrorKind::Limit);
    let metrics = opened.metrics();
    assert!(metrics.plane_rows_started <= 5);
    assert_eq!(metrics.row_cache_live, 0);
    assert_eq!(metrics.staging_live, 0);

    // A healthy re-open still completes every row across all band heights.
    let mut healthy = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    let recovered = healthy.extract(healthy.geometry().full_rect(), 0).unwrap();
    assert!(recovered.audit.is_clean());
    let rows = u64::try_from(
        recovered.image.coverage().iter().filter(|row| row.is_verified()).count()
    ).unwrap();
    assert_eq!(rows, total_rows);
    assert_eq!(healthy.metrics().staging_live, 0);
}

#[test]
fn fixed_height_archives_still_open_as_version_one() {
    let image = reference(9, 10, 1);
    let options = EncodeOptions { band_rows: 4, ..EncodeOptions::default() };
    let mut file = Cursor::new(Vec::new());
    bitcanopy::encode(&image, &mut file, options).unwrap();
    let bytes = file.into_inner();
    assert_eq!(u16::from_le_bytes(bytes[8..10].try_into().unwrap()), 1);
    assert_eq!(u16::from_le_bytes(bytes[20..22].try_into().unwrap()), 4);
    let mut opened = Archive::open(Cursor::new(bytes), DecodeOptions::default()).unwrap();
    assert!(!opened.geometry().variable());
    let recovered = opened.extract(opened.geometry().full_rect(), 0).unwrap();
    assert!(recovered.audit.is_clean());
    assert_eq!(recovered.image.pixels(), image.pixels());
}

fn band_start(bytes: &[u8], index: usize) -> usize {
    let start = 48 + index * 40;
    u64::from_le_bytes(bytes[start + 8..start + 16].try_into().unwrap()) as usize
}
