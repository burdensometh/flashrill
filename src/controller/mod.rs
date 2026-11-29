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

use crate::allocator::Placement;
use crate::fsutil;
use crate::journal::{self, Journal, JournalInfo, State, TraceEntry};
use crate::media::Image;
use crate::telemetry::{DeviceReport, LogicalRange, RangeLedger, RANGES_FILE};
use crate::{Boundary, Checkpoint, Error, FormatOptions, Geometry, NoFaults, Result};

pub(crate) const IMAGE: &str = "image.bin";
const LOG: &str = "journal.v1";
const CHECKPOINT: &str = "checkpoint.v1";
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
        let identity = session.image.identity;
        let lsn = session.state.last_lsn;
        session.state.ranges.snap_to(lsn);
        let draft = journal::save_checkpoint(&target, identity, &session.state)?;
        let detail = format!("checkpoint_lsn={lsn}");
        self.fault.hit(Boundary::BeforeCheckpointInstall, &detail)?;
        draft.publish(&target)?;
        if session.state.ranges.is_enabled() {
            session
                .state
                .ranges
                .save(&self.root.join(RANGES_FILE), identity)?
                .publish(&self.root.join(RANGES_FILE))?;
        }
        self.fault.hit(Boundary::AfterCheckpointInstall, &detail)?;
        session.journal.compact(&session.state, identity)?;
        Ok(lsn)
    }

    /// Enables per-range write amplification on an existing device.
    ///
    /// A checkpoint is taken first so the new ledger is paired with durable
    /// state at one LSN. Every counter accumulated before that checkpoint is
    /// preserved verbatim in the standalone unknown partition; only later
    /// activity is attributed to a declared range.
    pub fn attach_ranges(&self, ranges: Vec<LogicalRange>) -> Result<()> {
        let session = self.writable()?;
        let path = self.root.join(RANGES_FILE);
        if path
            .try_exists()
            .map_err(|e| Error::io("find range ledger", &path, e))?
        {
            return Err(Error::Invalid(
                "device already has a range ledger attached".into(),
            ));
        }
        let mut state = session.state;
        state.ranges = RangeLedger::enabled(ranges, state.geometry, &state.counters)?;
        state.ranges.snap_to(state.last_lsn);
        let identity = session.image.identity;
        let checkpoint_path = self.root.join(CHECKPOINT);
        let draft = journal::save_checkpoint(&checkpoint_path, identity, &state)?;
        let detail = format!("checkpoint_lsn={}", state.last_lsn);
        self.fault.hit(Boundary::BeforeCheckpointInstall, &detail)?;
        draft.publish(&checkpoint_path)?;
        state.ranges.save(&path, identity)?.publish(&path)?;
        self.fault.hit(Boundary::AfterCheckpointInstall, &detail)?;
        session.journal.compact(&state, identity)?;
        Ok(())
    }

    pub fn statistics(&self) -> Result<DeviceReport> {
        let session = self.load(false, 0)?;
        let inventory = Placement::reconcile(&session.image, &session.state)?.inventory;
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
        let mut state =
            journal::load_checkpoint(&self.root.join(CHECKPOINT), image.identity, image.geometry)?;
        if let Some(mut ledger) =
            RangeLedger::load(&self.root.join(RANGES_FILE), image.identity, image.geometry)?
        {
            // A crash between publishing the checkpoint and the sidecar leaves
            // the ledger at an older LSN; replay the still-on-disk prefix.
            if ledger.lsn() < state.last_lsn {
                let frames = journal::read_frames(&self.root.join(LOG), image.identity)?;
                ledger.catch_up(&frames, state.last_lsn)?;
            }
            state.ranges = ledger;
        }
        let journal = Journal::recover(
            &self.root.join(LOG),
            image.identity,
            &mut state,
            writable,
            trace_limit,
        )?;
        // Read-only opens always start from a reconciled checkpoint; writable
        // sessions verify again after reconcile() resolves crash leftovers.
        if !writable {
            state
                .ranges
                .verify_conservation(image.geometry, &state.counters)?;
        }
        Ok(Session {
            image,
            state,
            journal,
            fault: self.fault.as_ref(),
            _lock: lock,
        })
    }

    pub(crate) fn writable(&self) -> Result<Session<'_>> {
        let mut session = self.load(true, 0)?;
        session.reconcile()?;
        session
            .state
            .ranges
            .verify_conservation(session.state.geometry, &session.state.counters)?;
        Ok(session)
    }
}

fn format_device(dir: &Path, options: FormatOptions, identity: [u8; 16]) -> Result<()> {
    let lock_path = dir.join(LOCK);
    fsutil::write_new(&lock_path)?
        .sync_all()
        .map_err(|e| Error::io("sync device lock", &lock_path, e))?;
    Image::create(&dir.join(IMAGE), options.geometry, identity)?;
    let mut state = State::blank(options.geometry, &options.factory_bad);
    if !options.account_ranges.is_empty() {
        state.ranges =
            RangeLedger::enabled(options.account_ranges, options.geometry, &state.counters)?;
    }
    let checkpoint = dir.join(CHECKPOINT);
    journal::save_checkpoint(&checkpoint, identity, &state)?.publish(&checkpoint)?;
    if state.ranges.is_enabled() {
        state
            .ranges
            .save(&dir.join(RANGES_FILE), identity)?
            .publish(&dir.join(RANGES_FILE))?;
    }
    Journal::create(&dir.join(LOG), identity)?;
    fsutil::sync_dir(dir)
}
