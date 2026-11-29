//! Per-range write-amplification ledger.
//!
//! One device can host several contiguous LBA ranges. The global device
//! counters cannot say which range pays for relocation, so this ledger keeps
//! a parallel attribution:
//!
//! * cross-range host writes are charged by the actual sector (LBA),
//! * relocation physical writes are charged to the range owning the moved
//!   live page,
//! * only committed host bytes enter the denominator,
//! * fully programmed but never published orphan pages enter only the
//!   numerator,
//! * traffic that cannot be attributed (it happened before the ranges were
//!   attached, or its LBA lies outside every declared range) stays in a
//!   standalone `unknown` partition.
//!
//! The ledger is rebuilt from journal events while they replay, exactly like
//! the global [`Counters`]. Its durable copy is a sidecar file that is only
//! rewritten at a checkpoint, where no program is pending, so the two stay
//! in lock step.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil::Draft;
use crate::journal::Origin;
use crate::{Error, Geometry, Result};

use super::Counters;

pub(crate) const RANGES_FILE: &str = "ranges.v1";
const MAGIC: &[u8; 8] = b"FRRNG1\0\0";
const MAX_RANGES: usize = 256;
const MIN_BYTES: usize = 8 + 16 + 4 + 8;
const MAX_BYTES: usize = 16 * 1024 * 1024;

/// A declared contiguous logical interval, half-open in sectors.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LogicalRange {
    pub start: u64,
    pub end: u64,
}

impl LogicalRange {
    pub fn new(start: u64, end: u64) -> Result<Self> {
        if start >= end {
            return Err(Error::Invalid(format!(
                "range [{start},{end}) must contain at least one sector"
            )));
        }
        Ok(Self { start, end })
    }

    pub fn sectors(&self) -> u64 {
        self.end - self.start
    }

    fn contains(&self, lba: u64) -> bool {
        self.start <= lba && lba < self.end
    }

    fn encode(&self, out: &mut Encode) {
        out.u64(self.start);
        out.u64(self.end);
    }

    fn decode(input: &mut Decode<'_>) -> Result<Self> {
        let start = input.u64()?;
        let end = input.u64()?;
        Self::new(start, end).map_err(|e| input.invalid(e))
    }
}

/// Attribution numbers for one range or for the unknown partition.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RangeCounters {
    /// Committed host write payload bytes (the denominator).
    pub host_bytes: u64,
    /// Physical payload bytes programmed on behalf of this partition
    /// (host programs, completed orphans and relocations together).
    pub programmed_bytes: u64,
    /// Physical payload bytes published as relocation moves.
    pub moved_bytes: u64,
    /// Physical payload bytes of fully programmed orphan pages.
    pub orphan_bytes: u64,
}

impl RangeCounters {
    /// Adds another partition's numbers into this one.
    pub fn add(&mut self, other: Self) -> Result<()> {
        self.host_bytes = add(self.host_bytes, other.host_bytes)?;
        self.programmed_bytes = add(self.programmed_bytes, other.programmed_bytes)?;
        self.moved_bytes = add(self.moved_bytes, other.moved_bytes)?;
        self.orphan_bytes = add(self.orphan_bytes, other.orphan_bytes)?;
        Ok(())
    }

    fn add_physical(&mut self, bytes: u64) -> Result<()> {
        self.programmed_bytes = add(self.programmed_bytes, bytes)?;
        Ok(())
    }

    fn add_host(&mut self, bytes: u64) -> Result<()> {
        self.host_bytes = add(self.host_bytes, bytes)?;
        Ok(())
    }

    fn add_moved(&mut self, bytes: u64) -> Result<()> {
        // The physical write was already counted when the program completed.
        self.moved_bytes = add(self.moved_bytes, bytes)?;
        Ok(())
    }

    fn add_orphan(&mut self, bytes: u64) -> Result<()> {
        // The physical write was already counted when the program completed.
        self.orphan_bytes = add(self.orphan_bytes, bytes)?;
        Ok(())
    }

    /// Local write amplification; `none` before any committed host write.
    pub fn write_amplification(&self) -> Option<f64> {
        if self.host_bytes == 0 {
            None
        } else {
            Some(self.programmed_bytes as f64 / self.host_bytes as f64)
        }
    }

    fn encode(&self, out: &mut Encode) {
        out.u64(self.host_bytes);
        out.u64(self.programmed_bytes);
        out.u64(self.moved_bytes);
        out.u64(self.orphan_bytes);
    }

    fn decode(input: &mut Decode<'_>) -> Result<Self> {
        Ok(Self {
            host_bytes: input.u64()?,
            programmed_bytes: input.u64()?,
            moved_bytes: input.u64()?,
            orphan_bytes: input.u64()?,
        })
    }
}

fn add(left: u64, right: u64) -> Result<u64> {
    left.checked_add(right)
        .ok_or_else(|| Error::Corrupt("range ledger counter overflow".into()))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RangeReport {
    /// `None` identifies the standalone unknown partition.
    pub range: Option<LogicalRange>,
    pub counters: RangeCounters,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RangeLedger {
    /// LSN through which this ledger's partitions are accurate.
    lsn: u64,
    ranges: Vec<LogicalRange>,
    buckets: Vec<RangeCounters>,
    unknown: RangeCounters,
    sector_bytes: u64,
    /// LBA classification of programs still in flight, keyed by program id.
    pending: std::collections::BTreeMap<u64, PendingProgram>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingProgram {
    bucket: usize,
}

/// Bucket index used for the standalone unknown partition.
const UNKNOWN: usize = usize::MAX;

impl RangeLedger {
    /// Builds an enabled ledger. Every global counter already accumulated is
    /// treated as pre-existing history and lands in the unknown partition.
    pub(crate) fn enabled(
        ranges: Vec<LogicalRange>,
        geometry: Geometry,
        history: &Counters,
    ) -> Result<Self> {
        validate(&ranges, geometry)?;
        let sector = u64::from(geometry.sector_bytes);
        let mut unknown = RangeCounters::default();
        unknown.host_bytes = history.host_bytes();
        unknown.programmed_bytes = history.physical_bytes(geometry)?;
        unknown.moved_bytes = history.moved_pages() * sector;
        unknown.orphan_bytes = history.orphan_pages() * sector;
        let buckets = vec![RangeCounters::default(); ranges.len()];
        Ok(Self {
            lsn: 0,
            ranges,
            buckets,
            unknown,
            sector_bytes: sector,
            pending: Default::default(),
        })
    }

    pub(crate) fn disabled(geometry: Geometry) -> Self {
        Self {
            lsn: 0,
            ranges: Vec::new(),
            buckets: Vec::new(),
            unknown: RangeCounters::default(),
            sector_bytes: u64::from(geometry.sector_bytes),
            pending: Default::default(),
        }
    }

    pub(crate) fn lsn(&self) -> u64 {
        self.lsn
    }

    /// Marks the snapshot as covering every event through `lsn`.
    pub(crate) fn snap_to(&mut self, lsn: u64) {
        debug_assert!(
            self.pending.is_empty(),
            "checkpoint needs no pending programs"
        );
        self.lsn = lsn;
    }

    pub(crate) fn is_enabled(&self) -> bool {
        !self.ranges.is_empty()
    }

    fn classify(&self, lba: u64) -> usize {
        self.ranges
            .iter()
            .position(|range| range.contains(lba))
            .unwrap_or(UNKNOWN)
    }

    fn bucket_mut(&mut self, bucket: usize) -> &mut RangeCounters {
        if bucket == UNKNOWN {
            &mut self.unknown
        } else {
            &mut self.buckets[bucket]
        }
    }

    /// Records a completed physical program (one sector payload).
    pub(crate) fn program_done(&mut self, id: u64, lba: u64) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }
        let bucket = self.classify(lba);
        let sector = self.sector_bytes;
        self.bucket_mut(bucket).add_physical(sector)?;
        self.pending.insert(id, PendingProgram { bucket });
        Ok(())
    }

    /// Publishes a committed batch: host sectors feed the denominator of
    /// their actual range, moves feed the numerator of the moved page's range.
    pub(crate) fn commit(&mut self, ids: &[u64], origin: Origin) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }
        let sector = self.sector_bytes;
        for id in ids {
            let Some(pending) = self.pending.get(id).copied() else {
                return Err(Error::Corrupt(format!(
                    "range ledger has no pending program {id}"
                )));
            };
            let bucket = self.bucket_mut(pending.bucket);
            match origin {
                Origin::Host => bucket.add_host(sector)?,
                _ => bucket.add_moved(sector)?,
            }
        }
        for id in ids {
            self.pending.remove(id);
        }
        Ok(())
    }

    /// A fully programmed abandoned page is an orphan: numerator only.
    /// Torn pages never completed (no ProgramDone arrived), so the ledger
    /// never saw them and they change nothing.
    pub(crate) fn abandon(&mut self, id: u64, complete: bool) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }
        let Some(pending) = self.pending.remove(&id) else {
            // Torn before the completion record: nothing was ever counted.
            debug_assert!(!complete, "completed program missing from ledger");
            return Ok(());
        };
        if complete {
            let sector = self.sector_bytes;
            self.bucket_mut(pending.bucket).add_orphan(sector)?;
        }
        Ok(())
    }

    pub(crate) fn reports(&self) -> Vec<RangeReport> {
        let mut result = Vec::with_capacity(self.ranges.len() + 1);
        for (index, range) in self.ranges.iter().enumerate() {
            result.push(RangeReport {
                range: Some(range.clone()),
                counters: self.buckets[index],
            });
        }
        result.push(RangeReport {
            range: None,
            counters: self.unknown,
        });
        result
    }

    /// Sums every partition, including the unknown one.
    fn totals(&self) -> Result<RangeCounters> {
        let mut total = self.unknown;
        for bucket in &self.buckets {
            total.add(*bucket)?;
        }
        Ok(total)
    }

    /// Conservation check against the global device counters after replay.
    pub(crate) fn verify_conservation(&self, geometry: Geometry, global: &Counters) -> Result<()> {
        if !self.is_enabled() {
            return Ok(());
        }
        if !self.pending.is_empty() {
            return Err(Error::Corrupt(
                "range ledger retains pending programs after reconciliation".into(),
            ));
        }
        let totals = self.totals()?;
        let physical = global.physical_bytes(geometry)?;
        let moved = global.moved_pages() * self.sector_bytes;
        let orphans = global.orphan_pages() * self.sector_bytes;
        if totals.host_bytes != global.host_bytes()
            || totals.programmed_bytes != physical
            || totals.moved_bytes != moved
            || totals.orphan_bytes != orphans
        {
            return Err(Error::Corrupt(
                "range ledger partitions do not sum to device counters".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn save(&self, path: &Path, identity: [u8; 16]) -> Result<Draft> {
        debug_assert!(
            self.pending.is_empty(),
            "checkpoint needs no pending programs"
        );
        let mut body = Encode::default();
        body.u64(self.lsn);
        body.u64(self.sector_bytes);
        body.count(self.ranges.len())?;
        for range in &self.ranges {
            range.encode(&mut body);
        }
        for bucket in &self.buckets {
            bucket.encode(&mut body);
        }
        self.unknown.encode(&mut body);

        let mut out = Encode::default();
        out.bytes(MAGIC);
        out.bytes(&identity);
        out.count(body.0.len())?;
        out.bytes(&body.0);
        let crc = crc32c(&out.0);
        out.u32(crc);
        if out.0.len() > MAX_BYTES {
            return Err(Error::Invalid("range ledger exceeds size limit".into()));
        }
        let mut draft = Draft::new(path)?;
        draft.write(&out.0)?;
        draft.sync()?;
        Ok(draft)
    }

    /// Loads the sidecar. A missing file means range accounting was never
    /// enabled on this device.
    ///
    /// The sidecar is a full ledger snapshot paired with a checkpoint at the
    /// same LSN, so its partitions are restored verbatim and only the journal
    /// suffix is replayed on top. The unknown partition additionally absorbs
    /// any checkpoint totals that predate the attachment: they cannot be
    /// re-attributed and stay outside every declared range.
    pub(crate) fn load(
        path: &Path,
        identity: [u8; 16],
        geometry: Geometry,
    ) -> Result<Option<Self>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::io("open range ledger", path, error)),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::io("read range ledger", path, e))?;
        if !(MIN_BYTES..=MAX_BYTES).contains(&bytes.len()) {
            return Err(Error::Corrupt("range ledger size outside bounds".into()));
        }
        let end = bytes.len() - 4;
        let crc = u32::from_le_bytes(bytes[end..].try_into().unwrap());
        if crc32c(&bytes[..end]) != crc {
            return Err(Error::Corrupt("range ledger CRC32C mismatch".into()));
        }
        let mut head = Decode::new(&bytes[..end], "range ledger header");
        if head.bytes(8)? != MAGIC || head.bytes(16)? != identity {
            return Err(head.invalid("range ledger format or device identity mismatch"));
        }
        let length = head.u32()? as usize;
        let mut input = Decode::new(head.bytes(length)?, "range ledger payload");
        head.finish()?;

        let lsn = input.u64()?;
        let sector_bytes = input.u64()?;
        if sector_bytes != u64::from(geometry.sector_bytes) {
            return Err(input.invalid("range ledger sector size disagrees with media"));
        }
        let count = input.count(MAX_RANGES, 16)?;
        let mut ranges = Vec::with_capacity(count);
        for _ in 0..count {
            ranges.push(LogicalRange::decode(&mut input)?);
        }
        validate(&ranges, geometry).map_err(|e| input.invalid(e))?;
        let mut buckets = Vec::with_capacity(count);
        for _ in 0..count {
            buckets.push(RangeCounters::decode(&mut input)?);
        }
        let saved_unknown = RangeCounters::decode(&mut input)?;
        input.finish()?;

        Ok(Some(Self {
            lsn,
            ranges,
            buckets,
            unknown: saved_unknown,
            sector_bytes,
            pending: Default::default(),
        }))
    }

    /// Replays journal frames in `(self.lsn, target_lsn]` to bring a stale
    /// sidecar up to the current checkpoint. The journal at this point still
    /// holds every covered frame because compaction runs only after both the
    /// checkpoint and the sidecar are published.
    pub(crate) fn catch_up(
        &mut self,
        frames: &[(u64, crate::journal::Record)],
        target_lsn: u64,
    ) -> Result<()> {
        use crate::journal::Record;
        if self.lsn > target_lsn {
            return Err(Error::Corrupt(
                "range ledger snapshot is newer than its checkpoint".into(),
            ));
        }
        let mut programs: std::collections::BTreeMap<u64, ProgramInfo> =
            std::collections::BTreeMap::new();
        for &(lsn, ref record) in frames {
            if lsn <= self.lsn || lsn > target_lsn {
                continue;
            }
            match record {
                Record::Program(program) => {
                    programs.insert(
                        lsn,
                        ProgramInfo {
                            lba: program.incoming.lba,
                            origin: program.origin,
                            done: false,
                        },
                    );
                }
                Record::ProgramDone { id } => {
                    let Some(info) = programs.get_mut(id) else {
                        return Err(Error::Corrupt(format!(
                            "range ledger catch-up saw completion for unknown program {id}"
                        )));
                    };
                    info.done = true;
                    self.program_done(*id, info.lba)?;
                }
                Record::Abandon { id, .. } => {
                    let Some(info) = programs.remove(id) else {
                        return Err(Error::Corrupt(format!(
                            "range ledger catch-up saw abandon for unknown program {id}"
                        )));
                    };
                    self.abandon(*id, info.done)?;
                }
                Record::Commit { ids } => {
                    let origin = ids
                        .first()
                        .and_then(|id| programs.get(id).map(|info| info.origin))
                        .ok_or_else(|| {
                            Error::Corrupt(
                                "range ledger catch-up commit has no recorded intent".into(),
                            )
                        })?;
                    self.commit(ids, origin)?;
                    for id in ids {
                        programs.remove(id);
                    }
                }
                _ => {}
            }
        }
        if !self.pending.is_empty() {
            return Err(Error::Corrupt(
                "range ledger catch-up finished with pending programs".into(),
            ));
        }
        self.lsn = target_lsn;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct ProgramInfo {
    lba: u64,
    origin: Origin,
    done: bool,
}

pub(crate) fn validate(ranges: &[LogicalRange], geometry: Geometry) -> Result<()> {
    if ranges.is_empty() || ranges.len() > MAX_RANGES {
        return Err(Error::Invalid(
            "a range ledger needs between one and 256 ranges".into(),
        ));
    }
    for range in ranges {
        if range.end > geometry.logical_sectors {
            return Err(Error::Invalid(format!(
                "range [{},{}) exceeds {} logical sectors",
                range.start, range.end, geometry.logical_sectors
            )));
        }
    }
    for pair in ranges.windows(2) {
        if pair[0].end > pair[1].start {
            return Err(Error::Invalid(format!(
                "ranges [{},{}) and [{},{}) overlap or are not ordered",
                pair[0].start, pair[0].end, pair[1].start, pair[1].end
            )));
        }
    }
    Ok(())
}

/// Parses `start:end` pairs separated by commas or semicolons.
pub fn parse_ranges(spec: &str) -> Result<Vec<LogicalRange>> {
    let mut ranges = Vec::new();
    for piece in spec
        .split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (start, end) = piece
            .split_once(':')
            .ok_or_else(|| Error::Invalid(format!("range {piece:?} must be start:end")))?;
        let parse = |value: &str| -> Result<u64> {
            value
                .trim()
                .parse()
                .map_err(|_| Error::Invalid(format!("invalid LBA {value:?} in range {piece:?}")))
        };
        ranges.push(LogicalRange::new(parse(start)?, parse(end)?)?);
    }
    if ranges.is_empty() {
        return Err(Error::Invalid("no ranges specified".into()));
    }
    Ok(ranges)
}
