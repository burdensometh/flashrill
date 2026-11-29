use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::mapping::{checked_span, MapEntry, Mapping, MAX_BATCH_SECTORS};
use crate::telemetry::Counters;
use crate::{Error, Geometry, PageAddress, Result};

use super::{BadReason, Origin, Program, Record};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Health {
    Ready,
    Erasing(u64),
    /// No longer eligible for programming. Live pages may remain and are
    /// still readable and relocatable; the block retires once drained.
    Quarantined(BadReason),
    Retired(BadReason),
}

impl fmt::Display for Health {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready => f.write_str("ready"),
            Self::Erasing(id) => write!(f, "erasing:{id}"),
            Self::Quarantined(reason) => write!(f, "quarantined:{reason}"),
            Self::Retired(reason) => write!(f, "retired:{reason}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockState {
    pub epoch: u64,
    pub erase_count: u64,
    pub health: Health,
    /// Retirement evidence: the LSN that made the block unavailable for
    /// programming. A quarantined block has no retirement record yet.
    pub bad_lsn: Option<u64>,
    /// First durable quarantine evidence. Legacy blocks retired before
    /// quarantine existed have none, so this stays blank for them.
    pub quarantine_lsn: Option<u64>,
}

impl Default for BlockState {
    fn default() -> Self {
        Self {
            epoch: 0,
            erase_count: 0,
            health: Health::Ready,
            bad_lsn: None,
            quarantine_lsn: None,
        }
    }
}

impl BlockState {
    pub fn quarantined(&self) -> bool {
        matches!(self.health, Health::Quarantined(_))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingProgram {
    pub program: Program,
    pub done: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct State {
    pub geometry: Geometry,
    pub last_lsn: u64,
    pub mapping: Mapping,
    pub blocks: Vec<BlockState>,
    pub programs: BTreeMap<u64, PendingProgram>,
    prepared_slots: BTreeSet<(u32, u32)>,
    pub counters: Counters,
}

impl State {
    pub fn blank(geometry: Geometry, bad: &BTreeSet<u32>) -> Self {
        let mut blocks = vec![BlockState::default(); geometry.blocks as usize];
        for &block in bad {
            blocks[block as usize].health = Health::Retired(BadReason::Factory);
            blocks[block as usize].bad_lsn = Some(0);
        }
        Self {
            geometry,
            last_lsn: 0,
            mapping: Mapping::default(),
            blocks,
            programs: BTreeMap::new(),
            prepared_slots: BTreeSet::new(),
            counters: Counters::default(),
        }
    }

    pub fn next_lsn(&self) -> Result<u64> {
        self.last_lsn
            .checked_add(1)
            .ok_or_else(|| Error::Corrupt("journal LSN exhausted".into()))
    }

    pub fn block(&self, block: u32) -> Result<BlockState> {
        self.blocks
            .get(block as usize)
            .copied()
            .ok_or_else(|| Error::Corrupt(format!("block {block} outside geometry")))
    }

    pub fn apply(&mut self, lsn: u64, event: Record) -> Result<()> {
        if lsn != self.next_lsn()? {
            return Err(Error::Corrupt(format!("noncontiguous journal LSN {lsn}")));
        }
        match event {
            Record::Program(program) => self.start_program(lsn, program)?,
            Record::ProgramDone { id } => self.program_done(id)?,
            Record::Abandon { id, torn } => self.abandon(id, torn)?,
            Record::Commit { ids } => self.commit(&ids)?,
            Record::Trim {
                start,
                count,
                removed,
            } => {
                let span = checked_span(self.geometry, start, count)
                    .map_err(|e| Error::Corrupt(e.to_string()))?;
                self.mapping.trim(span, removed)?;
                self.counters.trim(u64::from(removed))?;
            }
            Record::Erase { block, epoch } => {
                let prior = self.block(block)?;
                if prior.epoch != epoch
                    || prior.health != Health::Ready
                    || !self.unreferenced(block)
                {
                    return Err(Error::Corrupt(format!(
                        "erase intent for referenced or unavailable block {block}"
                    )));
                }
                self.blocks[block as usize].health = Health::Erasing(lsn);
            }
            Record::EraseDone { id } => self.erase_done(lsn, id)?,
            Record::EraseRetry { id } => {
                if !self.blocks.iter().any(|b| b.health == Health::Erasing(id)) {
                    return Err(Error::Corrupt(format!("erase retry {id} has no intention")));
                }
                self.counters.retry_erase()?;
            }
            Record::Retire { block } => {
                let prior = self.block(block)?;
                let drainable = matches!(prior.health, Health::Ready | Health::Quarantined(_));
                if !drainable || !self.unreferenced(block) {
                    return Err(Error::Corrupt(format!(
                        "retirement of referenced or unavailable block {block}"
                    )));
                }
                let reason = match prior.health {
                    Health::Quarantined(reason) => reason,
                    _ => BadReason::Operator,
                };
                let block = &mut self.blocks[block as usize];
                block.health = Health::Retired(reason);
                block.bad_lsn = Some(lsn);
            }
            Record::Quarantine { block, reason } => self.quarantine(lsn, block, reason)?,
        }
        self.last_lsn = lsn;
        Ok(())
    }

    fn start_program(&mut self, lsn: u64, program: Program) -> Result<()> {
        let item = program.incoming;
        let address = item.address;
        let block = self.block(address.block)?;
        if !self.geometry.supports(address)
            || item.lba >= self.geometry.logical_sectors
            || item.program_id != lsn
            || item.logical_version == 0
            || block.health != Health::Ready
            || address.epoch != block.epoch
            || self.mapping.contains_slot(address)
            || !self.prepared_slots.insert((address.block, address.page))
        {
            return Err(Error::Corrupt(format!(
                "invalid program intent for LBA {} at {address}",
                item.lba
            )));
        }
        self.verify_previous(program)?;
        self.programs.insert(
            lsn,
            PendingProgram {
                program,
                done: false,
            },
        );
        Ok(())
    }

    fn verify_previous(&self, program: Program) -> Result<()> {
        let item = program.incoming;
        let current = self.mapping.entry(item.lba);
        let same_previous = current.map(|current| current.address) == program.previous;
        let version_matches = match (program.origin, current) {
            (Origin::Host, _) => item.logical_version == item.program_id,
            (_, Some(current)) => {
                current.logical_version == item.logical_version
                    && current.address.block != item.address.block
            }
            (_, None) => false,
        };
        if !same_previous || !version_matches {
            return Err(Error::Corrupt(format!(
                "stale program predecessor for LBA {}",
                item.lba
            )));
        }
        Ok(())
    }

    fn program_done(&mut self, id: u64) -> Result<()> {
        let entry = self
            .programs
            .get_mut(&id)
            .ok_or_else(|| Error::Corrupt(format!("unknown completed program {id}")))?;
        if entry.done {
            return Err(Error::Corrupt(format!("duplicate completed program {id}")));
        }
        entry.done = true;
        self.counters.program(entry.program.origin)
    }

    fn remove_program(&mut self, id: u64) -> Option<PendingProgram> {
        let entry = self.programs.remove(&id)?;
        let ppa = entry.program.incoming.address;
        self.prepared_slots.remove(&(ppa.block, ppa.page));
        Some(entry)
    }

    fn abandon(&mut self, id: u64, torn: bool) -> Result<()> {
        let entry = self
            .remove_program(id)
            .ok_or_else(|| Error::Corrupt(format!("unknown abandoned program {id}")))?;
        if torn && entry.done {
            return Err(Error::Corrupt(
                "completed program cannot be marked torn".into(),
            ));
        }
        self.counters.abandon(entry.done, torn)
    }

    fn commit(&mut self, ids: &[u64]) -> Result<()> {
        if ids.is_empty() || ids.len() > MAX_BATCH_SECTORS {
            return Err(Error::Corrupt("invalid size of map commit".into()));
        }
        let mut entries: Vec<MapEntry> = Vec::with_capacity(ids.len());
        let mut origin = None;
        for id in ids {
            let attempt = self
                .programs
                .get(id)
                .filter(|attempt| attempt.done)
                .ok_or_else(|| Error::Corrupt(format!("unconfirmed program {id} in map commit")))?;
            let program = attempt.program;
            self.verify_previous(program)?;
            if origin.is_some_and(|first| first != program.origin) {
                return Err(Error::Corrupt("mixed origins in map commit".into()));
            }
            if program.origin == Origin::Host
                && entries
                    .last()
                    .is_some_and(|last| program.incoming.lba != last.lba + 1)
            {
                return Err(Error::Corrupt(
                    "host map commit is not a contiguous logical span".into(),
                ));
            }
            entries.push(program.incoming);
            origin = Some(program.origin);
        }
        self.mapping.apply_batch(&entries)?;
        if origin == Some(Origin::Host) {
            self.counters
                .host(ids.len() as u64 * u64::from(self.geometry.sector_bytes))?;
        } else {
            self.counters.move_pages(ids.len() as u64)?;
        }
        for id in ids {
            self.remove_program(*id);
        }
        Ok(())
    }

    pub fn unreferenced(&self, block: u32) -> bool {
        self.mapping.live_count(block) == 0
            && self
                .prepared_slots
                .range((block, 0)..=(block, u32::MAX))
                .next()
                .is_none()
    }

    pub fn pending_slots(&self, block: u32) -> impl Iterator<Item = u32> + '_ {
        self.prepared_slots
            .range((block, 0)..=(block, u32::MAX))
            .map(|(_, page)| *page)
    }

    fn quarantine(&mut self, lsn: u64, block: u32, reason: BadReason) -> Result<()> {
        // Quarantine may stop a block that still holds live pages, but it must
        // not be applied while an unresolved program has a reserved slot, since
        // that program could still publish onto the block.
        let pending = self
            .prepared_slots
            .range((block, 0)..=(block, u32::MAX))
            .next()
            .is_some();
        if self.block(block)?.health != Health::Ready || pending {
            return Err(Error::Corrupt(format!(
                "quarantine of unavailable block {block}"
            )));
        }
        if matches!(reason, BadReason::Factory) {
            return Err(Error::Corrupt(
                "factory retirement is a formatting fact, not a quarantine".into(),
            ));
        }
        let block = &mut self.blocks[block as usize];
        block.health = Health::Quarantined(reason);
        block.quarantine_lsn = Some(lsn);
        Ok(())
    }

    fn erase_done(&mut self, lsn: u64, id: u64) -> Result<()> {
        let pos = self
            .blocks
            .iter()
            .position(|block| block.health == Health::Erasing(id))
            .ok_or_else(|| Error::Corrupt(format!("erase {id} has no pending intent")))?;
        let block = &mut self.blocks[pos];
        block.erase_count = block
            .erase_count
            .checked_add(1)
            .ok_or_else(|| Error::Corrupt("wear count exhausted".into()))?;
        block.epoch = block.erase_count;
        if block.erase_count >= self.geometry.erase_limit {
            block.health = Health::Retired(BadReason::Endurance);
            block.bad_lsn = Some(lsn);
        } else {
            block.health = Health::Ready;
        }
        self.counters.erase()
    }

    pub fn ready_ppa(&self, block: u32, page: u32) -> PageAddress {
        PageAddress {
            block,
            page,
            epoch: self.blocks[block as usize].epoch,
        }
    }
}
