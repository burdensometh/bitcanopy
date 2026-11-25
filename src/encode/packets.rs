use crate::format::{ErrorKind, Fault, Stage};

const MAX_PACKET: usize = 128;
const LITERAL_MASK: u8 = 0x80;

struct Packets<'a> {
    remaining: &'a [u8],
}

struct Packet<'a> {
    literal: bool,
    samples: &'a [u8],
}

impl<'a> Iterator for Packets<'a> {
    type Item = Packet<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let literal = *self.remaining.first()? != 0;
        let length = self.remaining.iter().take(MAX_PACKET).take_while(|&&byte| (byte != 0) == literal).count();
        let (samples, remaining) = self.remaining.split_at(length);
        self.remaining = remaining;
        Some(Packet { literal, samples })
    }
}

impl Packet<'_> {
    fn len(&self) -> usize {
        if self.literal { 1 + self.samples.len() } else { 1 }
    }

    fn append(&self, target: &mut Vec<u8>) {
        let length_field = (self.samples.len() - 1) as u8;
        let code = if self.literal { length_field | LITERAL_MASK } else { length_field };
        target.push(code);
        if self.literal {
            target.extend_from_slice(self.samples);
        }
    }
}

fn packets(row: &[u8]) -> Packets<'_> {
    Packets { remaining: row }
}

pub(super) fn packed_body_size(row: &[u8]) -> usize {
    packets(row).map(|packet| packet.len()).sum()
}

pub(super) fn packed_size(row: &[u8]) -> usize {
    2 + packed_body_size(row)
}

pub(super) fn write_packed(
    row: &[u8],
    target: &mut Vec<u8>,
    available: usize,
) -> Result<(), Fault> {
    let body = packed_body_size(row);
    let width = u16::try_from(body).map_err(|_| {
        Fault::new(ErrorKind::Overflow, Stage::Encode, "packet row length exceeds wire limit")
    })?;
    if body + 2 > available {
        return Err(Fault::new(ErrorKind::InvalidRaster, Stage::SourceRaster, "row source changed during encoding"));
    }
    target.extend_from_slice(&width.to_le_bytes());
    for packet in packets(row) {
        packet.append(target);
    }
    Ok(())
}
