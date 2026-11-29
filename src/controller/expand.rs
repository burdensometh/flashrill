use crate::media::Expansion;
use crate::{Controller, Result};

impl Controller {
    /// Appends erase blocks to an existing device. The original blocks keep
    /// their bytes, logical versions, bad reasons and wear counters; new
    /// blocks may use page counts that differ from the original geometry and
    /// from each other.
    ///
    /// The image is extended and a draft descriptor is synced before the
    /// committed descriptor is atomically replaced. Interrupting the switch
    /// leaves a pending descriptor that the next writable open completes, so
    /// every reopen finishes or reports the same expanded layout. Retrying an
    /// interrupted call resumes it; a call that already returned is complete
    /// and applying another plan appends further blocks.
    pub fn expand(&self, plan: &Expansion) -> Result<crate::Layout> {
        let mut session = self.writable()?;
        let target = session.state.layout.expanded(plan)?;
        session.image.expand(target.clone(), self.fault.as_ref())?;
        session.state.adopt_layout(target.clone())?;
        // The descriptor already commits the new blocks; persist the block
        // table so the regular checkpoint path can describe them.
        let path = self.root().join("checkpoint.v1");
        let identity = session.image.identity;
        let lsn = session.state.last_lsn;
        let draft = crate::journal::save_checkpoint(&path, identity, &session.state)?;
        let detail = format!("checkpoint_lsn={lsn}");
        session
            .fault
            .hit(crate::Boundary::BeforeCheckpointInstall, &detail)?;
        draft.publish(&path)?;
        session
            .fault
            .hit(crate::Boundary::AfterCheckpointInstall, &detail)?;
        session.journal.compact(&session.state, identity)?;
        Ok(target)
    }
}
