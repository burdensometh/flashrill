use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::binary::{Decode, Encode};
use crate::{Error, Geometry, PageAddress, Result};

pub const MAX_BATCH_SECTORS: usize = 65_536;

/// Longest batch token accepted by the durable protocol.
pub const MAX_BATCH_TOKEN: usize = 64;

/// A contiguous logical run discarded by one committed batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrimRange {
    pub start: u64,
    pub sectors: u64,
    pub removed: u32,
}

impl TrimRange {
    pub(crate) fn encode(self, out: &mut Encode) {
        out.u64(self.start);
        out.u64(self.sectors);
        out.u32(self.removed);
    }

    pub(crate) fn decode(input: &mut Decode<'_>) -> Result<Self> {
        Ok(Self {
            start: input.u64()?,
            sectors: input.u64()?,
            removed: input.u32()?,
        })
    }

    pub fn span(self) -> Range<u64> {
        self.start..self.start + self.sectors
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MapEntry {
    pub lba: u64,
    pub address: PageAddress,
    pub logical_version: u64,
    pub program_id: u64,
}

impl MapEntry {
    pub(crate) fn encode(self, out: &mut Encode) {
        out.u64(self.lba);
        self.address.encode(out);
        out.u64(self.logical_version);
        out.u64(self.program_id);
    }

    pub(crate) fn decode(input: &mut Decode<'_>) -> Result<Self> {
        Ok(Self {
            lba: input.u64()?,
            address: PageAddress::decode(input)?,
            logical_version: input.u64()?,
            program_id: input.u64()?,
        })
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Mapping {
    entries: BTreeMap<u64, MapEntry>,
    locations: BTreeMap<u32, BTreeMap<u32, u64>>,
}

impl Mapping {
    pub fn entries(&self) -> impl Iterator<Item = MapEntry> + '_ {
        self.entries.values().copied()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn entry(&self, lba: u64) -> Option<MapEntry> {
        self.entries.get(&lba).copied()
    }

    pub fn contains_slot(&self, address: PageAddress) -> bool {
        self.locations
            .get(&address.block)
            .is_some_and(|pages| pages.contains_key(&address.page))
    }

    pub fn live_pages(&self, block: u32) -> Vec<MapEntry> {
        self.locations
            .get(&block)
            .into_iter()
            .flat_map(|pages| pages.values())
            .map(|lba| self.entries[lba])
            .collect()
    }

    pub fn live_count(&self, block: u32) -> usize {
        self.locations.get(&block).map_or(0, BTreeMap::len)
    }

    pub fn resolve_span(&self, span: Range<u64>) -> impl Iterator<Item = MapEntry> + '_ {
        self.entries.range(span).map(|(_, map)| *map)
    }

    pub fn trim(&mut self, span: Range<u64>, expected: u32) -> Result<()> {
        let keys: Vec<_> = self.entries.range(span).map(|(&lba, _)| lba).collect();
        if keys.len() != expected as usize {
            return Err(Error::Corrupt(
                "TRIM receipt count disagrees with mapping".into(),
            ));
        }
        for lba in keys {
            self.remove(lba);
        }
        Ok(())
    }

    pub fn apply_batch(&mut self, entries: &[MapEntry]) -> Result<()> {
        let mut lbas = BTreeSet::new();
        let mut positions = BTreeSet::new();
        for entry in entries {
            let address = entry.address;
            if !lbas.insert(entry.lba)
                || !positions.insert((address.block, address.page))
                || self.contains_slot(address)
            {
                return Err(Error::Corrupt(
                    "map batch aliases a live sector or physical slot".into(),
                ));
            }
        }
        for entry in entries {
            self.remove(entry.lba);
            self.entries.insert(entry.lba, *entry);
            self.locations
                .entry(entry.address.block)
                .or_default()
                .insert(entry.address.page, entry.lba);
        }
        Ok(())
    }

    pub fn remove(&mut self, lba: u64) {
        if let Some(old) = self.entries.remove(&lba) {
            let pages = self
                .locations
                .get_mut(&old.address.block)
                .expect("reverse mapping invariant");
            pages.remove(&old.address.page);
            if pages.is_empty() {
                self.locations.remove(&old.address.block);
            }
        }
    }
}

pub fn checked_span(geometry: Geometry, start: u64, count: u64) -> Result<Range<u64>> {
    let end = start
        .checked_add(count)
        .ok_or_else(|| Error::Invalid("logical span overflows".into()))?;
    if end > geometry.logical_sectors {
        return Err(Error::Invalid(format!(
            "LBA span [{start},{end}) exceeds {}",
            geometry.logical_sectors
        )));
    }
    Ok(start..end)
}
