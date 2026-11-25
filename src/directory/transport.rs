use std::io::{self, Read, Seek, SeekFrom};

use crate::format::{ErrorKind, Fault, Stage};
use crate::meter::{InputKind, Meter};

pub(crate) struct Source<R> {
    inner: R,
    position: Option<u64>,
    length: u64,
}

impl<R: Read + Seek> Source<R> {
    pub(crate) fn open(mut inner: R, meter: &Meter) -> Result<Self, Fault> {
        let length = seek(&mut inner, SeekFrom::End(0), meter)
            .map_err(|error| Fault::io(Stage::Header, error))?;
        meter.limits().check_archive(length)?;
        Ok(Self { inner, position: Some(length), length })
    }

    pub(crate) fn len(&self) -> u64 {
        self.length
    }

    pub(crate) fn into_inner(self) -> R {
        self.inner
    }

    pub(crate) fn read_at(
        &mut self,
        start: u64,
        mut target: &mut [u8],
        meter: &Meter,
        category: InputKind,
        stage: Stage,
    ) -> Result<(), Fault> {
        if target.is_empty() {
            return Ok(());
        }
        if start.checked_add(target.len() as u64).filter(|&end| end <= self.length).is_none() {
            return Err(Fault::new(ErrorKind::UnexpectedEnd, stage, "requested bytes extend beyond archive")
                .at(self.length.max(start)));
        }
        self.move_to(start, meter, stage)?;
        let mut cursor = start;
        while !target.is_empty() {
            let allowed = meter.readable(target.len()).map_err(|fault| fault.at(cursor))?;
            meter.read_call();
            match self.inner.read(&mut target[..allowed]) {
                Ok(0) => {
                    return Err(Fault::new(ErrorKind::UnexpectedEnd, stage, "source ended during a declared range").at(cursor));
                }
                Ok(bytes) if bytes <= allowed => {
                    meter.bytes_read(category, bytes);
                    cursor += bytes as u64;
                    self.position = Some(cursor);
                    target = &mut target[bytes..];
                }
                Ok(_) => {
                    self.position = None;
                    return Err(Fault::new(ErrorKind::InputIo, stage, "reader returned an invalid byte count").at(cursor));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    self.position = None;
                    return Err(Fault::io(stage, error).at(cursor));
                }
            }
        }
        Ok(())
    }

    fn move_to(&mut self, start: u64, meter: &Meter, stage: Stage) -> Result<(), Fault> {
        if self.position == Some(start) {
            return Ok(());
        }
        self.position = None;
        let actual = seek(&mut self.inner, SeekFrom::Start(start), meter)
            .map_err(|error| Fault::io(stage, error).at(start))?;
        if actual != start {
            return Err(Fault::new(
                ErrorKind::InputIo,
                stage,
                format!("source sought to {actual}, requested {start}"),
            ).at(start));
        }
        self.position = Some(actual);
        Ok(())
    }
}

fn seek(inner: &mut impl Seek, to: SeekFrom, meter: &Meter) -> io::Result<u64> {
    loop {
        meter.seek_call();
        match inner.seek(to) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}
