use std::fmt;

use crate::allocator::{Placement, Pool, PoolAccounting};
use crate::journal::Health;
use crate::mapping::DataClass;
use crate::reclaim::MaintenancePlan;
use crate::{Controller, Result};

use super::io::write_span;
use super::Session;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdmissionStatus {
    Ready,
    AfterForegroundGc,
    Blocked,
    RecoveryRequired,
}

impl fmt::Display for AdmissionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ready => "ready",
            Self::AfterForegroundGc => "after-foreground-gc",
            Self::Blocked => "blocked",
            Self::RecoveryRequired => "recovery-required",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoolPlan {
    pub class: DataClass,
    pub assigned_blocks: usize,
    pub live_pages: usize,
    pub stale_pages: usize,
    pub placeable_pages: usize,
    pub target_pages: usize,
    pub host_quota: usize,
}

impl PoolPlan {
    fn from_placement(slots: &Placement, class: DataClass) -> Self {
        let PoolAccounting {
            assigned_blocks,
            live_pages,
            stale_pages,
            torn_pages: _,
            placeable_pages,
            target_pages: _,
        } = slots.pool_accounting(class);
        Self {
            class,
            assigned_blocks,
            live_pages,
            stale_pages,
            placeable_pages,
            target_pages: slots.target_pages(class),
            host_quota: slots.host_quota(class),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WritePlan {
    pub status: AdmissionStatus,
    pub lsn: u64,
    pub requested_sectors: usize,
    pub mapped_in_range: usize,
    pub erased_pages: usize,
    pub protected_pages: usize,
    pub immediately_available: usize,
    pub estimated_after_step: Option<usize>,
    pub candidate: Option<MaintenancePlan>,
    /// Per-pool quota and target space, hot then cold.
    pub pools: [PoolPlan; 2],
}

impl Controller {
    /// Explains capacity at an identified committed prefix. It does not reserve space.
    pub fn plan_write(&self, start: u64, sectors: u64) -> Result<WritePlan> {
        self.plan_write_class(start, sectors, DataClass::Hot)
    }

    pub fn plan_write_class(
        &self,
        start: u64,
        sectors: u64,
        class: DataClass,
    ) -> Result<WritePlan> {
        let session = self.load(false, 0)?;
        let span = write_span(session.state.geometry, start, sectors)?;
        let slots = session.placement()?;
        let requested = sectors as usize;
        let candidate = session.host_gc_plan(&slots, requested);
        let available = slots.available(Pool::Host { class });
        let free = slots.inventory.ready_pages;
        let protected = free.min(slots.inventory.reserve_pages);
        let pending = !session.state.programs.is_empty()
            || session.journal.info.tail_bytes != 0
            || session
                .state
                .blocks
                .iter()
                .any(|block| matches!(block.health, Health::Erasing(_)));

        // Calculate the reserve deduction after adding the net physical gain.
        // If ready space has fallen below the reserve, only the excess is
        // newly usable by the host.
        let estimated = candidate.as_ref().map(|plan| {
            (free + plan.expected_available_change as usize)
                .saturating_sub(slots.inventory.reserve_pages)
        });
        let status = match (requested, pending, estimated) {
            (0, _, _) => AdmissionStatus::Ready,
            (_, true, _) => AdmissionStatus::RecoveryRequired,
            (_, false, _) if available >= requested => AdmissionStatus::Ready,
            (_, false, Some(after)) if after >= requested => AdmissionStatus::AfterForegroundGc,
            _ => AdmissionStatus::Blocked,
        };
        Ok(WritePlan {
            status,
            lsn: session.state.last_lsn,
            requested_sectors: requested,
            mapped_in_range: session.state.mapping.resolve_span(span).count(),
            erased_pages: free,
            protected_pages: protected,
            immediately_available: available,
            estimated_after_step: if pending { None } else { estimated },
            candidate: if pending { None } else { candidate },
            pools: [
                PoolPlan::from_placement(&slots, DataClass::Hot),
                PoolPlan::from_placement(&slots, DataClass::Cold),
            ],
        })
    }
}

impl Session<'_> {
    pub fn host_gc_plan(&self, slots: &Placement, requested: usize) -> Option<MaintenancePlan> {
        if slots.available(Pool::Host {
            class: DataClass::Hot,
        }) >= requested
        {
            return None;
        }
        self.choose_gc(slots, true)
    }
}
