use std::fmt;

use crate::allocator::{Placement, Pool};
use crate::journal::Health;
use crate::reclaim::{MaintenanceBudget, MaintenancePlan};
use crate::{Controller, Result};

use super::io::write_span;
use super::Session;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdmissionStatus {
    Ready,
    AfterForegroundGc,
    Blocked,
    /// Existing erased pages cannot cover the request and the remaining
    /// budget forbids the relocation steps that would free enough space.
    BudgetExhausted,
    RecoveryRequired,
}

impl fmt::Display for AdmissionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ready => "ready",
            Self::AfterForegroundGc => "after-foreground-gc",
            Self::Blocked => "blocked",
            Self::BudgetExhausted => "budget-exhausted",
            Self::RecoveryRequired => "recovery-required",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub struct BudgetUse {
    /// Live pages the foreground maintenance would actually move.
    pub moved_pages: usize,
    /// Whole blocks the foreground maintenance would actually erase.
    pub erased_blocks: usize,
    /// Productive GC steps the foreground maintenance would run.
    pub steps: usize,
}

impl BudgetUse {
    fn record(&mut self, plan: &MaintenancePlan) {
        self.moved_pages += plan.live_pages;
        self.erased_blocks += 1;
        self.steps += 1;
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
    /// The budget the admission decision was evaluated against.
    pub budget: MaintenanceBudget,
    /// Full maintenance sequence needed to make the request programmable.
    pub maintenance: Vec<MaintenancePlan>,
    /// Actual work the sequence performs under the budget.
    pub budget_use: BudgetUse,
    /// Host-available pages projected after the budgeted maintenance runs.
    pub projected_available: usize,
    /// True when the budget stopped maintenance before enough space existed.
    pub budget_limited: bool,
}

impl Controller {
    /// Explains capacity at an identified committed prefix. It does not reserve
    /// pages and uses the legacy single-step foreground maintenance budget.
    pub fn plan_write(&self, start: u64, sectors: u64) -> Result<WritePlan> {
        self.plan_write_within(start, sectors, MaintenanceBudget::legacy_single_step())
    }

    /// Like [`plan_write`](Self::plan_write) but evaluates foreground
    /// maintenance against an explicit caller-supplied budget.
    pub fn plan_write_within(
        &self,
        start: u64,
        sectors: u64,
        budget: MaintenanceBudget,
    ) -> Result<WritePlan> {
        let session = self.load(false, 0)?;
        let span = write_span(session.state.geometry, start, sectors)?;
        let slots = session.placement()?;
        let requested = sectors as usize;
        let available = slots.available(Pool::Host);
        let free = slots.inventory.ready_pages;
        let protected = free.min(slots.inventory.reserve_pages);
        let pending = !session.state.programs.is_empty()
            || session.journal.info.tail_bytes != 0
            || session
                .state
                .blocks
                .iter()
                .any(|block| matches!(block.health, Health::Erasing(_)));

        let mut remaining = budget;
        let mut maintenance = Vec::new();
        let mut budget_use = BudgetUse::default();
        let mut projected_free = free;
        let mut projected_available = available;
        let mut budget_limited = false;

        if !pending && requested != 0 && available < requested {
            let mut view = slots.clone();
            // Simulate productive GC steps while the request still needs space.
            // Each iteration re-selects against the projected placement so the
            // chain reflects pages freed by the previous confirmed erase.
            while projected_available < requested {
                let Some(plan) = session.choose_gc(&view, true) else {
                    break;
                };
                if !remaining.allows_step(plan.live_pages, 1) {
                    budget_limited = true;
                    break;
                }
                remaining.consume(plan.live_pages, 1);
                budget_use.record(&plan);
                projected_free = apply_change(projected_free, plan.expected_available_change);
                projected_available = projected_free.saturating_sub(slots.inventory.reserve_pages);
                view = view.project_after(&plan);
                maintenance.push(plan);
            }
        }

        let candidate = maintenance.first().cloned().or_else(|| {
            if pending {
                None
            } else {
                session.host_gc_plan(&slots, requested)
            }
        });
        let estimated = candidate.as_ref().map(|plan| {
            (free + plan.expected_available_change as usize)
                .saturating_sub(slots.inventory.reserve_pages)
        });

        let status = if pending {
            AdmissionStatus::RecoveryRequired
        } else if requested == 0 || available >= requested {
            AdmissionStatus::Ready
        } else if projected_available >= requested {
            AdmissionStatus::AfterForegroundGc
        } else if budget_limited {
            AdmissionStatus::BudgetExhausted
        } else {
            AdmissionStatus::Blocked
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
            budget,
            maintenance,
            budget_use,
            projected_available,
            budget_limited,
        })
    }
}

impl Session<'_> {
    pub fn host_gc_plan(&self, slots: &Placement, requested: usize) -> Option<MaintenancePlan> {
        if slots.available(Pool::Host) >= requested {
            return None;
        }
        self.choose_gc(slots, true)
    }
}

/// Applies a signed page-count change without underflowing the unsigned total.
fn apply_change(value: usize, change: i64) -> usize {
    if change >= 0 {
        value.saturating_add(change as usize)
    } else {
        value.saturating_sub(change.unsigned_abs() as usize)
    }
}
