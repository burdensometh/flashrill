use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use crate::binary::{Decode, Encode};
use crate::{Error, Geometry, PageAddress, Result};

pub const MAX_BATCH_SECTORS: usize = 65_536;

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

/// Version storage of a run. Host programs make the logical version equal
/// to the per-sector program id, so the sequence needs no bytes of its own.
/// Relocations preserve arbitrary prior versions and carry them explicitly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RunVersions {
    Implicit,
    Explicit(Vec<u64>),
}

impl RunVersions {
    pub(crate) fn explicit(values: &[u64]) -> Self {
        debug_assert!(!values.is_empty());
        Self::Explicit(values.to_vec())
    }

    fn at(&self, index: usize, program_id: u64) -> u64 {
        match self {
            Self::Implicit => program_id,
            Self::Explicit(values) => values[index],
        }
    }

    fn slice(&self, start: usize, length: usize) -> Self {
        match self {
            Self::Implicit => Self::Implicit,
            Self::Explicit(values) => Self::Explicit(values[start..start + length].to_vec()),
        }
    }
}

/// A contiguous logical run whose sectors occupy consecutive pages of one
/// physical block. Program ids form an arithmetic progression. The logical
/// versions are either derived from those ids or stored per sector.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MapRun {
    pub start_lba: u64,
    pub length: u64,
    pub first_block: u32,
    pub first_page: u32,
    pub epoch: u64,
    pub first_program_id: u64,
    pub program_step: u32,
    pub versions: RunVersions,
}

impl MapRun {
    pub fn end_lba(&self) -> u64 {
        self.start_lba + self.length
    }

    pub fn contains(&self, lba: u64) -> bool {
        lba >= self.start_lba && lba < self.end_lba()
    }

    fn offset_of(&self, lba: u64) -> u64 {
        lba - self.start_lba
    }

    fn program_at(&self, offset: u64) -> u64 {
        self.first_program_id + offset * u64::from(self.program_step)
    }

    fn version_at(&self, offset: u64) -> u64 {
        self.versions
            .at(offset as usize, self.program_at(offset))
    }

    fn page_at(&self, offset: u64) -> u32 {
        self.first_page + offset as u32
    }

    pub(crate) fn entry_at(&self, lba: u64) -> MapEntry {
        let offset = self.offset_of(lba);
        MapEntry {
            lba,
            address: PageAddress {
                block: self.first_block,
                page: self.page_at(offset),
                epoch: self.epoch,
            },
            logical_version: self.version_at(offset),
            program_id: self.program_at(offset),
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = MapEntry> + '_ {
        (self.start_lba..self.end_lba()).map(|lba| self.entry_at(lba))
    }

    /// Two adjacent runs merge when they remain one logical/physical run
    /// with a single program-id progression and one version interpretation.
    /// A single-sector run has no observable stride of its own, so it adopts
    /// the neighbor's progression when the ids stay arithmetic.
    fn joins(&self, next: &MapRun) -> bool {
        if self.end_lba() != next.start_lba
            || self.epoch != next.epoch
            || self.first_block != next.first_block
            || self.page_at(self.length - 1) + 1 != next.first_page
            || !matches!(
                (&self.versions, &next.versions),
                (RunVersions::Implicit, RunVersions::Implicit)
                    | (RunVersions::Explicit(_), RunVersions::Explicit(_))
            )
        {
            return false;
        }
        match (self.length == 1, next.length == 1) {
            (false, false) => {
                self.program_step == next.program_step
                    && self.program_at(self.length - 1) + u64::from(self.program_step)
                        == next.first_program_id
            }
            (false, true) => {
                self.program_at(self.length - 1) + u64::from(self.program_step)
                    == next.first_program_id
            }
            (true, false) => {
                self.first_program_id + u64::from(next.program_step) == next.first_program_id
            }
            (true, true) => {
                next.first_program_id > self.first_program_id
                    && next.first_program_id - self.first_program_id <= u64::from(u32::MAX)
            }
        }
    }

    fn merged_step(&self, next: &MapRun) -> u32 {
        match (self.length == 1, next.length == 1) {
            (false, _) => self.program_step,
            (true, false) => next.program_step,
            (true, true) => (next.first_program_id - self.first_program_id) as u32,
        }
    }

    fn merge(&self, next: &MapRun) -> MapRun {
        debug_assert!(self.joins(next));
        let versions = match (&self.versions, &next.versions) {
            (RunVersions::Implicit, RunVersions::Implicit) => RunVersions::Implicit,
            (RunVersions::Explicit(left), RunVersions::Explicit(right)) => {
                let mut values = Vec::with_capacity(left.len() + right.len());
                values.extend_from_slice(left);
                values.extend_from_slice(right);
                RunVersions::Explicit(values)
            }
            _ => unreachable!("checked version mode"),
        };
        MapRun {
            start_lba: self.start_lba,
            length: self.length + next.length,
            first_block: self.first_block,
            first_page: self.first_page,
            epoch: self.epoch,
            first_program_id: self.first_program_id,
            program_step: self.merged_step(next),
            versions,
        }
    }
}

/// Builds a run from a contiguous slice of mapping receipts belonging to one
/// commit. Returns `None` when the receipts do not describe a single run.
pub(crate) fn run_from_entries(entries: &[MapEntry]) -> Option<MapRun> {
    let first = *entries.first()?;
    let length = entries.len() as u64;
    let mut step: Option<u32> = None;
    let mut explicit = None;
    for (index, entry) in entries.iter().enumerate() {
        let offset = index as u64;
        if entry.lba != first.lba + offset
            || entry.address.block != first.address.block
            || entry.address.epoch != first.address.epoch
            || entry.address.page != first.address.page + offset as u32
        {
            return None;
        }
        if index > 0 {
            let delta = entry.program_id - entries[index - 1].program_id;
            if delta == 0 || delta > u64::from(u32::MAX) {
                return None;
            }
            if *step.get_or_insert(delta as u32) != delta as u32 {
                return None;
            }
        }
        match explicit {
            None => {
                explicit = Some(entry.logical_version != entry.program_id);
            }
            Some(true) => {}
            Some(false) if entry.logical_version != entry.program_id => return None,
            Some(false) => {}
        }
    }
    let versions = if explicit == Some(true) {
        RunVersions::explicit(&entries.iter().map(|entry| entry.logical_version).collect::<Vec<_>>())
    } else {
        RunVersions::Implicit
    };
    Some(MapRun {
        start_lba: first.lba,
        length,
        first_block: first.address.block,
        first_page: first.address.page,
        epoch: first.address.epoch,
        first_program_id: first.program_id,
        program_step: step.unwrap_or(1),
        versions,
    })
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Mapping {
    runs: BTreeMap<u64, MapRun>,
    locations: BTreeMap<u32, BTreeMap<u32, u64>>,
}

impl Mapping {
    pub fn entries(&self) -> impl Iterator<Item = MapEntry> + '_ {
        self.runs.values().flat_map(MapRun::entries)
    }

    /// Number of mapped logical sectors.
    pub fn len(&self) -> usize {
        self.runs.values().map(|run| run.length as usize).sum()
    }

    fn run_for(&self, lba: u64) -> Option<&MapRun> {
        self.runs
            .range(..=lba)
            .next_back()
            .map(|(_, run)| run)
            .filter(|run| run.contains(lba))
    }

    pub fn entry(&self, lba: u64) -> Option<MapEntry> {
        self.run_for(lba).map(|run| run.entry_at(lba))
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
            .map(|&lba| self.entry(lba).expect("reverse mapping invariant"))
            .collect()
    }

    pub fn live_count(&self, block: u32) -> usize {
        self.locations.get(&block).map_or(0, BTreeMap::len)
    }

    pub fn resolve_span(&self, span: Range<u64>) -> impl Iterator<Item = MapEntry> + '_ {
        self.runs
            .range(..span.end)
            .map(|(_, run)| run)
            .filter(move |run| run.end_lba() > span.start)
            .flat_map(move |run| {
                let start = run.start_lba.max(span.start);
                let end = run.end_lba().min(span.end);
                (start..end).map(|lba| run.entry_at(lba))
            })
    }

    pub(crate) fn runs(&self) -> impl Iterator<Item = &MapRun> + '_ {
        self.runs.values()
    }

    /// Installs runs decoded from a v2 checkpoint. Encoded runs are disjoint
    /// by contract; any overlap with each other or an existing mapping is
    /// durable corruption.
    pub(crate) fn apply_runs(&mut self, runs: Vec<MapRun>) -> Result<()> {
        let mut seen_lbas = BTreeSet::new();
        let mut positions = BTreeSet::new();
        for run in &runs {
            for offset in 0..run.length {
                let lba = run.start_lba + offset;
                let address = PageAddress {
                    block: run.first_block,
                    page: run.page_at(offset),
                    epoch: run.epoch,
                };
                if !seen_lbas.insert(lba)
                    || !positions.insert((address.block, address.page))
                    || self.entry(lba).is_some()
                    || self.contains_slot(address)
                {
                    return Err(Error::Corrupt(
                        "checkpoint runs overlap logical sectors or physical slots".into(),
                    ));
                }
            }
        }
        for run in runs {
            self.index_run(&run);
            if self.runs.insert(run.start_lba, run).is_some() {
                return Err(Error::Corrupt("overlapping checkpoint mapping runs".into()));
            }
        }
        Ok(())
    }

    pub fn trim(&mut self, span: Range<u64>, expected: u32) -> Result<()> {
        let present = self.resolve_span(span.clone()).count();
        if present != expected as usize {
            return Err(Error::Corrupt(
                "TRIM receipt count disagrees with mapping".into(),
            ));
        }
        if present > 0 {
            self.remove_span(span);
        }
        Ok(())
    }

    pub fn apply_batch(&mut self, entries: &[MapEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut lbas = BTreeSet::new();
        let mut positions = BTreeSet::new();
        for entry in entries {
            let address = entry.address;
            if !lbas.insert(entry.lba) || !positions.insert((address.block, address.page)) {
                return Err(Error::Corrupt(
                    "map batch aliases a live sector or physical slot".into(),
                ));
            }
            if self.contains_slot(address) {
                return Err(Error::Corrupt(
                    "map batch aliases a live sector or physical slot".into(),
                ));
            }
        }

        // The commit is a sequence of contiguous logical sectors; group it
        // into physical runs (a group never spans two physical blocks) and
        // splice each group into the extent map.
        let mut cursor = 0;
        while cursor < entries.len() {
            let mut end = cursor + 1;
            while end < entries.len() {
                let previous = entries[end - 1];
                let entry = entries[end];
                if entry.lba != previous.lba + 1
                    || entry.address.block != previous.address.block
                    || entry.address.epoch != previous.address.epoch
                    || entry.address.page != previous.address.page + 1
                    || entry.program_id <= previous.program_id
                    || entry.program_id - previous.program_id > u64::from(u32::MAX)
                    || (entry.logical_version == entry.program_id)
                        != (previous.logical_version == previous.program_id)
                {
                    break;
                }
                end += 1;
            }
            let group = &entries[cursor..end];
            let run = run_from_entries(group).ok_or_else(|| {
                Error::Corrupt("map commit is not representable as a mapping run".into())
            })?;
            self.remove_span(run.start_lba..run.end_lba());
            self.insert_run(run);
            cursor = end;
        }
        self.coalesce_around(entries.first().unwrap().lba, entries.last().unwrap().lba);
        Ok(())
    }

    fn index_run(&mut self, run: &MapRun) {
        let pages = self.locations.entry(run.first_block).or_default();
        for offset in 0..run.length {
            pages.insert(run.page_at(offset), run.start_lba + offset);
        }
    }

    fn unindex_run(&mut self, run: &MapRun) {
        let Some(pages) = self.locations.get_mut(&run.first_block) else {
            return;
        };
        for offset in 0..run.length {
            pages.remove(&run.page_at(offset));
        }
        if pages.is_empty() {
            self.locations.remove(&run.first_block);
        }
    }

    fn insert_run(&mut self, run: MapRun) {
        self.index_run(&run);
        self.runs.insert(run.start_lba, run);
    }

    /// Removes every mapping intersecting the span, preserving the untouched
    /// sides of an intersected run as separate runs.
    fn remove_span(&mut self, span: Range<u64>) {
        let touched: Vec<MapRun> = self
            .runs
            .range(..span.end)
            .map(|(_, run)| run.clone())
            .filter(|run| run.end_lba() > span.start)
            .collect();
        for run in touched {
            self.unindex_run(&run);
            self.runs.remove(&run.start_lba);
            if run.start_lba < span.start {
                let left = split_run(&run, 0, (span.start - run.start_lba) as usize);
                self.insert_run(left);
            }
            if run.end_lba() > span.end {
                let start = (span.end - run.start_lba) as usize;
                let right = split_run(&run, start, (run.length as usize) - start);
                self.insert_run(right);
            }
        }
    }

    /// Re-merges the runs bordering a mutated region when they still form a
    /// single contiguous mapping.
    fn coalesce_around(&mut self, first_lba: u64, last_lba: u64) {
        let mut anchor = first_lba;
        if let Some((&start, _)) = self.runs.range(..first_lba).next_back() {
            anchor = start;
        }
        let mut current = match self.runs.get(&anchor).cloned() {
            Some(run) => run,
            None => return,
        };
        while current.start_lba <= last_lba {
            let Some((&next_start, _)) = self.runs.range(current.end_lba()..).next() else {
                break;
            };
            let next = self.runs[&next_start].clone();
            if !current.joins(&next) {
                break;
            }
            self.unindex_run(&current);
            self.unindex_run(&next);
            self.runs.remove(&current.start_lba);
            self.runs.remove(&next.start_lba);
            current = current.merge(&next);
            self.insert_run(current.clone());
        }
    }
}

fn split_run(run: &MapRun, start: usize, length: usize) -> MapRun {
    debug_assert!(start + length <= run.length as usize && length > 0);
    MapRun {
        start_lba: run.start_lba + start as u64,
        length: length as u64,
        first_block: run.first_block,
        first_page: run.first_page + start as u32,
        epoch: run.epoch,
        first_program_id: run.program_at(start as u64),
        program_step: run.program_step,
        versions: run.versions.slice(start, length),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(lba: u64, block: u32, page: u32, program: u64, version: u64) -> MapEntry {
        MapEntry {
            lba,
            address: PageAddress {
                block,
                page,
                epoch: 0,
            },
            logical_version: version,
            program_id: program,
        }
    }

    fn host_batch(start: u64, block: u32, first_page: u32, count: usize, first_id: u64) -> Vec<MapEntry> {
        (0..count)
            .map(|index| {
                entry(
                    start + index as u64,
                    block,
                    first_page + index as u32,
                    first_id + index as u64 * 2,
                    first_id + index as u64 * 2,
                )
            })
            .collect()
    }

    #[test]
    fn contiguous_batch_stays_one_run() {
        let mut mapping = Mapping::default();
        mapping
            .apply_batch(&host_batch(0, 0, 0, 4, 1))
            .unwrap();
        assert_eq!(mapping.runs().count(), 1);
        assert_eq!(mapping.len(), 4);
        let run = mapping.runs().next().unwrap();
        assert_eq!((run.start_lba, run.length), (0, 4));
        assert_eq!(run.program_step, 2);
        assert_eq!(run.versions, RunVersions::Implicit);
    }

    #[test]
    fn batch_crossing_a_block_splits_into_two_runs() {
        let mut mapping = Mapping::default();
        let mut batch = host_batch(0, 0, 2, 2, 1);
        batch.extend(host_batch(2, 1, 0, 2, 5));
        mapping.apply_batch(&batch).unwrap();
        assert_eq!(mapping.runs().count(), 2);
        assert_eq!(mapping.len(), 4);
        assert!(mapping
            .runs()
            .all(|run| run.first_block == 0 || run.first_block == 1));
    }

    #[test]
    fn middle_overwrite_splits_run_and_preserves_both_sides() {
        let mut mapping = Mapping::default();
        mapping.apply_batch(&host_batch(0, 0, 0, 4, 1)).unwrap();
        let before: Vec<_> = mapping.entries().collect();

        // Overwrite lba 1 and 2 at a fresh block.
        mapping
            .apply_batch(&host_batch(1, 2, 0, 2, 21))
            .unwrap();

        assert_eq!(mapping.len(), 4);
        let runs: Vec<_> = mapping.runs().collect();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].start_lba, 0);
        assert_eq!(runs[0].length, 1);
        assert_eq!(runs[1].start_lba, 1);
        assert_eq!(runs[1].length, 2);
        assert_eq!(runs[2].start_lba, 3);
        assert_eq!(runs[2].length, 1);

        // Untouched sides keep their exact physical receipts and versions.
        assert_eq!(mapping.entry(0).unwrap(), before[0]);
        assert_eq!(mapping.entry(3).unwrap(), before[3]);
        let replaced = mapping.entry(1).unwrap();
        assert_eq!(replaced.program_id, 21);
        assert_eq!(replaced.address.block, 2);
    }

    #[test]
    fn middle_trim_leaves_holes_without_expanding_sides() {
        let mut mapping = Mapping::default();
        mapping.apply_batch(&host_batch(0, 0, 0, 4, 1)).unwrap();
        mapping.trim(1..3, 2).unwrap();
        let runs: Vec<_> = mapping.runs().collect();
        assert_eq!(runs.len(), 2);
        assert_eq!(mapping.len(), 2);
        assert_eq!(mapping.entry(0).unwrap().program_id, 1);
        assert_eq!(mapping.entry(3).unwrap().program_id, 7);
        assert!(mapping.entry(1).is_none());
        assert!(mapping.entry(2).is_none());
    }

    #[test]
    fn adjacent_runs_remerge_when_contiguity_is_restored() {
        let mut mapping = Mapping::default();
        mapping.apply_batch(&host_batch(0, 0, 0, 4, 1)).unwrap();
        mapping.trim(2..3, 1).unwrap();
        assert_eq!(mapping.runs().count(), 2);
        // Re-program the hole at its original slot style; ids continue the
        // same arithmetic progression so the runs can rejoin.
        mapping
            .apply_batch(&[entry(2, 0, 2, 5, 5)])
            .unwrap();
        let runs: Vec<_> = mapping.runs().collect();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].length, 4);
    }

    #[test]
    fn implicit_and_explicit_runs_never_merge() {
        let mut mapping = Mapping::default();
        mapping.apply_batch(&host_batch(0, 0, 0, 4, 1)).unwrap();
        // A relocated-style batch: versions preserved from old ids, new ids.
        let moved = vec![
            entry(4, 1, 0, 21, 1),
            entry(5, 1, 1, 23, 3),
            entry(6, 1, 2, 25, 5),
            entry(7, 1, 3, 27, 7),
        ];
        mapping.apply_batch(&moved).unwrap();
        assert_eq!(mapping.runs().count(), 2);
        let explicit = mapping.runs().last().unwrap();
        assert!(matches!(explicit.versions, RunVersions::Explicit(_)));
        assert_eq!(explicit.entry_at(4).logical_version, 1);
        assert_eq!(explicit.entry_at(7).logical_version, 7);
    }

    #[test]
    fn point_lookup_and_span_queries_do_not_require_expansion() {
        let mut mapping = Mapping::default();
        mapping
            .apply_batch(&host_batch(0, 0, 0, 4, 1))
            .unwrap();
        // A single point lookup resolves through one run directly.
        let point = mapping.entry(2).unwrap();
        assert_eq!(point.address.page, 2);
        assert_eq!(point.program_id, 5);

        let span: Vec<_> = mapping.resolve_span(1..3).collect();
        assert_eq!(span.len(), 2);
        assert_eq!(span[0].lba, 1);
        assert_eq!(span[1].lba, 2);

        // Reverse index stays per page for GC selection.
        assert_eq!(mapping.live_count(0), 4);
        assert_eq!(mapping.live_pages(0).len(), 4);
        assert!(mapping.contains_slot(PageAddress {
            block: 0,
            page: 2,
            epoch: 0
        }));
    }
}
