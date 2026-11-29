use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::mapping::{checked_span, MapEntry, Mapping, TrimRange, MAX_BATCH_SECTORS};
use crate::telemetry::Counters;
use crate::{Error, Geometry, PageAddress, Result};

use super::{BadReason, Origin, Program, Record};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Health {
    Ready,
    Erasing(u64),
    Retired(BadReason),
}

impl fmt::Display for Health {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ready => f.write_str("ready"),
            Self::Erasing(id) => write!(f, "erasing:{id}"),
            Self::Retired(reason) => write!(f, "retired:{reason}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockState {
    pub epoch: u64,
    pub erase_count: u64,
    pub health: Health,
    pub bad_lsn: Option<u64>,
}

impl Default for BlockState {
    fn default() -> Self {
        Self {
            epoch: 0,
            erase_count: 0,
            health: Health::Ready,
            bad_lsn: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingProgram {
    pub program: Program,
    pub done: bool,
}

/// The durable result of one batch barrier. Keeping the full published delta
/// lets a caller confirm a lost receipt with the original token without
/// issuing any new physical program.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchReceipt {
    pub token: String,
    pub lsn: u64,
    pub maps: Vec<MapEntry>,
    pub trims: Vec<TrimRange>,
}

#[derive(Clone, Debug)]
pub(crate) struct State {
    pub geometry: Geometry,
    pub last_lsn: u64,
    pub mapping: Mapping,
    pub blocks: Vec<BlockState>,
    pub programs: BTreeMap<u64, PendingProgram>,
    prepared_slots: BTreeSet<(u32, u32)>,
    pub batches: BTreeMap<String, BatchReceipt>,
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
            batches: BTreeMap::new(),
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
            Record::BatchCommit { token, maps, trims } => {
                self.batch_commit(lsn, token, maps, trims)?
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
                if self.block(block)?.health != Health::Ready || !self.unreferenced(block) {
                    return Err(Error::Corrupt(format!(
                        "retirement of referenced or unavailable block {block}"
                    )));
                }
                self.blocks[block as usize].health = Health::Retired(BadReason::Operator);
                self.blocks[block as usize].bad_lsn = Some(lsn);
            }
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

    /// Reports the durable receipt of an already committed batch token.
    pub fn batch(&self, token: &str) -> Option<&BatchReceipt> {
        self.batches.get(token)
    }

    fn batch_commit(
        &mut self,
        lsn: u64,
        token: String,
        maps: Vec<MapEntry>,
        trims: Vec<TrimRange>,
    ) -> Result<()> {
        if maps.is_empty() && trims.is_empty() {
            return Err(Error::Corrupt("empty batch commit".into()));
        }
        if maps.len() > MAX_BATCH_SECTORS || trims.len() > MAX_BATCH_SECTORS {
            return Err(Error::Corrupt("batch commit exceeds v1 limits".into()));
        }
        if self.batches.contains_key(&token) {
            return Err(Error::Corrupt(format!(
                "duplicate batch commit token {token:?}"
            )));
        }
        let mut addresses = BTreeSet::new();
        let mut batch_lbas = BTreeSet::new();
        for item in &maps {
            if item.program_id >= lsn
                || item.lba >= self.geometry.logical_sectors
                || !self.geometry.supports(item.address)
                || !batch_lbas.insert(item.lba)
            {
                return Err(Error::Corrupt(format!(
                    "batch map for LBA {} precedes its commitment",
                    item.lba
                )));
            }
            if !addresses.insert((item.address.block, item.address.page)) {
                return Err(Error::Corrupt(
                    "batch commit aliases a physical slot".into(),
                ));
            }
            let attempt = self
                .programs
                .get(&item.program_id)
                .filter(|attempt| attempt.done)
                .ok_or_else(|| {
                    Error::Corrupt(format!(
                        "unconfirmed program {} in batch commit",
                        item.program_id
                    ))
                })?;
            if attempt.program.incoming != *item || attempt.program.origin != Origin::Host {
                return Err(Error::Corrupt(format!(
                    "batch map disagrees with program {}",
                    item.program_id
                )));
            }
        }
        // Discards apply to the pre-batch map; the spans must not overlap and
        // must not shadow a sector the same batch publishes.
        let mut ordered: Vec<_> = trims.iter().map(|trim| trim.span()).collect();
        ordered.sort_by_key(|span| span.start);
        for pair in ordered.windows(2) {
            if pair[0].end > pair[1].start {
                return Err(Error::Corrupt("overlapping batch discards".into()));
            }
        }
        if trims.iter().any(|trim| {
            batch_lbas
                .range(trim.start..trim.start + trim.sectors)
                .next()
                .is_some()
        }) {
            return Err(Error::Corrupt(
                "batch discard overlaps a batch mapping".into(),
            ));
        }
        for trim in &trims {
            let span = checked_span(self.geometry, trim.start, trim.sectors)
                .map_err(|e| Error::Corrupt(e.to_string()))?;
            self.mapping.trim(span, trim.removed)?;
            self.counters.trim(u64::from(trim.removed))?;
        }
        self.mapping.apply_batch(&maps)?;
        if !maps.is_empty() {
            self.counters
                .host(maps.len() as u64 * u64::from(self.geometry.sector_bytes))?;
        }
        for item in &maps {
            self.remove_program(item.program_id);
        }
        self.batches.insert(
            token.clone(),
            BatchReceipt {
                token,
                lsn,
                maps,
                trims,
            },
        );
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
