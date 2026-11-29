use std::collections::BTreeMap;
use std::fmt;

use crate::journal::Health;
use crate::media::Slot;
use crate::{Controller, PageAddress, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuditProblem {
    UnreadableMapping,
    WrongPhysicalIdentity,
    UntrackedFuturePage,
    WrongEraseEpoch,
}

impl fmt::Display for AuditProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnreadableMapping => "unreadable-mapping",
            Self::WrongPhysicalIdentity => "wrong-physical-identity",
            Self::UntrackedFuturePage => "untracked-future-page",
            Self::WrongEraseEpoch => "wrong-erase-epoch",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Issue {
    pub kind: AuditProblem,
    pub ppa: PageAddress,
    pub lba: Option<u64>,
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ppa={} lba={:?}", self.kind, self.ppa, self.lba)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AuditReport {
    pub lsn: u64,
    pub active: usize,
    pub verified: usize,
    pub known_pending: usize,
    pub dirty: usize,
    pub erased: usize,
    pub torn: usize,
    pub problems: Vec<Issue>,
}

impl Controller {
    /// Compares durable receipts to physical slots without modifying the device.
    pub fn audit(&self) -> Result<AuditReport> {
        let session = self.load(false, 0)?;
        let state = &session.state;
        let mut out = AuditReport {
            lsn: state.last_lsn,
            active: state.mapping.len(),
            known_pending: state.programs.len(),
            ..AuditReport::default()
        };
        for (index, block) in state.blocks.iter().enumerate() {
            let index = index as u32;
            let live: BTreeMap<_, _> = state
                .mapping
                .live_pages(index)
                .into_iter()
                .map(|entry| (entry.address.page, entry))
                .collect();
            let slots = session.image.scan_block(index)?;
            for (page, slot) in slots.into_iter().enumerate() {
                let address = state.ready_ppa(index, page as u32);
                if let Some(entry) = live.get(&(page as u32)) {
                    match slot {
                        Slot::Programmed(tag)
                            if tag.lba == entry.lba
                                && tag.logical_version == entry.logical_version
                                && tag.program_id == entry.program_id
                                && tag.erase_epoch == entry.address.epoch =>
                        {
                            out.verified += 1
                        }
                        Slot::Programmed(_) => out.issue(
                            AuditProblem::WrongPhysicalIdentity,
                            address,
                            Some(entry.lba),
                        ),
                        _ => out.issue(AuditProblem::UnreadableMapping, address, Some(entry.lba)),
                    }
                    continue;
                }
                match slot {
                    Slot::Erased => out.erased += 1,
                    Slot::Torn => out.torn += 1,
                    Slot::Programmed(tag) => {
                        out.dirty += 1;
                        if matches!(block.health, Health::Ready | Health::Quarantined(_))
                            && tag.erase_epoch != address.epoch
                        {
                            out.issue(AuditProblem::WrongEraseEpoch, address, Some(tag.lba));
                        }
                        if tag.program_id > state.last_lsn {
                            out.issue(AuditProblem::UntrackedFuturePage, address, Some(tag.lba));
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

impl AuditReport {
    fn issue(&mut self, kind: AuditProblem, ppa: PageAddress, lba: Option<u64>) {
        self.problems.push(Issue { kind, ppa, lba });
    }
}
