use std::cmp::Reverse;
use std::collections::BTreeMap;

use crate::journal::{Health, State};
use crate::media::Image;
use crate::reclaim::MaintenancePlan;
use crate::{Error, PageAddress, Result};

use super::Inventory;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Pool {
    Host,
    Move {
        source: u32,
        minimum_wear: u64,
        favor_worn: bool,
    },
    Retire {
        source: u32,
    },
}

#[derive(Clone)]
pub(crate) struct Placement {
    pub inventory: Inventory,
    slots: Vec<Vec<u32>>,
    writable_by_minimum_wear: Vec<(u64, usize)>,
}

impl Placement {
    pub fn reconcile(image: &Image, state: &State) -> Result<Self> {
        let (inventory, slots) = Inventory::scan(image, state)?;
        let mut free_by_wear: BTreeMap<u64, usize> = BTreeMap::new();
        for block in &inventory.blocks {
            if block.placeable() != 0 {
                *free_by_wear.entry(block.state.erase_count).or_default() += block.placeable();
            }
        }
        let mut suffix = 0;
        let mut writable_by_minimum_wear: Vec<_> = free_by_wear
            .into_iter()
            .rev()
            .map(|(wear, pages)| {
                suffix += pages;
                (wear, suffix)
            })
            .collect();
        writable_by_minimum_wear.reverse();
        Ok(Self {
            inventory,
            slots,
            writable_by_minimum_wear,
        })
    }

    fn qualifies(&self, pool: Pool, block: usize) -> bool {
        let item = &self.inventory.blocks[block];
        if item.state.health != Health::Ready {
            return false;
        }
        match pool {
            Pool::Host => true,
            Pool::Move {
                source,
                minimum_wear,
                ..
            } => item.block != source && item.state.erase_count >= minimum_wear,
            Pool::Retire { source } => item.block != source,
        }
    }

    pub fn available(&self, pool: Pool) -> usize {
        match pool {
            Pool::Host => self.inventory.host_pages,
            Pool::Retire { source } => {
                let excluding =
                    self.inventory.ready_pages - self.inventory.blocks[source as usize].placeable();
                excluding.saturating_sub(self.inventory.reserve_pages)
            }
            Pool::Move {
                source,
                minimum_wear,
                ..
            } => {
                let index = self
                    .writable_by_minimum_wear
                    .partition_point(|(wear, _)| *wear < minimum_wear);
                let available = self
                    .writable_by_minimum_wear
                    .get(index)
                    .map_or(0, |(_, pages)| *pages);
                let source = &self.inventory.blocks[source as usize];
                if source.state.erase_count >= minimum_wear {
                    available - source.placeable()
                } else {
                    available
                }
            }
        }
    }

    /// Projects the placement that would remain after a confirmed GC step:
    /// the source block is erased (or retired at the wear limit) and its live
    /// pages occupy destination slots. No media is touched; this is the
    /// arithmetic used by admission planning to chain budgeted steps.
    pub fn project_after(&self, plan: &MaintenancePlan) -> Self {
        let mut next = self.clone();
        let pages_per_block = next.inventory.blocks.first().map_or(0, |block| {
            block.erased + block.live + block.stale + block.torn
        });
        let source = plan.block as usize;

        // Move live pages into the same destination blocks real reservation
        // prefers, consuming that many erased destination slots.
        let pool = Pool::Move {
            source: plan.block,
            minimum_wear: 0,
            favor_worn: false,
        };
        let mut remaining = plan.live_pages;
        let mut order: Vec<usize> = (0..next.inventory.blocks.len())
            .filter(|&block| next.qualifies(pool, block) && next.blocks_placeable(block) != 0)
            .collect();
        order.sort_by_key(|&block| {
            let rank = next.inventory.blocks[block].state.erase_count;
            (
                std::cmp::Reverse(next.inventory.blocks[block].open()),
                rank,
                next.inventory.blocks[block].block,
            )
        });
        for block in order {
            if remaining == 0 {
                break;
            }
            let take = remaining.min(next.slots[block].len());
            if take == 0 {
                continue;
            }
            next.slots[block].drain(..take);
            next.inventory.blocks[block].erased =
                next.inventory.blocks[block].erased.saturating_sub(take);
            next.inventory.blocks[block].live += take;
            remaining -= take;
        }

        // The vacated source block is fully reclaimed. A wear-limited erase
        // retires it; otherwise the block returns as a fresh erased block at
        // the next erase epoch, mirroring the durable erase transition.
        let src = &mut next.inventory.blocks[source];
        src.live = 0;
        src.stale = 0;
        src.torn = 0;
        src.pending = 0;
        src.held_erased = 0;
        if plan.erase_retires_source {
            src.erased = 0;
            next.slots[source].clear();
        } else {
            src.state.erase_count = src.state.erase_count.saturating_add(1);
            src.state.epoch = src.state.erase_count;
            src.erased = pages_per_block;
            next.slots[source] = (0..pages_per_block as u32).collect();
        }
        next.inventory.reaggregate();
        next.rebuild_wear_index();
        next
    }

    fn blocks_placeable(&self, block: usize) -> usize {
        self.inventory.blocks[block].placeable()
    }

    fn rebuild_wear_index(&mut self) {
        let mut free_by_wear: BTreeMap<u64, usize> = BTreeMap::new();
        for block in &self.inventory.blocks {
            if block.placeable() != 0 {
                *free_by_wear.entry(block.state.erase_count).or_default() += block.placeable();
            }
        }
        let mut suffix = 0;
        self.writable_by_minimum_wear = free_by_wear
            .into_iter()
            .rev()
            .map(|(wear, pages)| {
                suffix += pages;
                (wear, suffix)
            })
            .collect();
        self.writable_by_minimum_wear.reverse();
    }

    pub fn reserve(&self, count: usize, pool: Pool) -> Result<Vec<PageAddress>> {
        let available = self.available(pool);
        if available < count {
            return Err(Error::NoSpace {
                requested: count,
                available,
                reserve: self.inventory.reserve_pages,
            });
        }
        let mut candidates: Vec<_> = self
            .inventory
            .blocks
            .iter()
            .filter(|block| self.qualifies(pool, block.block as usize) && block.placeable() != 0)
            .collect();
        candidates.sort_by_key(|block| {
            let favor_worn = matches!(
                pool,
                Pool::Move {
                    favor_worn: true,
                    ..
                }
            );
            let rank = if favor_worn {
                u64::MAX - block.state.erase_count
            } else {
                block.state.erase_count
            };
            (Reverse(block.open()), rank, block.block)
        });
        Ok(candidates
            .into_iter()
            .flat_map(|block| {
                self.slots[block.block as usize]
                    .iter()
                    .map(|&page| PageAddress {
                        block: block.block,
                        page,
                        epoch: block.state.epoch,
                    })
            })
            .take(count)
            .collect())
    }
}
