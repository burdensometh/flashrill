use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

use crate::binary::{crc32c, Decode, Encode};
use crate::{Error, Geometry, PageAddress, Result};

use super::geometry::{MAX_IMAGE_BYTES, MAX_SLOTS};

/// The committed layout descriptor installed next to the image after an
/// expansion. A device that never expanded has no such file and uses the
/// uniform geometry from the image header.
pub(crate) const LAYOUT_FILE: &str = "layout.v2";
/// A draft layout written and synced before new slots are appended. Its
/// presence explains trailing image bytes while an expansion is in flight.
pub(crate) const LAYOUT_NEXT: &str = "layout.v2.next";

const MAGIC: &[u8; 8] = b"FRLAY2\0\0";
const MAX_BLOCKS: u32 = 65_536;
const MAX_LAYOUT_BYTES: usize = 8 * 1024 * 1024;

/// A physical layout that keeps the original uniform erase blocks and may
/// append blocks whose page counts differ from one another.
///
/// Slot byte offsets are fixed when the layout is built. Existing blocks keep
/// their original offsets, so upgrading never rewrites live sector bytes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Layout {
    pub blocks: u32,
    pub sector_bytes: u32,
    pub logical_sectors: u64,
    pub reserve_pages: u32,
    pub erase_limit: u64,
    pub wear_gap: u64,
    base_blocks: u32,
    base_pages: u32,
    pages: Vec<u32>,
    /// Byte offsets from the first slot (just after the 128-byte header).
    offsets: Vec<u64>,
    factory_bad: BTreeSet<u32>,
}

impl Layout {
    /// Builds the original uniform layout described by a v1 image header.
    pub fn from_geometry(geometry: Geometry, factory_bad: &BTreeSet<u32>) -> Result<Self> {
        geometry.validate()?;
        // The header carries no factory-bad table, so a descriptor synthesised
        // from a bare v1 image cannot know which original blocks were bad. It
        // keeps only the geometry bound; the checkpoint restores the reasons.
        if factory_bad.iter().any(|block| *block >= geometry.blocks) {
            return Err(Error::Invalid(
                "factory bad block is outside geometry".into(),
            ));
        }
        let pages = vec![geometry.pages_per_block; geometry.blocks as usize];
        Self::build(geometry, pages, factory_bad.clone())
    }

    fn build(base: Geometry, pages: Vec<u32>, factory_bad: BTreeSet<u32>) -> Result<Self> {
        let offsets = slot_offsets(&pages, base.sector_bytes)?;
        let result = Self {
            blocks: pages.len() as u32,
            sector_bytes: base.sector_bytes,
            logical_sectors: base.logical_sectors,
            reserve_pages: base.reserve_pages,
            erase_limit: base.erase_limit,
            wear_gap: base.wear_gap,
            base_blocks: base.blocks,
            base_pages: base.pages_per_block,
            pages,
            offsets,
            factory_bad,
        };
        result.validate_against(base)?;
        Ok(result)
    }

    pub fn base_blocks(&self) -> u32 {
        self.base_blocks
    }

    pub fn base_pages_per_block(&self) -> u32 {
        self.base_pages
    }

    pub fn pages(&self, block: u32) -> Option<u32> {
        self.pages.get(block as usize).copied()
    }

    pub fn block_pages(&self) -> &[u32] {
        &self.pages
    }

    pub fn max_pages(&self) -> u32 {
        self.pages.iter().copied().max().unwrap_or(self.base_pages)
    }

    pub fn factory_bad(&self) -> &BTreeSet<u32> {
        &self.factory_bad
    }

    pub fn slot_bytes(&self) -> u64 {
        u64::from(self.sector_bytes) + 56
    }

    pub fn slot_count(&self) -> usize {
        self.pages.iter().map(|pages| *pages as usize).sum()
    }

    pub fn total_pages(&self) -> u64 {
        self.pages.iter().map(|pages| u64::from(*pages)).sum()
    }

    pub fn supports(&self, address: PageAddress) -> bool {
        self.pages
            .get(address.block as usize)
            .is_some_and(|pages| address.page < *pages)
    }

    /// A compact view of the effective geometry. `pages_per_block` reports
    /// the largest erase block; per-block counts are available from `pages`.
    pub fn geometry(&self) -> Geometry {
        Geometry {
            blocks: self.blocks,
            pages_per_block: self.max_pages(),
            sector_bytes: self.sector_bytes,
            logical_sectors: self.logical_sectors,
            reserve_pages: self.reserve_pages,
            erase_limit: self.erase_limit,
            wear_gap: self.wear_gap,
        }
    }

    pub fn checked_span(&self, start: u64, count: u64) -> Result<Range<u64>> {
        let end = start
            .checked_add(count)
            .ok_or_else(|| Error::Invalid("logical span overflows".into()))?;
        if end > self.logical_sectors {
            return Err(Error::Invalid(format!(
                "LBA span [{start},{end}) exceeds {}",
                self.logical_sectors
            )));
        }
        Ok(start..end)
    }

    pub(crate) fn block_offset(&self, block: u32) -> Result<u64> {
        self.offsets
            .get(block as usize)
            .copied()
            .ok_or_else(|| Error::Invalid(format!("unknown block {block}")))
    }

    pub(crate) fn block_bytes(&self, block: u32) -> Result<u64> {
        let pages = self
            .pages(block)
            .ok_or_else(|| Error::Invalid(format!("unknown block {block}")))?;
        Ok(u64::from(pages) * self.slot_bytes())
    }

    /// The full image size this layout requires, including the header.
    pub fn image_bytes(&self) -> u64 {
        let slots = self.offsets.last().copied().unwrap_or(0);
        let tail = self
            .pages
            .last()
            .map_or(0, |pages| u64::from(*pages) * self.slot_bytes());
        128 + slots + tail
    }

    /// True when `other` keeps every block of `self` with the same extent.
    pub fn is_prefix_of(&self, other: &Self) -> bool {
        self.base_blocks == other.base_blocks
            && self.base_pages == other.base_pages
            && self.sector_bytes == other.sector_bytes
            && self.erase_limit == other.erase_limit
            && self.wear_gap == other.wear_gap
            && self.blocks <= other.blocks
            && self
                .pages
                .iter()
                .zip(&other.pages)
                .all(|(left, right)| left == right)
    }

    /// Produces the target layout for an expansion. The first `blocks`
    /// entries are copied byte for byte so existing slot offsets never move.
    pub fn expanded(&self, plan: &Expansion) -> Result<Self> {
        if plan.added_pages.is_empty() {
            return Err(Error::Invalid(
                "expansion must add at least one erase block".into(),
            ));
        }
        if let Some(width) = plan.sector_bytes {
            if width != self.sector_bytes {
                return Err(Error::Invalid(format!(
                    "expansion sector_bytes {width} differs from {}",
                    self.sector_bytes
                )));
            }
        }
        if plan
            .erase_limit
            .is_some_and(|limit| limit != self.erase_limit)
        {
            return Err(Error::Invalid(
                "expansion cannot change the endurance limit".into(),
            ));
        }
        if plan.wear_gap.is_some_and(|gap| gap != self.wear_gap) {
            return Err(Error::Invalid(
                "expansion cannot change the wear gap".into(),
            ));
        }
        if self.blocks as u64 + plan.added_pages.len() as u64 > u64::from(MAX_BLOCKS) {
            return Err(Error::Invalid(format!(
                "expanded layout exceeds {MAX_BLOCKS} blocks"
            )));
        }
        for pages in &plan.added_pages {
            if !(2..=4096).contains(pages) {
                return Err(Error::Invalid(format!(
                    "new block page count {pages} must be between 2 and 4096"
                )));
            }
        }
        let mut pages = self.pages.clone();
        pages.extend_from_slice(&plan.added_pages);
        let mut factory_bad = self.factory_bad.clone();
        for block in &plan.factory_bad {
            if *block < self.blocks {
                return Err(Error::Invalid(format!(
                    "factory bad block {block} is not part of the expansion"
                )));
            }
            if *block >= pages.len() as u32 {
                return Err(Error::Invalid(format!(
                    "factory bad block {block} is outside the expanded layout"
                )));
            }
            factory_bad.insert(*block);
        }
        let total = pages.iter().map(|pages| u64::from(*pages)).sum::<u64>();
        let max_pages = pages.iter().copied().max().unwrap_or(self.base_pages);
        let reserve = plan
            .reserve_pages
            .unwrap_or_else(|| self.reserve_pages.max(max_pages));
        if u64::from(reserve) < u64::from(max_pages) || u64::from(reserve) >= total {
            return Err(Error::Invalid(format!(
                "reserve_pages {reserve} must cover one block ({max_pages}) and leave host space"
            )));
        }
        let logical = plan.logical_sectors.unwrap_or(self.logical_sectors);
        if logical < self.logical_sectors {
            return Err(Error::Invalid(format!(
                "expansion cannot shrink logical_sectors from {} to {logical}",
                self.logical_sectors
            )));
        }
        if logical == 0 || logical > total - u64::from(reserve) {
            return Err(Error::Invalid(
                "expanded logical geometry exceeds space after reserve".into(),
            ));
        }
        let base = Geometry {
            blocks: self.base_blocks,
            pages_per_block: self.base_pages,
            sector_bytes: self.sector_bytes,
            logical_sectors: logical,
            reserve_pages: reserve,
            erase_limit: self.erase_limit,
            wear_gap: self.wear_gap,
        };
        Self::build(base, pages, factory_bad)
    }

    fn validate_against(&self, base: Geometry) -> Result<()> {
        if self.base_blocks != base.blocks || self.base_pages != base.pages_per_block {
            return Err(Error::Invalid(
                "layout base blocks disagree with the image header".into(),
            ));
        }
        if self.sector_bytes != base.sector_bytes
            || self.erase_limit != base.erase_limit
            || self.wear_gap != base.wear_gap
        {
            return Err(Error::Invalid(
                "layout globals disagree with the image header".into(),
            ));
        }
        if !(3..=MAX_BLOCKS).contains(&self.blocks)
            || self.blocks < self.base_blocks
            || self.pages.len() != self.blocks as usize
        {
            return Err(Error::Invalid("invalid expanded block count".into()));
        }
        if self.pages[..self.base_blocks as usize]
            .iter()
            .any(|pages| *pages != self.base_pages)
        {
            return Err(Error::Invalid(
                "layout changed the page count of an original block".into(),
            ));
        }
        if self.pages.iter().any(|pages| !(2..=4096).contains(pages)) {
            return Err(Error::Invalid(
                "layout block page count must be between 2 and 4096".into(),
            ));
        }
        let total = self.total_pages();
        if total > u64::from(MAX_SLOTS) {
            return Err(Error::Invalid(
                "expanded layout exceeds v1 media slot limits".into(),
            ));
        }
        if self.image_bytes() > MAX_IMAGE_BYTES {
            return Err(Error::Invalid(
                "expanded layout exceeds v1 media byte limits".into(),
            ));
        }
        let max_pages = u64::from(self.max_pages());
        let reserve = u64::from(self.reserve_pages);
        if reserve < max_pages || reserve >= total {
            return Err(Error::Invalid(
                "reserve_pages must cover one block and leave host space".into(),
            ));
        }
        if self.logical_sectors == 0 || self.logical_sectors > total - reserve {
            return Err(Error::Invalid(
                "expanded logical geometry exceeds space after reserve".into(),
            ));
        }
        if self.logical_sectors < base.logical_sectors {
            return Err(Error::Invalid(
                "expanded layout shrinks logical capacity".into(),
            ));
        }
        if self.factory_bad.iter().any(|block| *block >= self.blocks) {
            return Err(Error::Invalid(
                "layout factory bad block is outside the device".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn encode(&self, identity: [u8; 16]) -> Result<Vec<u8>> {
        let mut out = Encode::default();
        out.bytes(MAGIC);
        out.bytes(&identity);
        out.u32(self.base_blocks);
        out.u32(self.base_pages);
        out.u32(self.sector_bytes);
        out.u64(self.logical_sectors);
        out.u32(self.reserve_pages);
        out.u64(self.erase_limit);
        out.u64(self.wear_gap);
        out.count(self.pages.len())?;
        for (index, pages) in self.pages.iter().enumerate() {
            out.u32(*pages);
            out.u8(u8::from(self.factory_bad.contains(&(index as u32))));
        }
        let crc = crc32c(&out.0);
        out.u32(crc);
        Ok(out.0)
    }

    pub(crate) fn decode(bytes: &[u8], identity: [u8; 16], base: Geometry) -> Result<Self> {
        if !(80..=MAX_LAYOUT_BYTES).contains(&bytes.len()) {
            return Err(Error::Corrupt("layout size outside v2 bounds".into()));
        }
        let end = bytes.len() - 4;
        let crc = u32::from_le_bytes(bytes[end..].try_into().unwrap());
        if crc32c(&bytes[..end]) != crc {
            return Err(Error::Corrupt("layout CRC32C mismatch".into()));
        }
        let mut input = Decode::new(&bytes[..end], "layout");
        if input.bytes(8)? != MAGIC || input.bytes(16)? != identity {
            return Err(input.invalid("layout format or device identity mismatch"));
        }
        let base_blocks = input.u32()?;
        let base_pages = input.u32()?;
        let sector_bytes = input.u32()?;
        let logical_sectors = input.u64()?;
        let reserve_pages = input.u32()?;
        let erase_limit = input.u64()?;
        let wear_gap = input.u64()?;
        let count = input.count(MAX_BLOCKS as usize, 5)?;
        if count < base_blocks as usize || count as u32 > MAX_BLOCKS {
            return Err(input.invalid("layout block count is short of the base image"));
        }
        let mut pages = Vec::with_capacity(count);
        let mut factory_bad = BTreeSet::new();
        for index in 0..count {
            let value = input.u32()?;
            match input.u8()? {
                0 => {}
                1 => {
                    factory_bad.insert(index as u32);
                }
                _ => return Err(input.invalid("layout reserved block flag is invalid")),
            }
            pages.push(value);
        }
        input.finish()?;
        let offsets = slot_offsets(&pages, sector_bytes)?;
        let layout = Self {
            blocks: count as u32,
            sector_bytes,
            logical_sectors,
            reserve_pages,
            erase_limit,
            wear_gap,
            base_blocks,
            base_pages,
            pages,
            offsets,
            factory_bad,
        };
        layout
            .validate_against(base)
            .map_err(|error| Error::Corrupt(error.to_string()))?;
        Ok(layout)
    }

    /// Loads the committed descriptor, or synthesises the uniform v1 layout
    /// when the file does not exist.
    pub(crate) fn load(path: &Path, identity: [u8; 16], base: Geometry) -> Result<Self> {
        match read_layout(path)? {
            Some(bytes) => Self::decode(&bytes, identity, base),
            None => Self::from_geometry(base, &BTreeSet::new()),
        }
    }

    pub(crate) fn load_optional(
        path: &Path,
        identity: [u8; 16],
        base: Geometry,
    ) -> Result<Option<Self>> {
        read_layout(path)?
            .map(|bytes| Self::decode(&bytes, identity, base))
            .transpose()
    }
}

fn read_layout(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::io("read layout", path, error)),
    }
}

fn slot_offsets(pages: &[u32], sector_bytes: u32) -> Result<Vec<u64>> {
    let width = u64::from(sector_bytes) + 56;
    let mut offsets = Vec::with_capacity(pages.len());
    let mut offset = 0_u64;
    for pages in pages {
        offsets.push(offset);
        offset = offset
            .checked_add(u64::from(*pages) * width)
            .ok_or_else(|| Error::Invalid("layout byte offsets overflow".into()))?;
    }
    Ok(offsets)
}

/// Describes one expansion: added erase blocks and optional capacity targets.
///
/// New blocks are appended after the existing ones, so their pages follow the
/// existing physical extents. `factory_bad` names absolute block numbers.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Expansion {
    pub added_pages: Vec<u32>,
    pub logical_sectors: Option<u64>,
    pub reserve_pages: Option<u32>,
    pub factory_bad: BTreeSet<u32>,
    pub(super) sector_bytes: Option<u32>,
    pub(super) erase_limit: Option<u64>,
    pub(super) wear_gap: Option<u64>,
}

impl Expansion {
    pub fn new(added_pages: Vec<u32>) -> Self {
        Self {
            added_pages,
            ..Self::default()
        }
    }

    pub fn read(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let data =
            std::fs::read_to_string(path).map_err(|e| Error::io("read expansion", path, e))?;
        Self::parse(&data)
    }

    /// Accepts `add_pages = 8,6,4`, repeated `add_block = 8` lines, or a
    /// format-style `blocks = N` with `pages_per_block = P`.
    pub fn parse(data: &str) -> Result<Self> {
        let mut added = Vec::new();
        let mut blocks: Option<u32> = None;
        let mut width: Option<u32> = None;
        let mut fields = BTreeMap::new();
        for (line_number, line) in data.lines().enumerate() {
            let line = line.split('#').next().unwrap_or_default().trim();
            if line.is_empty() {
                continue;
            }
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| Error::Invalid(format!("bad expansion line {}", line_number + 1)))?;
            let key = key.trim();
            let value = value.trim();
            match key {
                "add_block" => added.push(number::<u32>(key, value)?),
                "add_pages" | "added_pages" | "new_block_pages" | "block_pages" => {
                    added.extend(list::<u32>(key, value)?);
                }
                "blocks" => {
                    if blocks.replace(number(key, value)?).is_some() {
                        return Err(Error::Invalid("repeated blocks field".into()));
                    }
                }
                "pages_per_block" => {
                    if width.replace(number(key, value)?).is_some() {
                        return Err(Error::Invalid("repeated pages_per_block field".into()));
                    }
                }
                _ => {
                    if fields.insert(key, value).is_some() {
                        return Err(Error::Invalid(format!(
                            "repeated expansion key on line {}",
                            line_number + 1
                        )));
                    }
                }
            }
        }
        match (blocks, width) {
            (Some(count), Some(width)) => {
                if !added.is_empty() {
                    return Err(Error::Invalid(
                        "combine add_pages with blocks+pages_per_block, not both".into(),
                    ));
                }
                if count == 0 {
                    return Err(Error::Invalid("blocks must be positive".into()));
                }
                added = vec![width; count as usize];
            }
            (None, Some(width)) => added.push(width),
            (Some(_), None) => {
                return Err(Error::Invalid("blocks requires pages_per_block".into()))
            }
            (None, None) => {}
        }
        if added.is_empty() {
            return Err(Error::Invalid(
                "expansion requires add_pages or add_block".into(),
            ));
        }
        let mut plan = Expansion {
            added_pages: added,
            ..Expansion::default()
        };
        if let Some(value) = fields.remove("logical_sectors") {
            plan.logical_sectors = Some(number("logical_sectors", value)?);
        }
        if let Some(value) = fields.remove("reserve_pages") {
            plan.reserve_pages = Some(number("reserve_pages", value)?);
        }
        if let Some(value) = fields.remove("sector_bytes") {
            plan.sector_bytes = Some(number("sector_bytes", value)?);
        }
        if let Some(value) = fields.remove("erase_limit") {
            plan.erase_limit = Some(number("erase_limit", value)?);
        }
        if let Some(value) = fields.remove("wear_gap") {
            plan.wear_gap = Some(number("wear_gap", value)?);
        }
        if let Some(value) = fields
            .remove("factory_bad")
            .filter(|value| !value.is_empty())
        {
            for field in value.split(',') {
                let block = number("factory_bad", field.trim())?;
                if !plan.factory_bad.insert(block) {
                    return Err(Error::Invalid(format!(
                        "duplicate factory bad block {block}"
                    )));
                }
            }
        }
        if let Some(key) = fields.keys().next() {
            return Err(Error::Invalid(format!("unknown expansion field {key}")));
        }
        Ok(plan)
    }
}

fn number<T: std::str::FromStr>(key: &str, value: &str) -> Result<T> {
    value
        .parse()
        .map_err(|_| Error::Invalid(format!("invalid {key}: {value:?}")))
}

fn list<T: std::str::FromStr>(key: &str, value: &str) -> Result<Vec<T>> {
    value
        .split(',')
        .filter(|field| !field.trim().is_empty())
        .map(|field| number(key, field.trim()))
        .collect()
}
