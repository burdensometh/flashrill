mod admission;
mod audit;
mod io;
mod recovery;
mod session;

pub use admission::{AdmissionStatus, WritePlan};
pub use audit::{AuditProblem, AuditReport, Issue};
pub use io::{ReadReceipt, ReadView, TrimReceipt, VerifyReport, WriteReceipt};
pub use recovery::{PendingRecovery, RecoveryAction};
pub(crate) use session::Session;

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::allocator::{MediaDirectory, Placement};
use crate::fsutil;
use crate::journal::{self, Journal, JournalInfo, State, TraceEntry};
use crate::media::{Image, IoActivity};
use crate::telemetry::DeviceReport;
use crate::{Boundary, Checkpoint, Error, FormatOptions, Geometry, NoFaults, Result};

pub(crate) const IMAGE: &str = "image.bin";
const LOG: &str = "journal.v1";
const CHECKPOINT: &str = "checkpoint.v1";
const FREE_INDEX: &str = "free-index.v1";
const LOCK: &str = "device.lock";

#[derive(Clone)]
pub struct Controller {
    root: PathBuf,
    identity: Option<[u8; 16]>,
    fault: Arc<dyn Checkpoint>,
}

impl Controller {
    pub fn format(root: impl AsRef<Path>, options: FormatOptions) -> Result<Self> {
        options.validate()?;
        let root = root.as_ref();
        if root
            .try_exists()
            .map_err(|e| Error::io("find device", root, e))?
        {
            return Err(Error::Invalid(format!(
                "device path {} already exists",
                root.display()
            )));
        }
        let parent = fsutil::parent(root);
        let identity = fsutil::disk_id()?;
        let staging = parent.join(format!(".flashrill-format-{}", fsutil::hex(&identity)));
        fs::create_dir(&staging).map_err(|e| Error::io("create format workspace", &staging, e))?;
        let result = format_device(&staging, options, identity).and_then(|()| {
            fs::rename(&staging, root)
                .map_err(|e| Error::io("install formatted device", root, e))?;
            fsutil::sync_dir(parent)
        });
        if result.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        result?;
        Ok(Self {
            root: root.into(),
            identity: Some(identity),
            fault: Arc::new(NoFaults),
        })
    }

    /// Checks the immutable image and matching durable state without replaying side effects.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let mut controller = Self {
            root: root.as_ref().to_owned(),
            identity: None,
            fault: Arc::new(NoFaults),
        };
        // Check media and the stable lock eagerly. Each operation reopens the state
        // under the appropriate lock so independent handles never use stale mappings.
        let identity = controller.load(false, 0)?.image.identity;
        controller.identity = Some(identity);
        Ok(controller)
    }

    pub fn with_checkpoints(mut self, checkpoints: impl Checkpoint + 'static) -> Self {
        self.fault = Arc::new(checkpoints);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn geometry(&self) -> Result<Geometry> {
        Ok(self.load(false, 0)?.image.geometry)
    }

    pub fn recover(&self) -> Result<JournalInfo> {
        let session = self.writable()?;
        Ok(session.journal.info)
    }

    pub fn checkpoint(&self) -> Result<u64> {
        let mut session = self.writable()?;
        let target = self.root.join(CHECKPOINT);
        let index_target = self.root.join(FREE_INDEX);
        let identity = session.image.identity;
        // The index must describe the verified media, so read every block even
        // when the session had been serving allocations from an older index.
        let (placement, media) = Placement::scan_all(&session.image, &session.state)?;
        let index_draft = journal::save_free_index(
            &index_target,
            identity,
            session.state.geometry,
            &session.state,
            &media,
        )?;
        let checkpoint_draft =
            journal::save_checkpoint(&target, identity, &session.state, &placement.inventory)?;
        let lsn = session.state.last_lsn;
        let detail = format!("checkpoint_lsn={lsn}");
        self.fault.hit(Boundary::BeforeCheckpointInstall, &detail)?;
        checkpoint_draft.publish(&target)?;
        // The index is installed next to the checkpoint it describes. A crash
        // before this point leaves the previous index (or none), which fails
        // the LSN match against the new checkpoint and forces a media scan.
        index_draft.publish(&index_target)?;
        self.fault.hit(Boundary::AfterCheckpointInstall, &detail)?;
        session.journal.compact(&session.state, identity)?;
        // The published index now describes the current media. Refresh this
        // session's view so later allocations serve from it rather than from
        // classifications cached before the checkpoint.
        session.free_index = journal::load_free_index(
            &index_target,
            identity,
            session.state.geometry,
            session.state.last_lsn,
        )?;
        session.media.reset_for_checkpoint();
        Ok(lsn)
    }

    pub fn statistics(&self) -> Result<DeviceReport> {
        let mut session = self.load(false, 0)?;
        let inventory = session.placement()?.inventory;
        DeviceReport::from_state(
            session.image.identity,
            session.journal.info,
            inventory,
            &session.state,
        )
    }

    pub fn inspect_prefix(&self) -> Result<JournalInfo> {
        Ok(self.load(false, 0)?.journal.info)
    }

    pub fn trace_receipts(&self, limit: usize) -> Result<Vec<TraceEntry>> {
        Ok(self.load(false, limit)?.journal.trace.into_iter().collect())
    }

    pub(crate) fn load(&self, writable: bool, trace_limit: usize) -> Result<Session<'_>> {
        let lock_path = self.root.join(LOCK);
        let lock = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(&lock_path)
            .map_err(|e| Error::io("open device lock", &lock_path, e))?;
        let outcome = if writable {
            lock.lock()
        } else {
            lock.lock_shared()
        };
        outcome.map_err(|e| Error::io("lock device", &lock_path, e))?;

        let image = Image::open(self.root.join(IMAGE), writable)?;
        if self
            .identity
            .is_some_and(|identity| image.identity != identity)
        {
            return Err(Error::Invalid(
                "device path now identifies different media; open a new handle".into(),
            ));
        }
        let media_before = image.activity();
        let mut state =
            journal::load_checkpoint(&self.root.join(CHECKPOINT), image.identity, image.geometry)?;
        let journal = Journal::recover(
            &self.root.join(LOG),
            image.identity,
            &mut state,
            writable,
            trace_limit,
        )?;
        // A missing, stale or unreadable index is simply absent: the
        // allocator then verifies every block against the media.
        let free_index = journal::load_free_index(
            &self.root.join(FREE_INDEX),
            image.identity,
            image.geometry,
            state.last_lsn,
        )?;
        let mut media = MediaDirectory::default();
        if let Some(index) = &free_index {
            // Blocks changed by journal events after the index checkpoint are
            // verified from the media, even when their erase epoch is unchanged.
            for block in state.blocks_diverged_from_index(index) {
                media.note_block(block);
            }
        }
        Ok(Session {
            image,
            state,
            journal,
            fault: self.fault.as_ref(),
            _lock: lock,
            free_index,
            media,
            open_activity: media_before,
        })
    }

    /// Physical media reads spent opening the durable state, before any
    /// allocation scan. Reports reopen cost separately from write cost.
    pub fn reopen_activity(&self) -> Result<IoActivity> {
        let session = self.load(false, 0)?;
        Ok(session.image.activity().since(session.open_activity))
    }

    pub(crate) fn writable(&self) -> Result<Session<'_>> {
        let mut session = self.load(true, 0)?;
        session.reconcile()?;
        Ok(session)
    }
}

fn format_device(dir: &Path, options: FormatOptions, identity: [u8; 16]) -> Result<()> {
    let lock_path = dir.join(LOCK);
    fsutil::write_new(&lock_path)?
        .sync_all()
        .map_err(|e| Error::io("sync device lock", &lock_path, e))?;
    Image::create(&dir.join(IMAGE), options.geometry, identity)?;
    let state = State::blank(options.geometry, &options.factory_bad);
    let image = Image::open(dir.join(IMAGE), false)?;
    let (placement, media) = Placement::scan_all(&image, &state)?;
    let checkpoint = dir.join(CHECKPOINT);
    journal::save_checkpoint(&checkpoint, identity, &state, &placement.inventory)?
        .publish(&checkpoint)?;
    journal::save_free_index(
        &dir.join(FREE_INDEX),
        identity,
        options.geometry,
        &state,
        &media,
    )?
    .publish(&dir.join(FREE_INDEX))?;
    Journal::create(&dir.join(LOG), identity)?;
    fsutil::sync_dir(dir)
}
