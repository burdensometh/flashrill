use std::fmt;

use crate::journal::{Health, Record};
use crate::media::Slot;
use crate::{Controller, PageAddress, Result};

use super::Session;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryAction {
    ConfirmAndAbandonProgram,
    AbandonConfirmedProgram,
    ReleaseBlankSlot,
    RecordTornSlot,
    ConfirmErasedBlock,
    RetryErase,
}

impl fmt::Display for RecoveryAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ConfirmAndAbandonProgram => "confirm-orphan",
            Self::AbandonConfirmedProgram => "abandon-confirmed",
            Self::ReleaseBlankSlot => "release-blank-slot",
            Self::RecordTornSlot => "record-torn-slot",
            Self::ConfirmErasedBlock => "confirm-erased-block",
            Self::RetryErase => "retry-erase",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PendingRecovery {
    pub id: u64,
    pub action: RecoveryAction,
    pub address: Option<PageAddress>,
    pub block: u32,
}

impl Controller {
    /// Uses the same classification as writable recovery while retaining a shared lock.
    pub fn recovery_plan(&self) -> Result<Vec<PendingRecovery>> {
        self.load(false, 0)?.pending_recovery()
    }
}

impl Session<'_> {
    fn pending_recovery(&self) -> Result<Vec<PendingRecovery>> {
        let mut result = Vec::new();
        for (&id, entry) in &self.state.programs {
            let program = entry.program;
            let incoming = program.incoming;
            let physical = self.image.slot(incoming.address)?;
            let complete = matches!(physical, Slot::Programmed(tag)
                if tag.lba == incoming.lba && tag.program_id == id
                    && tag.erase_epoch == incoming.address.epoch
                    && tag.logical_version == incoming.logical_version && tag.payload_crc == program.crc);
            let action = if entry.done {
                RecoveryAction::AbandonConfirmedProgram
            } else if complete {
                RecoveryAction::ConfirmAndAbandonProgram
            } else if physical == Slot::Erased {
                RecoveryAction::ReleaseBlankSlot
            } else {
                RecoveryAction::RecordTornSlot
            };
            result.push(PendingRecovery {
                id,
                action,
                address: Some(incoming.address),
                block: incoming.address.block,
            });
        }
        for (block, state) in self.state.blocks.iter().enumerate() {
            let Health::Erasing(id) = state.health else {
                continue;
            };
            let block = block as u32;
            let erased = self
                .image
                .scan_block(block)?
                .iter()
                .all(|slot| *slot == Slot::Erased);
            let action = if erased {
                RecoveryAction::ConfirmErasedBlock
            } else {
                RecoveryAction::RetryErase
            };
            result.push(PendingRecovery {
                id,
                action,
                address: None,
                block,
            });
        }
        Ok(result)
    }

    pub fn reconcile(&mut self) -> Result<()> {
        self.journal.normalize_tail()?;
        // Any block touched by an unresolved program or erase is verified
        // against the media before its slots can be allocated.
        self.media.note_reconciliation(&self.state);
        for ready in self.pending_recovery()? {
            let id = ready.id;
            match ready.action {
                RecoveryAction::ConfirmAndAbandonProgram => {
                    self.image.sync()?;
                    self.append(Record::ProgramDone { id })?;
                    self.append(Record::Abandon { id, torn: false })?;
                }
                RecoveryAction::AbandonConfirmedProgram | RecoveryAction::ReleaseBlankSlot => {
                    self.append(Record::Abandon { id, torn: false })?;
                }
                RecoveryAction::RecordTornSlot => {
                    self.append(Record::Abandon { id, torn: true })?;
                }
                RecoveryAction::ConfirmErasedBlock => {
                    self.image.sync()?;
                    self.append(Record::EraseDone { id })?;
                }
                RecoveryAction::RetryErase => {
                    self.append(Record::EraseRetry { id })?;
                    self.image.erase(ready.block, id, self.fault)?;
                    self.append(Record::EraseDone { id })?;
                }
            }
        }
        Ok(())
    }
}
