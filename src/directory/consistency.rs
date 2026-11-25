use crate::format::{BandGeometry, ErrorKind, Fault, Stage};

use super::{Catalog, CoverageSummary, SlotStatus};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectorySummary {
    pub slots: u32,
    pub addressable: u32,
    pub unavailable: u32,
    pub indexed_rows: u32,
    pub missing_rows: u32,
    pub damaged_layout: u32,
    pub damaged_identity: u32,
    pub damaged_checksum: u32,
    pub missing_input: u32,
    pub other_faults: u32,
    pub physical: CoverageSummary,
}

impl DirectorySummary {
    pub(super) fn from_catalog(catalog: &Catalog) -> Self {
        let mut summary = Self {
            slots: 0,
            addressable: 0,
            unavailable: 0,
            indexed_rows: 0,
            missing_rows: 0,
            damaged_layout: 0,
            damaged_identity: 0,
            damaged_checksum: 0,
            missing_input: 0,
            other_faults: 0,
            physical: catalog.coverage(),
        };
        for slot in catalog.slots() {
            summary.record(slot.band, &slot.status);
        }
        summary
    }

    fn record(&mut self, band: BandGeometry, state: &SlotStatus) {
        self.slots += 1;
        let rows = u32::from(band.rows);
        match state {
            SlotStatus::Addressable(_) => {
                self.addressable += 1;
                self.indexed_rows += rows;
            }
            SlotStatus::Unavailable(issue) => {
                self.unavailable += 1;
                self.missing_rows += rows;
                let counter = match issue.kind {
                    ErrorKind::Bounds | ErrorKind::DirectoryConflict | ErrorKind::Overflow | ErrorKind::PlaneLayout =>
                        &mut self.damaged_layout,
                    ErrorKind::DirectoryIdentity => &mut self.damaged_identity,
                    ErrorKind::Checksum => &mut self.damaged_checksum,
                    ErrorKind::UnexpectedEnd | ErrorKind::InputIo => &mut self.missing_input,
                    _ => &mut self.other_faults,
                };
                *counter += 1;
            }
        }
    }

    pub fn indexed_complete(&self) -> bool {
        self.addressable == self.slots
    }

    pub fn require_complete(&self) -> Result<(), Fault> {
        if self.indexed_complete() {
            return Ok(());
        }
        Err(Fault::new(
            ErrorKind::IncompleteRaster,
            Stage::Directory,
            format!("{} slots covering {} raster rows are unavailable", self.unavailable, self.missing_rows),
        ))
    }
}
