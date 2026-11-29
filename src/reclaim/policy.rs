use crate::allocator::{BlockReport, Placement, Pool};
use crate::controller::Session;
use crate::journal::Health;
use crate::{Controller, Error, Result};

use super::relocate::MaintenanceReport;

/// Snapshot of every block-local input that feeds a GC eligibility gate.
///
/// A block whose fingerprint matches the cached one produced an identical
/// local decision, so the incremental index can skip reassessing it. The
/// destination-capacity gate is deliberately excluded: it depends on the
/// global placement and is recomputed cheaply on every selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct GcFingerprint {
    health: Health,
    erase_count: u64,
    epoch: u64,
    live: usize,
    stale: usize,
    torn: usize,
    erased: usize,
    pending: usize,
    held_erased: usize,
}

impl GcFingerprint {
    fn of(report: &BlockReport) -> Self {
        Self {
            health: report.state.health,
            erase_count: report.state.erase_count,
            epoch: report.state.epoch,
            live: report.live,
            stale: report.stale,
            torn: report.torn,
            erased: report.erased,
            pending: report.pending,
            held_erased: report.held_erased,
        }
    }
}

/// Cached result of the block-local portion of a GC assessment. Only blocks
/// that pass every local gate reach this form; rejected blocks are recorded
/// as a bare fingerprint and revisited only when the block changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct GcEligible {
    pub block: u32,
    pub live: usize,
    pub retire_after: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct GcEntry {
    fingerprint: GcFingerprint,
    eligible: Option<GcEligible>,
}

/// Work performed by a single incremental index refresh.
///
/// This is a per-refresh snapshot, not a cumulative counter; a maintenance
/// session exposes running totals separately. `reassessed` is the number of
/// candidate blocks actually evaluated against the local gates (every other
/// block was reused from the cache unchanged). `built_from_scratch` marks the
/// first refresh, whose one-time full-build cost is measured separately from
/// steady-state incremental maintenance.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GcIndexStats {
    /// Always 1: each snapshot describes exactly one refresh.
    pub refreshes: usize,
    /// Blocks re-evaluated against the local gates in this refresh.
    pub reassessed: usize,
    /// Blocks that pass the local gates after this refresh.
    pub eligible: usize,
    /// True only for the first refresh that populated the index.
    pub built_from_scratch: bool,
}

/// Incremental GC victim index.
///
/// It caches the block-local eligibility verdict and re-evaluates only blocks
/// whose [`GcFingerprint`] changed since the previous placement. Selection on
/// top of the cache still applies the destination-capacity and net-reclamation
/// gates against the current placement, so victims, net release and tie order
/// stay identical to a full scan.
#[derive(Clone, Debug, Default)]
pub(crate) struct GcIndex {
    entries: Vec<GcEntry>,
    pages_per_block: u32,
    /// Cumulative local evaluations, including the initial full build.
    total_evaluations: usize,
    last: GcIndexStats,
}

impl GcIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> GcIndexStats {
        self.last
    }

    /// Total local candidate evaluations since this index was created.
    pub fn total_evaluations(&self) -> usize {
        self.total_evaluations
    }

    /// Reconciles the cache with a fresh inventory, re-evaluating only the
    /// blocks whose local state changed. A change in block count (geometry is
    /// fixed in practice, but defensive) forces a complete rebuild.
    pub fn refresh(
        &mut self,
        erase_limit: u64,
        pages_per_block: u32,
        slots: &Placement,
    ) -> GcIndexStats {
        let blocks = &slots.inventory.blocks;
        let rebuilt = self.entries.len() != blocks.len();
        if rebuilt {
            self.entries.clear();
            self.entries.reserve(blocks.len());
            self.pages_per_block = pages_per_block;
        }
        let mut reassessed = 0usize;
        let mut eligible = 0usize;
        for report in blocks {
            let fingerprint = GcFingerprint::of(report);
            let slot = if rebuilt {
                None
            } else {
                self.entries.get(report.block as usize)
            };
            let entry = match slot {
                Some(cached) if cached.fingerprint == fingerprint => *cached,
                _ => {
                    reassessed += 1;
                    GcEntry {
                        fingerprint,
                        eligible: assess_gc_local(erase_limit, report),
                    }
                }
            };
            if entry.eligible.is_some() {
                eligible += 1;
            }
            if rebuilt {
                self.entries.push(entry);
            } else {
                self.entries[report.block as usize] = entry;
            }
        }
        self.total_evaluations += reassessed;
        self.last = GcIndexStats {
            refreshes: 1,
            reassessed,
            eligible,
            built_from_scratch: rebuilt,
        };
        self.last
    }

    /// Applies the global destination-capacity and net-reclamation gates to
    /// the cached local candidates, then reproduces the full-scan ordering.
    pub fn select(&self, slots: &Placement, foreground: bool) -> Option<MaintenancePlan> {
        let mut candidates: Vec<MaintenancePlan> = self
            .entries
            .iter()
            .filter_map(|entry| entry.eligible)
            .filter_map(|local| finish_gc_plan(slots, local, foreground, self.pages_per_block))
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
}

/// Evaluates the block-local GC gates. Returns the cached candidate when the
/// block could be a victim pending the global capacity check, or `None` when
/// a local reason excludes it. The reason taxonomy mirrors [`assess`].
fn assess_gc_local(erase_limit: u64, source: &BlockReport) -> Option<GcEligible> {
    let stale = source.stale + source.torn;
    let locally_rejected = match source.state.health {
        Health::Erasing(_) | Health::Retired(_) => true,
        Health::Ready if source.pending != 0 => true,
        Health::Ready => stale == 0,
    };
    if locally_rejected {
        return None;
    }
    let retire_after = source.state.erase_count + 1 >= erase_limit;
    Some(GcEligible {
        block: source.block,
        live: source.live,
        retire_after,
    })
}

/// Recomputes the global portion of a GC assessment from a cached local
/// candidate. The capacity gate, net release and resulting plan are identical
/// to what a full [`assess`] pass produces for the same placement.
fn finish_gc_plan(
    slots: &Placement,
    local: GcEligible,
    foreground: bool,
    pages_per_block: u32,
) -> Option<MaintenancePlan> {
    let pool = Pool::Move {
        source: local.block,
        minimum_wear: 0,
        favor_worn: false,
    };
    let available = slots.available(pool);
    if local.live > available {
        return None;
    }
    let report = &slots.inventory.blocks[local.block as usize];
    let returned = if local.retire_after {
        0
    } else {
        pages_per_block
    };
    let change = i64::from(returned) - report.erased as i64 - report.live as i64;
    if change <= 0 && (foreground || !local.retire_after || local.live != 0) {
        return None;
    }
    Some(MaintenancePlan {
        kind: PlanKind::GarbageCollect,
        block: local.block,
        live_pages: local.live,
        destination_pages: available,
        expected_available_change: change,
        erase_retires_source: local.retire_after,
    })
}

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

    /// Opens a writable maintenance session. The incremental victim index is
    /// built on the first GC selection and reused by every later step, so a
    /// run of consecutive maintenance re-evaluates only blocks that changed.
    pub fn maintenance(&self) -> Result<MaintenanceSession<'_>> {
        let session = self.writable()?;
        Ok(MaintenanceSession { session })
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

    /// Incremental GC selection. The index caches block-local verdicts and
    /// refreshes only changed entries; the global capacity and net-release
    /// gates run against the current placement, so the returned plan is
    /// identical to [`Session::choose_gc`] for the same committed state.
    pub fn gc_plan_incremental(
        &mut self,
        slots: &Placement,
        foreground: bool,
    ) -> (Option<MaintenancePlan>, GcIndexStats) {
        let stats = self.gc_index.refresh(
            self.state.geometry.erase_limit,
            self.state.geometry.pages_per_block,
            slots,
        );
        let plan = self.gc_index.select(slots, foreground);
        (plan, stats)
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

/// Outcome of one incremental GC selection: the optional plan and the work
/// the index performed to reach it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcSelection {
    pub plan: Option<MaintenancePlan>,
    pub index: GcIndexStats,
}

/// A writable device session that keeps the incremental GC victim index warm
/// across consecutive maintenance steps. It holds the device write lock for
/// its whole lifetime, so no other [`Controller`] operation can run while it
/// is alive. Each selection rebuilds the placement snapshot and refreshes only
/// the index entries whose block-local state changed. Locks and the program,
/// publish and erase ordering are exactly those of [`Controller::collect_step`].
pub struct MaintenanceSession<'a> {
    pub(crate) session: crate::controller::Session<'a>,
}

impl MaintenanceSession<'_> {
    /// Selects the next GC victim through the incremental index without
    /// modifying the device. The first call builds the index in full; later
    /// calls re-evaluate only changed blocks.
    pub fn plan_gc(&mut self) -> Result<GcSelection> {
        let slots = self.session.placement()?;
        let (plan, index) = self.session.gc_plan_incremental(&slots, false);
        Ok(GcSelection { plan, index })
    }

    /// Foreground variant: relaxes the no-net-reclamation gate exactly as
    /// [`Controller::plan_write`] does when host space is under pressure. The
    /// cached local index is shared with background selection.
    pub fn plan_foreground_gc(&mut self) -> Result<GcSelection> {
        let slots = self.session.placement()?;
        let (plan, index) = self.session.gc_plan_incremental(&slots, true);
        Ok(GcSelection { plan, index })
    }

    /// Full-scan oracle computed from the same committed state as
    /// [`plan_gc`](Self::plan_gc), bypassing the index. It exists so callers
    /// (and tests) can prove the incremental victim, net release and tie
    /// order match the original exhaustive strategy exactly.
    pub fn plan_gc_full_scan(&self) -> Result<Option<MaintenancePlan>> {
        let slots = self.session.placement()?;
        Ok(self.session.choose_gc(&slots, false))
    }

    /// Full-scan foreground oracle matching [`plan_foreground_gc`](Self::plan_foreground_gc).
    pub fn plan_foreground_gc_full_scan(&self) -> Result<Option<MaintenancePlan>> {
        let slots = self.session.placement()?;
        Ok(self.session.choose_gc(&slots, true))
    }

    /// Applies one GC step selected through the incremental index. Returns
    /// `None` when no viable victim remains, matching `collect_step`.
    pub fn collect_step(&mut self) -> Result<Option<MaintenanceReport>> {
        let slots = self.session.placement()?;
        let (plan, _) = self.session.gc_plan_incremental(&slots, false);
        let Some(plan) = plan else {
            return Ok(None);
        };
        self.session.execute_gc(&slots, plan).map(Some)
    }

    /// Runs up to `limit` GC steps while productive, reusing the warm index.
    /// It stops early when no victim remains and returns every report.
    pub fn collect_batch(&mut self, limit: usize) -> Result<Vec<MaintenanceReport>> {
        let mut reports = Vec::new();
        for _ in 0..limit {
            match self.collect_step()? {
                Some(report) => reports.push(report),
                None => break,
            }
        }
        Ok(reports)
    }

    /// Cumulative local candidate evaluations performed by this session,
    /// including the one-time full index build.
    pub fn candidate_evaluations(&self) -> usize {
        self.session.gc_index.total_evaluations()
    }

    /// Work performed by the most recent index refresh.
    pub fn last_index_stats(&self) -> GcIndexStats {
        self.session.gc_index.stats()
    }
}
