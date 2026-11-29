use crate::allocator::{Placement, Pool};
use crate::controller::Session;
use crate::journal::{BadReason, Health, Origin, Record};
use crate::{Controller, Error, PageAddress, Result};

use super::{MaintenancePlan, PlanKind};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MoveReceipt {
    pub lba: u64,
    pub previous: PageAddress,
    pub current: PageAddress,
    pub version: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceReport {
    pub kind: PlanKind,
    pub source: u32,
    pub moves: Vec<MoveReceipt>,
    pub publication_lsn: u64,
    pub completed_lsn: u64,
    pub source_erase_count: u64,
    pub source_health: Health,
    pub available_change: i64,
}

impl Controller {
    pub fn collect_step(&self) -> Result<Option<MaintenanceReport>> {
        let mut session = self.writable()?;
        let slots = session.placement()?;
        session.collect_once(&slots)
    }

    pub fn level_step(&self) -> Result<Option<MaintenanceReport>> {
        let mut session = self.writable()?;
        let slots = session.placement()?;
        let Some(plan) = session.choose_wear(&slots) else {
            return Ok(None);
        };
        let min_wear =
            session.state.block(plan.block)?.erase_count + session.state.geometry.wear_gap;
        let pool = Pool::Move {
            source: plan.block,
            minimum_wear: min_wear,
            favor_worn: true,
        };
        session.relocate(plan, &slots, pool).map(Some)
    }

    pub fn retire_block(&self, block: u32) -> Result<Option<MaintenanceReport>> {
        let mut session = self.writable()?;
        let health = session
            .state
            .block(block)
            .map_err(|_| Error::Invalid(format!("unknown block {block}")))?
            .health;
        if matches!(health, Health::Retired(_)) {
            return Ok(None);
        }
        let slots = session.placement()?;
        let source = &slots.inventory.blocks[block as usize];
        let pool = Pool::Retire { source: block };
        let plan = MaintenancePlan {
            kind: PlanKind::Retire,
            block,
            live_pages: source.live,
            destination_pages: slots.available(pool),
            expected_available_change: -(source.placeable() as i64 + source.live as i64),
            erase_retires_source: false,
        };
        session.relocate(plan, &slots, pool).map(Some)
    }

    /// Stops new writes and relocation targets for a block. Live pages stay
    /// readable and eligible to be drained by [`retire_block`].
    ///
    /// A block already withdrawn or retired is left unchanged.
    pub fn quarantine_block(&self, block: u32) -> Result<bool> {
        let mut session = self.writable()?;
        let health = session
            .state
            .block(block)
            .map_err(|_| Error::Invalid(format!("unknown block {block}")))?
            .health;
        if !matches!(health, Health::Ready) {
            return Ok(false);
        }
        session.append(Record::Quarantine {
            block,
            reason: BadReason::Operator,
        })?;
        Ok(true)
    }

    /// Relocates the remaining live pages of a quarantined block and retires
    /// it. The block must already be quarantined, so a drain cannot begin an
    /// ordinary reclaim step by surprise.
    pub fn drain_block(&self, block: u32) -> Result<Option<MaintenanceReport>> {
        let mut session = self.writable()?;
        let health = session
            .state
            .block(block)
            .map_err(|_| Error::Invalid(format!("unknown block {block}")))?
            .health;
        if !matches!(health, Health::Quarantined(_)) {
            return Err(Error::Invalid(format!("block {block} is not quarantined")));
        }
        let slots = session.placement()?;
        let source = &slots.inventory.blocks[block as usize];
        let pool = Pool::Retire { source: block };
        let plan = MaintenancePlan {
            kind: PlanKind::Retire,
            block,
            live_pages: source.live,
            destination_pages: slots.available(pool),
            expected_available_change: -(source.placeable() as i64 + source.live as i64),
            erase_retires_source: false,
        };
        session.relocate(plan, &slots, pool).map(Some)
    }
}

impl Session<'_> {
    pub fn collect_once(&mut self, slots: &Placement) -> Result<Option<MaintenanceReport>> {
        let Some(plan) = self.choose_gc(slots, false) else {
            return Ok(None);
        };
        self.execute_gc(slots, plan).map(Some)
    }

    pub fn execute_gc(
        &mut self,
        slots: &Placement,
        plan: MaintenancePlan,
    ) -> Result<MaintenanceReport> {
        let pool = Pool::Move {
            source: plan.block,
            minimum_wear: 0,
            favor_worn: false,
        };
        self.relocate(plan, slots, pool)
    }

    fn relocate(
        &mut self,
        plan: MaintenancePlan,
        slots: &Placement,
        pool: Pool,
    ) -> Result<MaintenanceReport> {
        let source = plan.block;
        let entries = self.state.mapping.live_pages(source);
        let targets = slots.reserve(entries.len(), pool)?;
        let origin = match plan.kind {
            PlanKind::GarbageCollect => Origin::Gc,
            PlanKind::Wear => Origin::Wear,
            PlanKind::Retire => Origin::Retire,
        };
        let mut moves = Vec::with_capacity(entries.len());
        let mut replacements = Vec::with_capacity(entries.len());
        for (entry, target) in entries.into_iter().zip(targets) {
            let (_, data) = self.read_entry(entry)?;
            let new = self.program(entry.lba, target, &data, origin)?;
            let (_, verified) = self.read_entry(new)?;
            if verified != data {
                return Err(Error::BadPage {
                    lba: new.lba,
                    ppa: new.address,
                    detail: "source and target payload differ".into(),
                });
            }
            moves.push(MoveReceipt {
                lba: entry.lba,
                previous: entry.address,
                current: target,
                version: entry.logical_version,
            });
            replacements.push(new);
        }
        let publication_lsn = self.publish(&replacements, origin)?;
        if !self.state.unreferenced(source) {
            return Err(Error::Corrupt(format!(
                "relocated source block {source} remains referenced"
            )));
        }
        // Draining a quarantined block finishes by retiring it. It was already
        // withdrawn from new writes and moves, so no erase is attempted.
        let completed_lsn =
            if plan.kind == PlanKind::Retire || self.state.block(source)?.quarantined() {
                self.append(Record::Retire { block: source })?
            } else {
                self.erase_block(source)?
            };
        let state = self.state.block(source)?;
        Ok(MaintenanceReport {
            kind: plan.kind,
            source,
            moves,
            publication_lsn,
            completed_lsn,
            source_erase_count: state.erase_count,
            source_health: state.health,
            available_change: plan.expected_available_change,
        })
    }
}
