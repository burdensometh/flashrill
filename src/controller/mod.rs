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
use crate::journal::checkpoint::{upgrade_to_v2, V1_FILE};
use crate::journal::{self, Journal, JournalInfo, State, TraceEntry};
use crate::media::Image;
use crate::telemetry::DeviceReport;
use crate::{Boundary, Checkpoint, Error, FormatOptions, Geometry, NoFaults, Result};

pub(crate) const IMAGE: &str = "image.bin";
const LOG: &str = "journal.v1";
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
        let session = self.writable()?;
        let identity = session.image.identity;
        let lsn = session.state.last_lsn;
        let detail = format!("checkpoint_lsn={lsn}");

        // Devices created by the v1 writer keep the v1 checkpoint until an
        // explicit checkpoint upgrades them to the compact v2 run format.
        let v2_path = self.root.join(journal::checkpoint::V2_FILE);
        if v2_path
            .try_exists()
            .map_err(|e| Error::io("find checkpoint", &self.root, e))?
        {
            let published =
                journal::checkpoint::v2::save(&v2_path, identity, &session.state)?;
            self.fault.hit(Boundary::BeforeCheckpointInstall, &detail)?;
            published.draft.publish(&published.path)?;
            // Self-heal a v1 copy left behind by an interrupted upgrade.
            let stale_v1 = self.root.join(journal::checkpoint::V1_FILE);
            if stale_v1
                .try_exists()
                .map_err(|e| Error::io("find checkpoint", &stale_v1, e))?
            {
                fs::remove_file(&stale_v1)
                    .map_err(|e| Error::io("retire v1 checkpoint", &stale_v1, e))?;
            }
            self.fault.hit(Boundary::AfterCheckpointInstall, &detail)?;
        } else {
            let (published, stale_v1) =
                upgrade_to_v2(&self.root, identity, &session.state)?;
            self.fault.hit(Boundary::BeforeCheckpointInstall, &detail)?;
            // publish() syncs the directory, so v2 is authoritative once this
            // returns even if the stale v1 removal below is interrupted.
            published.draft.publish(&published.path)?;
            if let Some(v1_path) = stale_v1 {
                fs::remove_file(&v1_path)
                    .map_err(|e| Error::io("retire v1 checkpoint", &v1_path, e))?;
            }
            self.fault.hit(Boundary::AfterCheckpointInstall, &detail)?;
        }
        session.journal.compact(&session.state, identity)?;
        Ok(lsn)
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
            journal::checkpoint::load_checkpoint(&self.root, image.identity, image.geometry)?;
        let journal = Journal::recover(
            &self.root.join(LOG),
            image.identity,
            &mut state,
            writable,
            trace_limit,
        )?;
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
    let checkpoint = dir.join(V1_FILE);
    journal::checkpoint::v1::save(&checkpoint, identity, &state)?
        .publish(&checkpoint)?;
    Journal::create(&dir.join(LOG), identity)?;
    fsutil::sync_dir(dir)
}
