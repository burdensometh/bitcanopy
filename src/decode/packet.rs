use std::io::{Read, Seek};

use crate::directory::Source;
use crate::format::{BandGeometry, Checksum, Codec, Entry, ErrorKind, Fault, PlaneDescriptor, Stage};
use crate::meter::{InputKind, Meter};

pub(super) struct PlaneReader<'a, R> {
    source: &'a mut Source<R>,
    meter: &'a Meter,
    band: BandGeometry,
    plane: PlaneDescriptor,
    position: u64,
    end: u64,
    digest: Checksum,
    packets: u32,
    row: u32,
}

impl<'a, R: Read + Seek> PlaneReader<'a, R> {
    pub(super) fn new(source: &'a mut Source<R>, meter: &'a Meter, entry: Entry, plane: PlaneDescriptor) -> Self {
        Self {
            source,
            meter,
            band: entry.band,
            plane,
            position: entry.offset + u64::from(plane.offset),
            end: entry.offset + plane.end(),
            digest: Checksum::new(),
            packets: 0,
            row: entry.band.y,
        }
    }

    pub(super) fn rows(&self) -> u32 {
        self.row - self.band.y
    }

    pub(super) fn packets(&self) -> u32 {
        self.packets
    }

    pub(super) fn read_row(
        &mut self,
        target: &mut [u8],
        previous: Option<&mut [u8]>,
        padding_mask: u8,
    ) -> Result<(), Fault> {
        self.meter.start_row().map_err(|fault| self.context(fault))?;
        let row_position = self.position;
        match self.plane.codec {
            Codec::Raw => self.read(target, self.end)?,
            Codec::ZeroRuns | Codec::XorRuns => self.read_packets(target)?,
            Codec::XorAnchor => {
                return Err(self.fault(
                    ErrorKind::UnsupportedCodec,
                    row_position,
                    "windowed anchor plane requires the windowed decoder",
                ));
            }
        }
        if let Some(history) = previous {
            for (byte, prior) in target.iter_mut().zip(history.iter_mut()) {
                *byte ^= *prior;
                *prior = *byte;
            }
        }
        if target.last().is_some_and(|byte| byte & padding_mask != 0) {
            return Err(self.fault(
                ErrorKind::RowPadding,
                row_position,
                "nonzero padding in reconstructed row",
            ));
        }
        self.meter.complete_row(target.len());
        self.row += 1;
        Ok(())
    }

    pub(super) fn finish(&self) -> Result<(), Fault> {
        if self.position != self.end {
            return Err(self.fault(ErrorKind::TrailingData, self.position, "extra bytes after declared plane rows"));
        }
        if self.digest.finish() != self.plane.digest {
            return Err(Fault::new(ErrorKind::Checksum, Stage::PlaneRows, "plane payload checksum differs")
                .at(self.position - u64::from(self.plane.length))
                .in_band(self.band.ordinal)
                .in_plane(self.plane.bit));
        }
        Ok(())
    }

    fn read_packets(&mut self, row: &mut [u8]) -> Result<(), Fault> {
        let start = self.position;
        let mut size = [0; 2];
        self.read(&mut size, self.end)?;
        let length = u64::from(u16::from_le_bytes(size));
        if length == 0 || length > row.len() as u64 * 2 {
            return Err(self.fault(ErrorKind::RowPacket, start, "row body has an impossible byte length"));
        }
        let row_end = self.position.checked_add(length).ok_or_else(|| {
            self.fault(ErrorKind::Overflow, start, "row body offset exceeds the archive address space")
        })?;
        if row_end > self.end {
            return Err(self.fault(ErrorKind::UnexpectedEnd, start, "declared row ends outside plane payload"));
        }
        let mut cursor = 0usize;
        while self.position < row_end {
            let packet = self.position;
            let mut control = [0; 1];
            self.meter.packet().map_err(|fault| self.context(fault))?;
            self.read(&mut control, row_end)?;
            self.packets += 1;
            let count = usize::from(control[0] & 0x7f) + 1;
            let output_end = cursor + count;
            if output_end > row.len() {
                return Err(self.fault(ErrorKind::RowPacket, packet, "packet crosses the packed row boundary"));
            }
            let group = &mut row[cursor..output_end];
            if control[0] & 0x80 != 0 {
                self.read(group, row_end)?;
            } else {
                group.fill(0);
            }
            cursor = output_end;
        }
        if cursor != row.len() {
            return Err(self.fault(ErrorKind::RowPacket, start, "row packets do not cover the declared stride"));
        }
        Ok(())
    }

    fn read(&mut self, bytes: &mut [u8], right: u64) -> Result<(), Fault> {
        if bytes.len() as u64 > right - self.position {
            return Err(self.fault(ErrorKind::UnexpectedEnd, self.position, "packet exceeds its enclosing byte range"));
        }
        self.source.read_at(self.position, bytes, self.meter, InputKind::PlanePayload, Stage::PlaneRows)
            .map_err(|fault| self.context(fault))?;
        self.position += bytes.len() as u64;
        self.digest.update(bytes);
        Ok(())
    }

    fn context(&self, fault: Fault) -> Fault {
        fault.in_band(self.band.ordinal).in_plane(self.plane.bit).in_row(self.row)
    }

    fn fault(&self, kind: ErrorKind, position: u64, detail: &'static str) -> Fault {
        self.context(Fault::new(kind, Stage::PlaneRows, detail).at(position))
    }
}
