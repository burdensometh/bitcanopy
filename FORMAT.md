# Version 1

Integers are unsigned little endian. Checksums are CRC-32/ISO-HDLC over the indicated byte range, excluding the checksum field unless stated otherwise. Pixel coordinates are zero-based, with x increasing across a row and y increasing through the file's logical bands.

## Archive header (48 bytes)

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 8 | ASCII BITCNPY followed by LF |
| 8 | 2 | Version, 1 |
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

## Partial recovery and known bits

Verification is isolated at the plane boundary. A band whose outer checksum differs is not discarded wholesale: the outer checksum failure is reported, and each plane is still accepted only when its table identity, descriptor bit weight and layout, row syntax, reconstructed padding, end position and payload checksum all pass. A plane that fails any of these is withheld together with its bit; every plane that passes still contributes its samples at the original coordinates.

The decoder reports a per-pixel known-bit mask: bit `b` is set exactly when plane `b` was independently verified for that pixel. A clear bit means the sample bit is unknown and must not be treated as a verified zero. The mask is uniform over a band intersection because every plane is rebuilt and checked over all of its band rows before it contributes. Content whose spatial ownership cannot be confirmed (band signature, ordinal/first-y/row-count identity against the directory, or an unreadable/invalid band prefix) or whose bit weight cannot be confirmed (plane-table checksum failure, invalid or duplicate sample bit, or ambiguous overlapping ranges) stays entirely unknown; the band is rejected under its original ordinal and later bands are decoded and delivered at their original positions. Transport and resource-limit failures terminate the call rather than being silently salvaged.
