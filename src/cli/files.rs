use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use bitcanopy::{ErrorKind, Fault, Stage};

static NEXT_ID: AtomicU32 = AtomicU32::new(0);
const MAX_TEMP_ATTEMPTS: usize = 64;

pub(super) fn open(path: &Path, stage: Stage) -> Result<File, Fault> {
    File::open(path).map_err(|error| {
        Fault::io(stage, io::Error::new(error.kind(), format!("{}: {}", path.display(), error)))
    })
}

pub(super) struct PendingOutput {
    destination: PathBuf,
    temporary: PathBuf,
    file: File,
}

impl PendingOutput {
    pub(super) fn new(path: &Path) -> Result<Self, Fault> {
        if path.file_name().is_none() {
            return Err(output_error(path, "output needs a file name"));
        }
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(output_error(path, "output already exists")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(path_error(path, error)),
        }
        let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        for _ in 0..MAX_TEMP_ATTEMPTS {
            let tag = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let temporary = parent.join(format!(".bitcanopy-{}-{tag}.tmp", std::process::id()));
            match OpenOptions::new().write(true).read(true).create_new(true).open(&temporary) {
                Ok(file) => return Ok(Self { destination: path.to_owned(), temporary, file }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(path_error(&temporary, error)),
            }
        }
        Err(output_error(path, "could not reserve a unique staging file"))
    }

    pub(super) fn file(&mut self) -> &mut File {
        &mut self.file
    }

    pub(super) fn destination(&self) -> &Path {
        &self.destination
    }

    fn sync(&self) -> Result<(), Fault> {
        self.file.sync_all().map_err(|error| path_error(self.destination(), error))
    }

    fn publish(&self) -> Result<(), Fault> {
        fs::hard_link(&self.temporary, &self.destination).map_err(|error| path_error(self.destination(), error))
    }
}

impl Drop for PendingOutput {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temporary);
    }
}

pub(super) struct OutputFiles {
    primary: PendingOutput,
    coverage: Option<PendingOutput>,
    bit_coverage: Option<PendingOutput>,
}

impl OutputFiles {
    pub(super) fn new(output: &Path, coverage: Option<&Path>) -> Result<Self, Fault> {
        Self::new_with_bit_coverage(output, coverage, None)
    }

    pub(super) fn new_with_bit_coverage(
        output: &Path,
        coverage: Option<&Path>,
        bit_coverage: Option<&Path>,
    ) -> Result<Self, Fault> {
        for sidecar in coverage.into_iter().chain(bit_coverage) {
            if same_destination(output, sidecar) {
                return Err(output_error(output, "output and coverage must have different file names"));
            }
        }
        if let (Some(row_mask), Some(bit_mask)) = (coverage, bit_coverage) {
            if same_destination(row_mask, bit_mask) {
                return Err(output_error(bit_mask, "coverage sidecars must have different file names"));
            }
        }
        let primary = PendingOutput::new(output)?;
        let coverage = coverage.map(PendingOutput::new).transpose()?;
        let bit_coverage = bit_coverage.map(PendingOutput::new).transpose()?;
        Ok(Self { primary, coverage, bit_coverage })
    }

    pub(super) fn primary(&mut self) -> &mut File {
        self.primary.file()
    }

    pub(super) fn coverage(&mut self) -> Option<&mut File> {
        self.coverage.as_mut().map(PendingOutput::file)
    }

    pub(super) fn bit_coverage(&mut self) -> Option<&mut File> {
        self.bit_coverage.as_mut().map(PendingOutput::file)
    }

    pub(super) fn destinations3(
        &mut self,
    ) -> (&mut File, Option<&mut File>, Option<&mut File>) {
        (
            &mut self.primary.file,
            self.coverage.as_mut().map(PendingOutput::file),
            self.bit_coverage.as_mut().map(PendingOutput::file),
        )
    }

    pub(super) fn publish(self) -> Result<(), Fault> {
        self.primary.sync()?;
        if let Some(mask) = &self.coverage {
            mask.sync()?;
            mask.publish()?;
        }
        if let Some(mask) = &self.bit_coverage {
            mask.sync()?;
            mask.publish()?;
        }
        if let Err(error) = self.primary.publish() {
            if let Some(mask) = &self.coverage {
                return Err(output_error(
                    self.primary.destination(),
                    &format!("could not publish primary after publishing {}: {error}", mask.destination().display()),
                ));
            }
            return Err(error);
        }
        Ok(())
    }
}

fn same_destination(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if a.file_name() != b.file_name() {
        return false;
    }
    match (parent_path(a), parent_path(b)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn parent_path(path: &Path) -> io::Result<PathBuf> {
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    fs::canonicalize(parent)
}

fn output_error(path: &Path, message: &str) -> Fault {
    Fault::new(ErrorKind::OutputIo, Stage::Output, format!("{}: {message}", path.display()))
}

fn path_error(path: &Path, error: io::Error) -> Fault {
    output_error(path, &error.to_string())
}
