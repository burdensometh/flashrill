use std::{collections::BTreeSet, fmt, path::Path};

use crate::binary::{Decode, Encode};
use crate::telemetry::{parse_ranges, range_validate, LogicalRange};
use crate::{Error, Result};

pub(crate) const MAX_SLOTS: u32 = 2_000_000;
pub(crate) const MAX_IMAGE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PageAddress {
    pub block: u32,
    pub page: u32,
    pub epoch: u64,
}

impl fmt::Display for PageAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}@{}", self.block, self.page, self.epoch)
    }
}

impl PageAddress {
    pub(crate) fn encode(self, out: &mut Encode) {
        out.u32(self.block);
        out.u32(self.page);
        out.u64(self.epoch);
    }

    pub(crate) fn decode(input: &mut Decode<'_>) -> Result<Self> {
        Ok(Self {
            block: input.u32()?,
            page: input.u32()?,
            epoch: input.u64()?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Geometry {
    pub blocks: u32,
    pub pages_per_block: u32,
    pub sector_bytes: u32,
    pub logical_sectors: u64,
    pub reserve_pages: u32,
    pub erase_limit: u64,
    pub wear_gap: u64,
}

impl Geometry {
    pub fn slot_count(self) -> usize {
        (u64::from(self.blocks) * u64::from(self.pages_per_block)) as usize
    }

    pub fn supports(self, address: PageAddress) -> bool {
        address.block < self.blocks && address.page < self.pages_per_block
    }

    pub fn validate(self) -> Result<()> {
        if !(3..=65_536).contains(&self.blocks) {
            return Err(Error::Invalid("blocks must be between 3 and 65536".into()));
        }
        if !(2..=4096).contains(&self.pages_per_block) {
            return Err(Error::Invalid(
                "pages_per_block must be between 2 and 4096".into(),
            ));
        }
        if !self.sector_bytes.is_power_of_two() || !(512..=65_536).contains(&self.sector_bytes) {
            return Err(Error::Invalid(
                "sector_bytes must be a power of 2 from 512 to 65536".into(),
            ));
        }
        let total = u64::from(self.blocks) * u64::from(self.pages_per_block);
        let bytes = total * (u64::from(self.sector_bytes) + 56) + 128;
        if total > u64::from(MAX_SLOTS) || bytes > MAX_IMAGE_BYTES {
            return Err(Error::Invalid(
                "physical geometry exceeds v1 media limits".into(),
            ));
        }
        let reserve = u64::from(self.reserve_pages);
        if reserve < u64::from(self.pages_per_block) || reserve >= total {
            return Err(Error::Invalid(
                "reserve_pages must cover one block and leave host space".into(),
            ));
        }
        if self.logical_sectors == 0 || self.logical_sectors > total - reserve {
            return Err(Error::Invalid(
                "logical geometry exceeds space after reserve".into(),
            ));
        }
        if self.erase_limit == 0 || self.wear_gap == 0 {
            return Err(Error::Invalid(
                "erase_limit and wear_gap must be positive".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn encode(self, out: &mut Encode) {
        out.u32(self.blocks);
        out.u32(self.pages_per_block);
        out.u32(self.sector_bytes);
        out.u64(self.logical_sectors);
        out.u32(self.reserve_pages);
        out.u64(self.erase_limit);
        out.u64(self.wear_gap);
    }

    pub(crate) fn decode(input: &mut Decode<'_>) -> Result<Self> {
        let result = Self {
            blocks: input.u32()?,
            pages_per_block: input.u32()?,
            sector_bytes: input.u32()?,
            logical_sectors: input.u64()?,
            reserve_pages: input.u32()?,
            erase_limit: input.u64()?,
            wear_gap: input.u64()?,
        };
        result.validate().map_err(|e| input.invalid(e))?;
        Ok(result)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FormatOptions {
    pub geometry: Geometry,
    pub factory_bad: BTreeSet<u32>,
    /// Optional contiguous LBA ranges for per-range write amplification.
    pub account_ranges: Vec<LogicalRange>,
}

impl FormatOptions {
    pub fn read(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let data = std::fs::read_to_string(path).map_err(|e| Error::io("read config", path, e))?;
        Self::parse(&data)
    }

    pub fn parse(data: &str) -> Result<Self> {
        let mut fields = std::collections::BTreeMap::new();
        for (line_number, line) in data.lines().enumerate() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| Error::Invalid(format!("bad config line {}", line_number + 1)))?;
            if fields.insert(key.trim(), value.trim()).is_some() {
                return Err(Error::Invalid(format!(
                    "repeated config key on line {}",
                    line_number + 1
                )));
            }
        }
        let mut get = |key| {
            fields
                .remove(key)
                .ok_or_else(|| Error::Invalid(format!("missing config {key}")))
        };
        fn number<T: std::str::FromStr>(key: &str, value: &str) -> Result<T> {
            value
                .parse()
                .map_err(|_| Error::Invalid(format!("invalid {key}: {value:?}")))
        }

        let geometry = Geometry {
            blocks: number("blocks", get("blocks")?)?,
            pages_per_block: number("pages_per_block", get("pages_per_block")?)?,
            sector_bytes: number("sector_bytes", get("sector_bytes")?)?,
            logical_sectors: number("logical_sectors", get("logical_sectors")?)?,
            reserve_pages: number("reserve_pages", get("reserve_pages")?)?,
            erase_limit: number("erase_limit", get("erase_limit")?)?,
            wear_gap: number("wear_gap", get("wear_gap")?)?,
        };
        let mut factory_bad = BTreeSet::new();
        if let Some(value) = fields
            .remove("factory_bad")
            .filter(|value| !value.is_empty())
        {
            for field in value.split(',') {
                let block = number("factory_bad", field.trim())?;
                if !factory_bad.insert(block) {
                    return Err(Error::Invalid(format!(
                        "duplicate factory bad block {block}"
                    )));
                }
            }
        }
        let mut account_ranges = Vec::new();
        if let Some(value) = fields.remove("account_ranges") {
            if !value.is_empty() {
                account_ranges = parse_ranges(value)?;
            }
        }
        if let Some(key) = fields.keys().next() {
            return Err(Error::Invalid(format!("unknown config field {key}")));
        }
        let result = Self {
            geometry,
            factory_bad,
            account_ranges,
        };
        result.validate()?;
        Ok(result)
    }

    pub fn validate(&self) -> Result<()> {
        self.geometry.validate()?;
        if self
            .factory_bad
            .iter()
            .any(|block| *block >= self.geometry.blocks)
        {
            return Err(Error::Invalid(
                "factory bad block is outside geometry".into(),
            ));
        }
        let good = (self.geometry.blocks as usize - self.factory_bad.len())
            * self.geometry.pages_per_block as usize;
        if (good as u64) < self.geometry.logical_sectors + u64::from(self.geometry.reserve_pages) {
            return Err(Error::Invalid(
                "factory bad blocks leave too few programmable pages".into(),
            ));
        }
        if !self.account_ranges.is_empty() {
            range_validate(&self.account_ranges, self.geometry)?;
        }
        Ok(())
    }
}
