use crate::format::Fault;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_archive_bytes: u64,
    pub max_directory_entries: u64,
    pub max_band_bytes: u64,
    pub max_input_bytes: u64,
    pub max_plane_rows: u64,
    pub max_row_packets: u64,
    pub max_row_cache_bytes: u64,
    pub max_stage_bytes: u64,
    pub max_output_pixels: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_archive_bytes: 2 * 1024 * 1024 * 1024,
            max_directory_entries: 65_535,
            max_band_bytes: 128 * 1024 * 1024,
            max_input_bytes: 4 * 1024 * 1024 * 1024,
            max_plane_rows: 16 * 1024 * 1024,
            max_row_packets: 512 * 1024 * 1024,
            max_row_cache_bytes: 1024 * 1024,
            max_stage_bytes: 64 * 1024 * 1024,
            max_output_pixels: 64 * 1024 * 1024,
        }
    }
}

impl Limits {
    pub fn check_archive(self, size: u64) -> Result<(), Fault> {
        within("archive-bytes", size, self.max_archive_bytes)
    }

    pub fn check_directory(self, entries: u32) -> Result<(), Fault> {
        within("directory-entries", u64::from(entries), self.max_directory_entries)
    }

    pub fn check_band(self, bytes: u64) -> Result<(), Fault> {
        within("band-bytes", bytes, self.max_band_bytes)
    }

    pub fn check_output(self, pixels: u64) -> Result<(), Fault> {
        within("output-pixels", pixels, self.max_output_pixels)
    }
}

pub(super) fn within(name: &str, requested: u64, limit: u64) -> Result<(), Fault> {
    if requested > limit {
        return Err(Fault::limit(name, requested, limit));
    }
    Ok(())
}
