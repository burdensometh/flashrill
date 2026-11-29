use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::ops::Range;

use crate::binary::{Decode, Encode};
use crate::{Error, Geometry, PageAddress, Result};

pub const MAX_BATCH_SECTORS: usize = 65_536;

/// Host-declared temperature of a logical sector.
///
/// Hot sectors are overwritten often and cold sectors are long lived. The
/// class travels with the mapping entry, so overwrites can change it and
/// relocation, reopening and physical erasure preserve the last assignment.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub enum DataClass {
    Hot,
    Cold,
}

impl DataClass {
    pub fn name(self) -> &'static str {
        match self {
            Self::Hot => "hot",
            Self::Cold => "cold",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "hot" => Ok(Self::Hot),
            "cold" => Ok(Self::Cold),
            other => Err(Error::Invalid(format!(
                "unknown data class {other:?}; expected hot or cold"
            ))),
        }
    }

    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Hot => 0,
            Self::Cold => 1,
        }
    }

    pub(crate) fn from_code(code: u8) -> Result<Self> {
        match code {
            0 => Ok(Self::Hot),
            1 => Ok(Self::Cold),
            _ => Err(Error::Corrupt(format!("unknown data class code {code}"))),
        }
    }
}

impl fmt::Display for DataClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MapEntry {
    pub lba: u64,
    pub address: PageAddress,
    pub logical_version: u64,
    pub program_id: u64,
    pub class: DataClass,
}

impl MapEntry {
    pub(crate) fn encode(self, out: &mut Encode) {
        out.u64(self.lba);
        self.address.encode(out);
        out.u64(self.logical_version);
        out.u64(self.program_id);
        out.u8(self.class.code());
    }

    /// Decodes a mapping receipt. Receipts written before classes existed
    /// carry no trailing class byte; their sectors are treated as hot.
    pub(crate) fn decode(input: &mut Decode<'_>) -> Result<Self> {
        Self::decode_inner(input, true)
    }

    /// `with_class=false` reads a legacy receipt without a class byte.
    pub(crate) fn decode_legacy(input: &mut Decode<'_>) -> Result<Self> {
        Self::decode_inner(input, false)
    }

    fn decode_inner(input: &mut Decode<'_>, with_class: bool) -> Result<Self> {
        let lba = input.u64()?;
        let address = PageAddress::decode(input)?;
        let logical_version = input.u64()?;
        let program_id = input.u64()?;
        let class = if with_class {
            DataClass::from_code(input.u8()?)?
        } else {
            DataClass::Hot
        };
        Ok(Self {
            lba,
            address,
            logical_version,
            program_id,
            class,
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

    /// The single temperature shared by every live page of a block.
    /// Empty blocks belong to no pool and mixed blocks to neither pool.
    pub fn block_class(&self, block: u32) -> Option<DataClass> {
        let mut class = None;
        for entry in self.live_pages(block) {
            match class {
                None => class = Some(entry.class),
                Some(first) if first == entry.class => {}
                Some(_) => return None,
            }
        }
        class
    }

    pub fn live_count_by_class(&self, class: DataClass) -> usize {
        self.entries
            .values()
            .filter(|entry| entry.class == class)
            .count()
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

    fn remove(&mut self, lba: u64) {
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
