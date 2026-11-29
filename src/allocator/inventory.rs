use crate::journal::{BlockState, Health, State};
use crate::mapping::DataClass;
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
    /// Temperature shared by all live pages; absent for empty or mixed blocks.
    pub class: Option<DataClass>,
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

    /// A ready block with no programmed content is still floating between pools.
    pub fn floating(&self) -> bool {
        self.state.health == Health::Ready
            && self.live + self.stale + self.torn == 0
            && self.erased > 0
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

/// Capacity accounting for one temperature pool across the blocks assigned
/// to it. Floating (fully erased) blocks back both pools until first use.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PoolAccounting {
    /// Ready blocks whose live pages all carry the pool's temperature.
    pub assigned_blocks: usize,
    pub live_pages: usize,
    pub stale_pages: usize,
    pub torn_pages: usize,
    pub placeable_pages: usize,
    /// Programmed plus programmable pages of assigned blocks.
    pub target_pages: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Inventory {
    pub blocks: Vec<BlockReport>,
    pub scanned_slots: usize,
    pub live: usize,
    pub stale: usize,
    pub torn: usize,
    pub ready_pages: usize,
    pub host_pages: usize,
    pub reserve_pages: usize,
    pub held_erased: usize,
    pub floating_pages: usize,
    pub pools: [PoolAccounting; 2],
    pub scan_io: IoActivity,
}

impl Inventory {
    pub(crate) fn scan(image: &Image, state: &State) -> Result<(Self, Vec<Vec<u32>>)> {
        let geometry = state.geometry;
        let before = image.activity();
        let mut blocks = Vec::with_capacity(geometry.blocks as usize);
        let mut free_slots = Vec::with_capacity(geometry.blocks as usize);
        for (block, block_state) in state.blocks.iter().copied().enumerate() {
            let block = block as u32;
            let mut pending = state.pending_slots(block).peekable();
            let mut report = BlockReport {
                block,
                state: block_state,
                live: 0,
                stale: 0,
                torn: 0,
                erased: 0,
                pending: 0,
                held_erased: 0,
                class: None,
            };
            let mut available = Vec::new();
            for (page, slot) in image.scan_block(block)?.into_iter().enumerate() {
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
            report.class = state.mapping.block_class(block);
            blocks.push(report);
            free_slots.push(available);
        }
        let ready_pages = blocks.iter().map(BlockReport::placeable).sum::<usize>();
        let host_pages = ready_pages.saturating_sub(geometry.reserve_pages as usize);
        let floating_pages = blocks
            .iter()
            .filter(|block| block.floating())
            .map(BlockReport::placeable)
            .sum::<usize>();
        let mut pools = [PoolAccounting::default(); 2];
        for class in [DataClass::Hot, DataClass::Cold] {
            let pool = &mut pools[class as usize];
            for block in &blocks {
                if block.class != Some(class) {
                    continue;
                }
                pool.assigned_blocks += 1;
                pool.live_pages += block.live;
                pool.stale_pages += block.stale;
                pool.torn_pages += block.torn;
                pool.placeable_pages += block.placeable();
                pool.target_pages += geometry.pages_per_block as usize;
            }
        }
        let inventory = Self {
            scanned_slots: geometry.slot_count(),
            live: blocks.iter().map(|block| block.live).sum(),
            stale: blocks.iter().map(|block| block.stale).sum(),
            torn: blocks.iter().map(|block| block.torn).sum(),
            ready_pages,
            host_pages,
            reserve_pages: geometry.reserve_pages as usize,
            held_erased: blocks.iter().map(|block| block.held_erased).sum(),
            floating_pages,
            pools,
            scan_io: image.activity().since(before),
            blocks,
        };
        Ok((inventory, free_slots))
    }
}
