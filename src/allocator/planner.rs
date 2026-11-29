use std::cmp::Reverse;
use std::collections::BTreeMap;

use crate::journal::{FreeIndex, Health, State};
use crate::media::Image;
use crate::{Error, PageAddress, Result};

use super::{Inventory, MediaDirectory};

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

pub(crate) struct Placement {
    pub inventory: Inventory,
    slots: Vec<Vec<u32>>,
    writable_by_minimum_wear: Vec<(u64, usize)>,
}

impl Placement {
    /// Builds placement information from a checkpoint free index where it is
    /// still authoritative, touching the media only for changed or unresolved
    /// blocks.
    pub fn open(
        image: &Image,
        state: &State,
        index: Option<&FreeIndex>,
        directory: &mut MediaDirectory,
    ) -> Result<Self> {
        let (inventory, slots) = Inventory::build(image, state, index, directory)?;
        Self::assemble(inventory, slots)
    }

    /// Forces a complete media scan, independent of any free index. The result
    /// is also the authoritative input when publishing a new free index.
    pub fn scan_all(image: &Image, state: &State) -> Result<(Self, Vec<Vec<crate::media::Slot>>)> {
        let (inventory, slots, media) = Inventory::scan_all(image, state)?;
        Ok((Self::assemble(inventory, slots)?, media))
    }

    fn assemble(inventory: Inventory, slots: Vec<Vec<u32>>) -> Result<Self> {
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
