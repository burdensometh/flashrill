use std::collections::BTreeMap;

use crate::journal::{Health, State};
use crate::mapping::DataClass;
use crate::media::Image;
use crate::{Error, PageAddress, Result};

use super::inventory::PoolAccounting;
use super::Inventory;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Pool {
    /// Host writes of one temperature. Admission is shared, but placement
    /// prefers blocks already carrying that temperature.
    Host {
        class: DataClass,
    },
    /// Relocation (GC or wear leveling). A reclaim step may program into the
    /// protected reserve because the source-block erase that ends the step
    /// restores a full block of erased pages before the operation returns.
    Move {
        source: u32,
        minimum_wear: u64,
        favor_worn: bool,
    },
    Retire {
        source: u32,
    },
}

impl Pool {
    fn class(self) -> Option<DataClass> {
        match self {
            Pool::Host { class } => Some(class),
            _ => None,
        }
    }
}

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
            Pool::Host { .. } => true,
            Pool::Move {
                source,
                minimum_wear,
                ..
            } => item.block != source && item.state.erase_count >= minimum_wear,
            Pool::Retire { source } => item.block != source,
        }
    }

    /// Host quota for a temperature pool: placeable pages of blocks already
    /// assigned to the pool plus the shared floating blocks, minus the global
    /// protected reserve. Admission itself stays global: either class may use
    /// any page once its preferred blocks run dry, so pools never strand space.
    pub fn host_quota(&self, class: DataClass) -> usize {
        let pool = &self.inventory.pools[class as usize];
        let shared = pool.placeable_pages + self.inventory.floating_pages;
        shared.saturating_sub(self.inventory.reserve_pages)
    }

    /// Target space of a pool measured in whole-block capacity.
    pub fn target_pages(&self, class: DataClass) -> usize {
        self.inventory.pools[class as usize].target_pages
    }

    pub fn pool_accounting(&self, class: DataClass) -> PoolAccounting {
        self.inventory.pools[class as usize]
    }

    pub fn available(&self, pool: Pool) -> usize {
        match pool {
            Pool::Host { .. } => self.inventory.host_pages,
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
                let mut available = self
                    .writable_by_minimum_wear
                    .get(index)
                    .map_or(0, |(_, pages)| *pages);
                let source_block = &self.inventory.blocks[source as usize];
                if source_block.state.erase_count >= minimum_wear {
                    available -= source_block.placeable();
                }
                available
            }
        }
    }

    /// Placement preference of a ready block for a given request: lower wins.
    /// Matching-class open blocks are filled first; class-less open blocks
    /// (no live pages, e.g. torn or fully overwritten) and fresh floating
    /// blocks can be claimed without mixing live temperatures, so they come
    /// before an open block of the other class. Wear breaks ties within a
    /// tier and preserves the original wear-leveling order.
    fn tier(&self, item: &super::BlockReport, class: Option<DataClass>) -> u8 {
        match class {
            Some(class) if item.class == Some(class) => 0,
            Some(_) if item.class.is_none() && item.open() => 1,
            Some(_) if item.floating() => 2,
            Some(_) => 3,
            None => 0,
        }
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
            (self.tier(block, pool.class()), rank, block.block)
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
