use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::{Error, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Boundary {
    ProgramHeader,
    BeforePageSync,
    AfterPageSync,
    BeforeLogicalCommit,
    AfterLogicalCommit,
    BeforeJournalSync,
    BeforeSourceErase,
    DuringErase,
    AfterEraseSync,
    BeforeCheckpointInstall,
    AfterCheckpointInstall,
    BeforeLayoutInstall,
    AfterLayoutInstall,
    BeforeImageExtend,
    AfterImageExtend,
}

impl Boundary {
    pub fn name(self) -> &'static str {
        match self {
            Self::ProgramHeader => "program-header",
            Self::BeforePageSync => "before-page-sync",
            Self::AfterPageSync => "after-page-sync",
            Self::BeforeLogicalCommit => "before-logical-commit",
            Self::AfterLogicalCommit => "after-logical-commit",
            Self::BeforeJournalSync => "before-journal-sync",
            Self::BeforeSourceErase => "before-source-erase",
            Self::DuringErase => "during-erase",
            Self::AfterEraseSync => "after-erase-sync",
            Self::BeforeCheckpointInstall => "before-checkpoint-install",
            Self::AfterCheckpointInstall => "after-checkpoint-install",
            Self::BeforeLayoutInstall => "before-layout-install",
            Self::AfterLayoutInstall => "after-layout-install",
            Self::BeforeImageExtend => "before-image-extend",
            Self::AfterImageExtend => "after-image-extend",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferKind {
    PageHeader,
    PagePayload,
    PageFooter,
    EraseChunk,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MediaTransfer {
    pub kind: TransferKind,
    pub operation_id: u64,
    pub offset: u64,
    pub bytes: usize,
}

pub trait Checkpoint: Send + Sync {
    fn hit(&self, boundary: Boundary, detail: &str) -> Result<()>;

    /// Returning a shorter length writes exactly that physical prefix and
    /// reports an interrupted transfer. The remainder is never retried here.
    fn physical_write_limit(&self, transfer: MediaTransfer) -> Result<usize> {
        Ok(transfer.bytes)
    }
}

pub struct NoFaults;

impl Checkpoint for NoFaults {
    fn hit(&self, _: Boundary, _: &str) -> Result<()> {
        Ok(())
    }
}

static EVENTS: AtomicU64 = AtomicU64::new(0);

pub struct FileGates {
    dir: PathBuf,
    timeout: Duration,
}

impl FileGates {
    pub fn new(dir: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            dir: dir.into(),
            timeout,
        }
    }

    fn exists(path: &Path) -> Result<bool> {
        path.try_exists()
            .map_err(|e| Error::io("inspect gate", path, e))
    }
}

impl Checkpoint for FileGates {
    fn hit(&self, boundary: Boundary, detail: &str) -> Result<()> {
        let arm = self.dir.join(format!("{}.arm", boundary.name()));
        let sequence = EVENTS.fetch_add(1, Ordering::Relaxed);
        let prefix = format!("{}.{}.{sequence}", boundary.name(), std::process::id());
        let claim = self.dir.join(format!("{prefix}.claim"));
        match fs::rename(&arm, &claim) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && self.dir.is_dir() => {
                return Ok(())
            }
            Err(error) => return Err(Error::io("claim gate", &arm, error)),
        }
        let ready = self.dir.join(format!("{prefix}.ready"));
        fs::write(&claim, detail).map_err(|error| Error::io("write gate event", &claim, error))?;
        fs::rename(&claim, &ready)
            .map_err(|error| Error::io("publish gate event", &ready, error))?;
        let fail = self.dir.join(format!("{prefix}.fail"));
        let resume = self.dir.join(format!("{prefix}.resume"));
        let start = Instant::now();
        while start.elapsed() < self.timeout {
            if Self::exists(&fail)? {
                return Err(Error::Fault(format!(
                    "fault at {} ({detail})",
                    boundary.name()
                )));
            }
            if Self::exists(&resume)? {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Err(Error::Fault(format!("gate {} timed out", boundary.name())))
    }
}
