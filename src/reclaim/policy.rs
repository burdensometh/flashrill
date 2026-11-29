use crate::allocator::{BlockReport, Placement, Pool};
use crate::controller::Session;
use crate::journal::Health;
use crate::{Controller, Error, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanKind {
    GarbageCollect,
    Wear,
    Retire,
}

impl PlanKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::GarbageCollect => "gc",
            Self::Wear => "wear",
            Self::Retire => "retire",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaintenancePlan {
    pub kind: PlanKind,
    pub block: u32,
    pub live_pages: usize,
    pub destination_pages: usize,
    pub expected_available_change: i64,
    pub erase_retires_source: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CandidateReason {
    Eligible,
    PendingErase,
    PendingProgram,
    BadBlock,
    NoReclaimablePages,
    NoLiveData,
    NotSealed,
    WearGapTooSmall,
    DestinationCapacity,
    NoNetReclamation,
}

impl CandidateReason {
    pub fn name(self) -> &'static str {
        match self {
            Self::Eligible => "eligible",
            Self::PendingErase => "pending-erase",
            Self::PendingProgram => "pending-program",
            Self::BadBlock => "bad-block",
            Self::NoReclaimablePages => "no-reclaimable-pages",
            Self::NoLiveData => "no-live-data",
            Self::NotSealed => "not-sealed",
            Self::WearGapTooSmall => "wear-gap-too-small",
            Self::DestinationCapacity => "destination-capacity",
            Self::NoNetReclamation => "no-net-reclamation",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CandidateDecision {
    pub block: u32,
    pub reason: CandidateReason,
    pub latest_version_bound: Option<u64>,
    pub live: usize,
    pub stale: usize,
    pub placeable: usize,
    pub wear: u64,
    pub required_destination_wear: u64,
    pub available_destination_pages: Option<usize>,
    pub net_pages: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MaintenanceAnalysis {
    pub kind: PlanKind,
    pub last_lsn: u64,
    pub selected: Option<MaintenancePlan>,
    pub candidates: Vec<CandidateDecision>,
}

impl Controller {
    pub fn plan_gc(&self) -> Result<Option<MaintenancePlan>> {
        let session = self.load(false, 0)?;
        let slots = session.placement()?;
        Ok(session.choose_gc(&slots, false))
    }

    pub fn plan_wear(&self) -> Result<Option<MaintenancePlan>> {
        let session = self.load(false, 0)?;
        let slots = session.placement()?;
        Ok(session.choose_wear(&slots))
    }

    pub fn analyze_maintenance(&self, kind: PlanKind) -> Result<MaintenanceAnalysis> {
        let session = self.load(false, 0)?;
        let slots = session.placement()?;
        let chosen = match kind {
            PlanKind::GarbageCollect => session.choose_gc(&slots, false),
            PlanKind::Wear => session.choose_wear(&slots),
            PlanKind::Retire => {
                return Err(Error::Invalid(
                    "retirement analysis requires an explicit source".into(),
                ))
            }
        };
        let ceiling = max_wear(&slots);
        let candidates = slots
            .inventory
            .blocks
            .iter()
            .map(|report| session.assess(&slots, report, kind, ceiling, false).0)
            .collect();
        Ok(MaintenanceAnalysis {
            kind,
            last_lsn: session.state.last_lsn,
            selected: chosen,
            candidates,
        })
    }
}

impl Session<'_> {
    pub fn choose_gc(&self, slots: &Placement, foreground: bool) -> Option<MaintenancePlan> {
        let mut candidates: Vec<_> = slots
            .inventory
            .blocks
            .iter()
            .filter_map(|report| {
                self.assess(slots, report, PlanKind::GarbageCollect, 0, foreground)
                    .1
            })
            .collect();
        candidates.sort_unstable_by_key(|plan| {
            (
                plan.expected_available_change <= 0,
                plan.live_pages,
                std::cmp::Reverse(plan.expected_available_change),
                plan.block,
            )
        });
        candidates.into_iter().next()
    }

    pub fn choose_wear(&self, slots: &Placement) -> Option<MaintenancePlan> {
        let ceiling = max_wear(slots);
        slots
            .inventory
            .blocks
            .iter()
            .filter_map(|report| {
                let (decision, plan) = self.assess(slots, report, PlanKind::Wear, ceiling, false);
                let plan = plan?;
                Some((
                    report.state.erase_count,
                    decision.latest_version_bound?,
                    plan.live_pages,
                    report.block,
                    plan,
                ))
            })
            .min_by_key(|(wear, freshness, live, id, _)| (*wear, *freshness, *live, *id))
            .map(|(_, _, _, _, plan)| plan)
    }

    fn assess(
        &self,
        slots: &Placement,
        source: &BlockReport,
        kind: PlanKind,
        ceiling: u64,
        foreground: bool,
    ) -> (CandidateDecision, Option<MaintenancePlan>) {
        let mut decision = CandidateDecision {
            block: source.block,
            reason: CandidateReason::Eligible,
            latest_version_bound: None,
            live: source.live,
            stale: source.stale + source.torn,
            placeable: source.placeable(),
            wear: source.state.erase_count,
            required_destination_wear: 0,
            available_destination_pages: None,
            net_pages: None,
        };
        decision.reason = match source.state.health {
            Health::Erasing(_) => CandidateReason::PendingErase,
            Health::Retired(_) => CandidateReason::BadBlock,
            Health::Ready if source.pending != 0 => CandidateReason::PendingProgram,
            Health::Ready => match kind {
                PlanKind::GarbageCollect if decision.stale == 0 => {
                    CandidateReason::NoReclaimablePages
                }
                PlanKind::Wear if source.live == 0 => CandidateReason::NoLiveData,
                PlanKind::Wear if source.erased != 0 => CandidateReason::NotSealed,
                PlanKind::Wear
                    if ceiling.saturating_sub(decision.wear) < self.state.geometry.wear_gap =>
                {
                    CandidateReason::WearGapTooSmall
                }
                _ => CandidateReason::Eligible,
            },
        };
        if decision.reason != CandidateReason::Eligible {
            return (decision, None);
        }
        if kind == PlanKind::Wear {
            decision.required_destination_wear = decision.wear + self.state.geometry.wear_gap;
            decision.latest_version_bound = self
                .state
                .mapping
                .live_pages(source.block)
                .iter()
                .map(|entry| entry.logical_version)
                .max();
        }
        let retire_after = source.state.erase_count + 1 >= self.state.geometry.erase_limit;
        // The relocation pool is not charged the protected reserve: a step
        // may spend those pages because the source-block erase restores a
        // full block of erased pages before the operation completes.
        let pool = Pool::Move {
            source: source.block,
            minimum_wear: decision.required_destination_wear,
            favor_worn: kind == PlanKind::Wear,
        };
        let available = slots.available(pool);
        decision.available_destination_pages = Some(available);
        if source.live > available {
            decision.reason = CandidateReason::DestinationCapacity;
            return (decision, None);
        }
        let returned = if retire_after {
            0
        } else {
            self.state.geometry.pages_per_block
        };
        let change = i64::from(returned) - source.erased as i64 - source.live as i64;
        decision.net_pages = Some(change);
        if kind == PlanKind::GarbageCollect
            && change <= 0
            && (foreground || !retire_after || source.live != 0)
        {
            decision.reason = CandidateReason::NoNetReclamation;
            return (decision, None);
        }
        (
            decision,
            Some(MaintenancePlan {
                kind,
                block: source.block,
                live_pages: source.live,
                destination_pages: available,
                expected_available_change: change,
                erase_retires_source: retire_after,
            }),
        )
    }
}

fn max_wear(slots: &Placement) -> u64 {
    slots
        .inventory
        .blocks
        .iter()
        .filter(|block| block.state.health == Health::Ready)
        .map(|block| block.state.erase_count)
        .max()
        .unwrap_or_default()
}
