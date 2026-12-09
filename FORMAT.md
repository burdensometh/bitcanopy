# Version 1

Integers are unsigned little endian. Checksums are CRC-32/ISO-HDLC over the indicated byte range, excluding the checksum field unless stated otherwise. Pixel coordinates are zero-based, with x increasing across a row and y increasing through the file's logical bands.

## Archive header (48 bytes)

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 8 | ASCII BITCNPY followed by LF |
| 8 | 2 | Version, 1 or 2 |
| 10 | 2 | Header length, 48 |
| 12 | 4 | Width |
| 16 | 4 | Height |
| 20 | 2 | Nominal rows per band |
| 22 | 1 | Depth |
| 23 | 1 | Reserved, zero |
| 24 | 4 | Band count, ceiling(height / nominal rows) |
| 28 | 8 | Directory start, 48 |
| 36 | 8 | Directory byte length, band count × 40 |
| 44 | 4 | Checksum over preceding 44 bytes |

Each axis is between 1 and 65,535 inclusive. The nominal band size is between 1 and 1,024 rows. The last band may be smaller.

## Directory slot (40 bytes)

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | Logical first y |
| 4 | 2 | Number of rows |
| 6 | 2 | Reserved, zero |
| 8 | 8 | Absolute band offset |
| 16 | 8 | Band length |
| 24 | 4 | Checksum over full band extent |
| 28 | 4 | Reserved, zero |
| 32 | 4 | Band ordinal |
| 36 | 4 | Checksum over preceding 36 bytes |

Directory entries appear at their ordinal regardless of physical band order. Entries must point into the payload after the fixed directory. Entries in an overlapping group have ambiguous ownership and are unavailable. The reader continues with other entries. Archive and band length are subject to decoder limits.

## Band prefix and plane table

The 20-byte prefix contains the ASCII marker BNDC, a four-byte ordinal, four-byte first y, two-byte row count, one-byte plane count, one reserved zero byte and a four-byte checksum over the plane table. The spatial identity must agree with the directory. The plane count equals the raster depth.

Each 20-byte plane descriptor contains the following fields.

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 1 | Sample bit index |
| 1 | 1 | Codec |
| 2 | 2 | Reserved, zero |
| 4 | 4 | Relative byte start, from the beginning of the band |
| 8 | 4 | Payload length in bytes |
| 12 | 4 | Rebuilt stride, ceiling(width / 8) |
| 16 | 4 | Checksum over this plane payload |

There is one descriptor for each bit below depth. Plane payloads must follow the descriptor table, remain within the band, and occupy disjoint byte ranges. Payloads are issued in logical row order. Within each row, the leftmost pixel occupies the most significant bit of the first byte. The last byte's unused low bits are zero.

## Codecs

- Codec 0 stores precisely stride × rows bytes.
- Codec 1 has one packet stream per row. A 16-bit length gives the byte count of that row's packet stream. A control byte with high bit clear yields a zero run. A control byte with high bit set is followed by its literal run bytes. Both counts are one plus the low seven bits. Each stream must consume the declared length and rebuild exactly one stride.
- Codec 2 uses the same packet stream, applied to the XOR difference from the previous reconstructed row of the same plane. The initial previous row is all zero, independently for each plane and band.

The complete band's checksum is verified first. Plane-table identity, plane ranges, row syntax, reconstructed padding and plane checksums must also pass before a band contributes its samples. A valid checksum does not grant semantic validity.

## Version 2: windowed XOR anchors

Version 2 keeps the 48-byte header, the 40-byte directory slots, the 20-byte band prefix and the 20-byte plane descriptors unchanged. The header version field is `2`; the directory layout remains the fixed front table. Version 1 archives (version field `1`, including codec 2 XOR planes) are decoded with the original validation path described above: the full band checksum is a hard preflight, every plane row of a selected band is rebuilt from the first row, and any fault rejects the whole band.

Version 2 writers use codec `3` (`XorAnchor`, wire byte `3`) for `--codec xor-runs` (and for the XOR candidate chosen by `adaptive`). The plane descriptor's reserved bytes 2–3 carry the unsigned little-endian anchor interval `I` (1..=1024; the default is 96). Codecs 0–2 keep their version 1 payloads and validation inside version 2 bands; a version 2 band without a codec 3 plane follows the version 1 decode and validation sequence.

A codec 3 plane payload is an index table followed by one framed record per band row, in logical row order:

```text
[u32 anchor_count]
[u32 anchor_record_offset] * anchor_count   # offsets relative to the plane payload start
[row_record] * row_count
```

`anchor_count = ceil(row_count / I)`. Anchor grid points are band-relative rows `0, I, 2I, ...`; the offset of anchor `k` points at the record for row `k * I`, and the first anchor offset equals the index table length (`4 + 4 * anchor_count`). Offsets are strictly increasing and stay inside the plane payload.

Each row record is the existing length-prefixed packet stream of that row (`u16` packet-stream byte count followed by the packets described above) followed by a `u32` CRC-32/ISO-HDLC over the length bytes and packet stream:

- At an anchor grid row the packet stream encodes the **absolute** packed plane row; the reconstructed row seeds the XOR chain (the previous row starts as that anchor).
- At every other row the stream encodes the XOR difference from the previous reconstructed row, exactly like codec 2.

The descriptor checksum still covers the whole plane payload and the band checksum still covers the full band extent; full audits (and region-less `audit`/`audit_band` reads) walk every record, check framing and verify both digests. A windowed read (`extract` or `visit_window` with a window) instead locates the latest anchor at or before the window's first row via the index, reads only that anchor and the records through the window's last row, and validates each record's own CRC, packet syntax and padding. The number of plane rows rebuilt is therefore the dependency span `window_bottom - anchor_row` and varies with the window; for a two-row window at the tail of a 1000-row band with `I = 96` the anchor is band-relative row 960 and 40 plane rows are rebuilt per plane (the bounded neighborhood is at most one anchor span plus the window).

Validation is row-local on version 2 anchor planes:

- A record whose CRC, framing, packet syntax or padding fails rejects that row for its plane. Because later XOR rows chain from it, every later row in the same anchor segment that the window requests is also marked unconfirmable until the next valid anchor.
- Records outside the rebuilt span (including damaged rows earlier than the chosen anchor or in other bands) are never read and cannot affect the window.
- A raster row is published only when every plane confirms that row; otherwise its pixels are rejected and the coverage reports the row unavailable while already confirmed rows of the same band are published. Damage to the band prefix, plane table or index still rejects the whole band intersection because plane locations cannot be trusted.
- Resource limits (row, packet, cache and input-byte budgets) remain terminal for the call; localized record damage is reported as row faults and does not abort the rest of the window.
