use std::collections::{BTreeMap, BTreeSet};

use crate::journal::{BlockState, FreeIndex, Health, IndexSlot, State};
use crate::media::{Image, IoActivity, Slot};
use crate::Result;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockReport {
    pub block: u32,
    pub state: BlockState,
    pub live: usize,
    pub stale: usize,
    pub torn: usize,
    pub erased: usize,
    pub pending: usize,
    pub held_erased: usize,
}

impl BlockReport {
    pub fn placeable(&self) -> usize {
        if self.state.health == Health::Ready {
            self.erased - self.held_erased
        } else {
            0
        }
    }

    pub fn open(&self) -> bool {
        self.placeable() != 0
            && self.live + self.stale + self.torn > 0
            && self.state.health == Health::Ready
    }

    pub fn role(&self) -> &'static str {
        match self.state.health {
            Health::Erasing(_) => "erasing",
            Health::Retired(_) => "retired",
            Health::Ready if self.erased == 0 => "sealed",
            Health::Ready if self.open() => "open",
            Health::Ready if self.pending != 0 => "reserved",
            Health::Ready => "erased",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Inventory {
    pub blocks: Vec<BlockReport>,
    /// Slots whose state was actually read from the media during this build.
    pub scanned_slots: usize,
    pub live: usize,
    pub stale: usize,
    pub torn: usize,
    pub ready_pages: usize,
    pub host_pages: usize,
    pub reserve_pages: usize,
    pub held_erased: usize,
    pub scan_io: IoActivity,
    /// Whether every block was verified against the media, so the report is
    /// independent of any checkpoint free index.
    pub complete: bool,
}

/// Per-session view of the media.
///
/// Blocks read from the media during recovery or an earlier allocation are
/// cached so subsequent placements within the same session never re-read
/// them. Blocks absent from the cache are served from the checkpoint free
/// index when it still matches the block's erase epoch and the block has no
/// unresolved physical action.
#[derive(Debug, Default)]
pub(crate) struct MediaDirectory {
    /// Slot classes verified from the media this session, keyed by block and
    /// tagged with the erase epoch captured at read time. An erase bumps the
    /// epoch, so a stale cache entry is never reused after the block changes.
    observed: BTreeMap<u32, (u64, Vec<SlotClass>)>,
    /// Blocks carrying unfinished programs or erases, or otherwise known to
    /// have diverged from the index. They are verified before every use.
    tainted: BTreeSet<u32>,
    /// Total slots read from the media since the session opened.
    media_slots_read: usize,
}

impl MediaDirectory {
    /// Marks a block whose index row may predate a journal change, so it is
    /// verified against the media before any slot is allocated from it.
    pub fn note_block(&mut self, block: u32) {
        self.tainted.insert(block);
    }

    /// Marks every block that hosts work a checkpoint could not describe.
    /// Such blocks are always verified against the media before allocation,
    /// so an unconfirmed program slot or a half-finished erase can never be
    /// mistaken for a free page.
    pub fn note_reconciliation(&mut self, state: &State) {
        for (block, block_state) in state.blocks.iter().enumerate() {
            if matches!(block_state.health, Health::Erasing(_)) {
                self.tainted.insert(block as u32);
            }
        }
        for block in state
            .programs
            .values()
            .map(|pending| pending.program.incoming.address.block)
        {
            self.tainted.insert(block);
        }
    }

    /// Cumulative media slot reads since the session opened.
    pub fn media_slots_read(&self) -> usize {
        self.media_slots_read
    }

    /// Drops every cached media view. Called after a checkpoint publishes a
    /// fresh free index describing the now-current media, so the next
    /// placement cannot reuse classifications captured before it.
    pub fn reset_for_checkpoint(&mut self) {
        self.observed.clear();
        self.tainted.clear();
        self.media_slots_read = 0;
    }

    /// Returns the slot classes for a block, reading the media only when the
    /// checkpoint index cannot be trusted for it.
    fn classes_for(
        &mut self,
        block: u32,
        state: BlockState,
        index: Option<&FreeIndex>,
        image: &Image,
    ) -> Result<Vec<SlotClass>> {
        // A taint (unresolved action or a program since the last verification)
        // overrides both the cache and the index: the media is the truth.
        if self.tainted.contains(&block) {
            self.observed.remove(&block);
        } else if let Some((epoch, cached)) = self.observed.get(&block) {
            if *epoch == state.epoch {
                return Ok(cached.clone());
            }
            // The block was erased after this entry was captured; the cached
            // classifications no longer describe its slots.
            self.observed.remove(&block);
        } else if let Some(free_index) = index {
            if state.epoch == free_index.epochs[block as usize] {
                return Ok(free_index.blocks[block as usize]
                    .iter()
                    .map(|slot| match slot {
                        IndexSlot::Erased => SlotClass::Erased,
                        IndexSlot::Programmed => SlotClass::Programmed,
                        IndexSlot::Torn => SlotClass::Torn,
                    })
                    .collect());
            }
        }
        let slots = image.scan_block(block)?;
        self.media_slots_read += slots.len();
        let classes = slots.iter().map(SlotClass::from_media).collect::<Vec<_>>();
        self.observed.insert(block, (state.epoch, classes.clone()));
        self.tainted.remove(&block);
        Ok(classes)
    }
}

/// Class of a physical slot as needed for capacity accounting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SlotClass {
    Erased,
    Programmed,
    Torn,
}

impl SlotClass {
    fn from_media(slot: &Slot) -> Self {
        match slot {
            Slot::Erased => Self::Erased,
            Slot::Programmed(_) => Self::Programmed,
            Slot::Torn => Self::Torn,
        }
    }
}

impl Inventory {
    /// Builds the inventory, reading only the blocks that cannot be served
    /// from a still-valid checkpoint free index.
    pub(crate) fn build(
        image: &Image,
        state: &State,
        index: Option<&FreeIndex>,
        directory: &mut MediaDirectory,
    ) -> Result<(Self, Vec<Vec<u32>>)> {
        let geometry = state.geometry;
        let before = image.activity();
        let mut blocks = Vec::with_capacity(geometry.blocks as usize);
        let mut free_slots = Vec::with_capacity(geometry.blocks as usize);
        let mut scanned_slots = 0;
        let mut index_served = 0usize;

        for (block_id, block_state) in state.blocks.iter().copied().enumerate() {
            let block = block_id as u32;
            let mut pending = state.pending_slots(block).peekable();
            let read_now = directory.media_slots_read();
            let classes = directory.classes_for(block, block_state, index, image)?;
            if directory.media_slots_read() != read_now {
                scanned_slots += classes.len();
            } else if !directory.observed.contains_key(&block) {
                index_served += 1;
            }

            let mut report = BlockReport {
                block,
                state: block_state,
                live: 0,
                stale: 0,
                torn: 0,
                erased: 0,
                pending: 0,
                held_erased: 0,
            };
            let mut available = Vec::new();
            for (page, class) in classes.into_iter().enumerate() {
                let page = page as u32;
                let held = pending.next_if(|candidate| *candidate == page).is_some();
                report.pending += usize::from(held);
                let ppa = state.ready_ppa(block, page);
                if state.mapping.contains_slot(ppa) {
                    report.live += 1;
                    continue;
                }
                match class {
                    SlotClass::Erased => {
                        report.erased += 1;
                        if held {
                            report.held_erased += 1;
                        } else if block_state.health == Health::Ready {
                            available.push(page);
                        }
                    }
                    SlotClass::Programmed => report.stale += 1,
                    SlotClass::Torn => report.torn += 1,
                }
            }
            blocks.push(report);
            free_slots.push(available);
        }

        let ready_pages = blocks.iter().map(BlockReport::placeable).sum::<usize>();
        let host_pages = ready_pages.saturating_sub(geometry.reserve_pages as usize);
        // A report is complete only when every block was media-verified, either
        // in this build or in an earlier build of the same session.
        let complete = index_served == 0;
        let inventory = Self {
            scanned_slots,
            live: blocks.iter().map(|block| block.live).sum(),
            stale: blocks.iter().map(|block| block.stale).sum(),
            torn: blocks.iter().map(|block| block.torn).sum(),
            ready_pages,
            host_pages,
            reserve_pages: geometry.reserve_pages as usize,
            held_erased: blocks.iter().map(|block| block.held_erased).sum(),
            scan_io: image.activity().since(before),
            blocks,
            complete,
        };
        Ok((inventory, free_slots))
    }

    /// Reads every block from the media. Used when a checkpoint free index is
    /// written, so the index always captures the verified slot inventory.
    pub(crate) fn scan_all(
        image: &Image,
        state: &State,
    ) -> Result<(Self, Vec<Vec<u32>>, Vec<Vec<Slot>>)> {
        let geometry = state.geometry;
        let before = image.activity();
        let mut blocks = Vec::with_capacity(geometry.blocks as usize);
        let mut free_slots = Vec::with_capacity(geometry.blocks as usize);
        let mut media = Vec::with_capacity(geometry.blocks as usize);

        for (block_id, block_state) in state.blocks.iter().copied().enumerate() {
            let block = block_id as u32;
            let mut pending = state.pending_slots(block).peekable();
            let slots = image.scan_block(block)?;
            let mut report = BlockReport {
                block,
                state: block_state,
                live: 0,
                stale: 0,
                torn: 0,
                erased: 0,
                pending: 0,
                held_erased: 0,
            };
            let mut available = Vec::new();
            for (page, slot) in slots.iter().enumerate() {
                let page = page as u32;
                let held = pending.next_if(|candidate| *candidate == page).is_some();
                report.pending += usize::from(held);
                let ppa = state.ready_ppa(block, page);
                if state.mapping.contains_slot(ppa) {
                    report.live += 1;
                    continue;
                }
                match slot {
                    Slot::Erased => {
                        report.erased += 1;
                        if held {
                            report.held_erased += 1;
                        } else if block_state.health == Health::Ready {
                            available.push(page);
                        }
                    }
                    Slot::Programmed(_) => report.stale += 1,
                    Slot::Torn => report.torn += 1,
                }
            }
            blocks.push(report);
            free_slots.push(available);
            media.push(slots);
        }

        let ready_pages = blocks.iter().map(BlockReport::placeable).sum::<usize>();
        let host_pages = ready_pages.saturating_sub(geometry.reserve_pages as usize);
        let scanned_slots = geometry.slot_count();
        let inventory = Self {
            scanned_slots,
            live: blocks.iter().map(|block| block.live).sum(),
            stale: blocks.iter().map(|block| block.stale).sum(),
            torn: blocks.iter().map(|block| block.torn).sum(),
            ready_pages,
            host_pages,
            reserve_pages: geometry.reserve_pages as usize,
            held_erased: blocks.iter().map(|block| block.held_erased).sum(),
            scan_io: image.activity().since(before),
            blocks,
            complete: true,
        };
        Ok((inventory, free_slots, media))
    }
}
