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

The 20-byte prefix contains the ASCII marker BNDC, a four-byte ordinal, four-byte first y, two-byte row count, one-byte stored plane count, one reserved zero byte and a four-byte checksum over the plane table. The spatial identity must agree with the directory. The stored plane count is between one and the raster depth inclusive; it counts the descriptors that follow, which may be fewer than the depth.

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

There is at most one descriptor for each bit below depth; descriptor bits must be unique. A bit with no descriptor is an implicit zero plane: every sample of that bit in the band is reconstructed as zero, including the unused low bits of each row's last byte. Writers may omit only planes whose packed rows are all zero, and must keep at least one descriptor per band. Plane payloads must follow the descriptor table, remain within the band, and occupy disjoint byte ranges. Payloads are issued in logical row order. Within each row, the leftmost pixel occupies the most significant bit of the first byte. The last byte's unused low bits are zero.

## Codecs

- Codec 0 stores precisely stride × rows bytes.
- Codec 1 has one packet stream per row. A 16-bit length gives the byte count of that row's packet stream. A control byte with high bit clear yields a zero run. A control byte with high bit set is followed by its literal run bytes. Both counts are one plus the low seven bits. Each stream must consume the declared length and rebuild exactly one stride.
- Codec 2 uses the same packet stream, applied to the XOR difference from the previous reconstructed row of the same plane. The initial previous row is all zero, independently for each plane and band.

The complete band's checksum is verified first. Plane-table identity, plane ranges, row syntax, reconstructed padding and plane checksums must also pass before a band contributes its samples. A valid checksum does not grant semantic validity. Implicit zero planes are inferred only after the whole band passes these checks; any failure reports the band by its original coordinates as unavailable, and later bands remain readable. Archives whose table stores one descriptor per bit continue to decode unchanged.
