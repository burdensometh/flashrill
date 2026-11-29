//! Explicit maintenance budgets that bound the physical work a foreground
//! host write is allowed to perform before it publishes any mapping.
//!
//! The upper layer only accepts hard caps: the caller states the largest
//! number of live pages it will permit relocation to move and the largest
//! number of whole blocks whose erase it will permit. A zero cap forbids
//! that kind of work outright; the write may still consume pages that are
//! already erased and host-available.

/// Hard upper bounds on the maintenance a single host write may drive.
///
/// The caps constrain *actual* physical actions, not merely estimates: a
/// relocation step is only started when both its live-page count and its
/// single erase fit inside the remaining budget. Use
/// [`MaintenanceBudget::unlimited`] for the legacy foreground behavior and
/// [`MaintenanceBudget::foreground_off`] for a write that may never reclaim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MaintenanceBudget {
    /// Maximum live pages relocation may program during this write.
    pub max_moved_pages: usize,
    /// Maximum source blocks that may be erased during this write.
    pub max_erased_blocks: usize,
}

impl MaintenanceBudget {
    /// A budget that permits any amount of foreground maintenance.
    pub const fn unlimited() -> Self {
        Self {
            max_moved_pages: usize::MAX,
            max_erased_blocks: usize::MAX,
        }
    }

    /// A zero budget: existing erased pages are usable, but no GC may run.
    pub const fn foreground_off() -> Self {
        Self {
            max_moved_pages: 0,
            max_erased_blocks: 0,
        }
    }

    /// The legacy foreground contract: at most one productive GC step, with
    /// that single step allowed to relocate however many live pages it has.
    pub const fn legacy_single_step() -> Self {
        Self {
            max_moved_pages: usize::MAX,
            max_erased_blocks: 1,
        }
    }

    /// Builds an explicit budget from caller-supplied caps.
    pub const fn new(max_moved_pages: usize, max_erased_blocks: usize) -> Self {
        Self {
            max_moved_pages,
            max_erased_blocks,
        }
    }

    /// True when no maintenance action of either kind is permitted.
    pub const fn is_zero(&self) -> bool {
        self.max_moved_pages == 0 && self.max_erased_blocks == 0
    }

    /// True when a planned step that moves `moves` pages and erases one
    /// block fits inside the remaining budget.
    pub(crate) const fn allows_step(self, moves: usize, erases: usize) -> bool {
        moves <= self.max_moved_pages && erases <= self.max_erased_blocks
    }

    /// Deducts a consumed step, saturating at zero.
    pub(crate) fn consume(&mut self, moves: usize, erases: usize) {
        self.max_moved_pages = self.max_moved_pages.saturating_sub(moves);
        self.max_erased_blocks = self.max_erased_blocks.saturating_sub(erases);
    }
}

impl Default for MaintenanceBudget {
    /// Defaults to the legacy unbounded foreground behavior.
    fn default() -> Self {
        Self::unlimited()
    }
}
