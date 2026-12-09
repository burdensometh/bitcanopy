# BitCanopy

BitCanopy stores 1–8-bit raster samples in a seekable archive. Every band owns a vertical extent of the raster and carries each sample bit in a separately described plane. Logical band order, physical band order, and plane bit weights are independent. Use a window to read part of the raster or audit only its intersecting bands. The decoder reports unavailable bands by their original coordinates and continues at later healthy bands.

## Running

Use Rust and Cargo 1.85 or newer. The crate uses the Rust standard library.

```sh
cargo build --offline --locked --all-targets
cargo test --offline --locked --all-targets
sh scripts/smoke.sh target/debug/bitcanopy
```

The public smoke script uses the three explicit 9×5 sample grids and the crop in [fixtures/wide9](fixtures/wide9). The Rust integration tests vary band and plane order, codec, input fragmentation, budget and corruption location.

```sh
bitcanopy pack-masks masks.btc low.pgm high.pgm --band-rows 4 --plane-order reverse
bitcanopy pack-masks masks.btc low.pgm high.pgm --band-heights 1,8,3,2
bitcanopy catalog masks.btc --layout --metrics
bitcanopy audit masks.btc --band 1 --planes --metrics
bitcanopy extract masks.btc crop.pgm --window 2,3,5,4 --coverage crop-coverage.pgm
bitcanopy compare masks.btc reference.pgm --window 2,3,5,4
bitcanopy repack masks.btc new-bands.btc --band-rows 7
```

`--band-rows` writes a fixed-height layout (version 1). `--band-heights` writes a
version 2 archive whose bands have the listed heights; the values must partition
the raster and each is between 1 and 1,024 rows, the write-time band-height
ceiling. The two options are mutually exclusive. A window may straddle the
boundary between a short and a tall band: every pixel is still placed on its
logical row, and a damaged band only removes its own row interval while healthy
bands outside that interval remain readable. Existing fixed-height version 1
archives open without conversion.

The first mask is the least-significant bit. P5 data contains one byte per sample, with no sample rescaling. A P5 maximum of 1 is required for individual masks. When writing P5, the maximum equals the largest value representable at the image depth. P5 files must contain exactly the declared sample bytes. The reader accepts whitespace and comments before header tokens. The final token ends with one whitespace delimiter, with CRLF treated as one delimiter.

CLI exit 0 means complete, 2 means a partial or differing result, 1 means the operation could not complete, and 64 means incorrect command syntax. `extract` fills unavailable regions with zero or `--fill`. Its optional coverage image contains ones for verified rows and zeros for unavailable rows. With `--strict`, a corrupt extraction does not publish its image. `repack` only writes valid data unless the caller explicitly supplies a fill value. In that case an optional sidecar records the coverage of the source.

`--stream` on `pack` and `pack-masks` reads rows in order and stages one input band. The output archive is still seekable. The stream accepts forward physical bands and either plane order. `--stream` on `extract` writes verified band intersections to a staged image. File commands write each artifact via a unique temporary file in the destination directory and publish it without replacing existing paths. When a coverage file is requested it is published first. If a concurrent writer blocks the primary publication, the command reports the already published coverage path.

## Library contract

- `encode` accepts any `SampleRows` implementation whose rows remain stable between reads. It writes to an empty `Write + Seek` object. `encode_variable` takes explicit per-band heights and writes a version 2 archive. `RowEncoder` accepts rows from a sequential source and publishes the header on successful finalization; `RowEncoder::new_variable` is its variable-height constructor.
- `Archive::open` reads the fixed header and independently reads each directory slot. For version 2 archives it assembles the per-band extents from the slot identities before validating the slots, so a damaged middle entry still names its affected row interval. `Catalog::plan` reports the logical band intersections, physically contiguous spans, and upper bounds on subsequent decode I/O. A plan estimates work, while `Archive::metrics` reports counters from reads that actually occurred.
- `Archive::audit` and `audit_window` check directory eligibility, band integrity, plane placement, packet syntax and padding without an output canvas. `visit_window` hands only verified intersections to a `RasterSink`; rejected bands produce separate events with fault context. Events arrive in ascending logical row order.
- `Archive::extract` accumulates a canvas, tracks each row's coverage, and returns all faults encountered in the selected bands. Resource errors end the call and leave the cumulative counters available on the open archive.
- `CompareSink` consumes a reference P5 with either the full source extent or the selected window extent. It records differing pixels separately from unavailable regions and bounds the number of individual differences retained.
- `PreparedRepack` uses the verified canvas as the sample source for a new band layout. Selecting explicit hole filling turns those samples into ordinary values in the new archive. Supply a coverage sidecar if later consumers need the original availability.

## Limits and instrumentation

The decoder measures bytes returned by its `Read + Seek` input, calls on that input, plane rows attempted and completed, packet attempts, rebuilt packed bytes, and sample bits assembled. These are native codec counts, independent of OS page cache behavior. Addressing reads the directory up front. Preflight checksum validation reads full selected band extents and charges those bytes separately from descriptor and plane payload reads. Every plane row in a selected band is rebuilt and validated, while pixel assembly touches only the intersection. Failed work stays in the counters.

A raw or zero-run plane needs one packed row of cache. An XOR-run plane needs one current row and one prior row. `row_cache_peak` records the simultaneous accounted row buffers. `staging_peak` separately records pixel bytes staged pending band verification. The checksum pass uses a fixed 8 KiB scratch array. Directory tables, reports, output canvases, file buffering outside the decoder, and the checksum array are outside the row cache metric. The limits are cumulative within an open archive for input bytes, rows and packets, with independent bounds for archive length, entries, band length, cache, staging and output.

[Version 1 archive format](FORMAT.md)
