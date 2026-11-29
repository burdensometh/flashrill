//! Reproducible on-media workloads for isolated, freshly formatted devices.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Instant;

use crate::binary::Checksum;
use crate::mapping::{checked_span, DataClass, MAX_BATCH_SECTORS};
use crate::reclaim::MaintenanceReport;
use crate::{Controller, Error, Geometry, Result};

use super::DeviceReport;

const MAX_STEPS: usize = 10_000;

#[derive(Clone, Copy, Debug)]
enum Action {
    Write {
        start: u64,
        sectors: u64,
        seed: u64,
        class: DataClass,
    },
    Read {
        start: u64,
        sectors: u64,
    },
    Trim {
        start: u64,
        sectors: u64,
    },
    Collect,
    Wear,
    Retire {
        block: u32,
    },
    Checkpoint,
    Reopen,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Action::Write { .. } => "write",
            Action::Read { .. } => "read",
            Action::Trim { .. } => "trim",
            Action::Collect => "gc",
            Action::Wear => "wear",
            Action::Retire { .. } => "retire",
            Action::Checkpoint => "checkpoint",
            Action::Reopen => "reopen",
        }
    }

    fn validate(self, geometry: Geometry) -> Result<()> {
        match self {
            Action::Write { start, sectors, .. } => {
                if sectors > MAX_BATCH_SECTORS as u64 {
                    return Err(Error::Invalid(
                        "workload write exceeds maximum batch".into(),
                    ));
                }
                checked_span(geometry, start, sectors)?;
            }
            Action::Read { start, sectors } | Action::Trim { start, sectors } => {
                checked_span(geometry, start, sectors)?;
            }
            Action::Retire { block } if block >= geometry.blocks => {
                return Err(Error::Invalid(format!(
                    "workload refers to unknown block {block}"
                )));
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct Step {
    source_line: usize,
    action: Action,
}

#[derive(Clone, Debug)]
pub struct Workload {
    steps: Vec<Step>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkloadStep {
    pub source_line: usize,
    pub action: &'static str,
    pub lsn: u64,
    pub elapsed_ns: u128,
    pub logical_bytes: u64,
    pub verified_crc32c: Option<u32>,
    pub media_reads: u64,
    pub media_bytes: u64,
    pub maintenance: Option<MaintenanceReport>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Timing {
    pub samples: usize,
    pub median_ns: u128,
    pub p95_ns: u128,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkloadReport {
    pub steps: Vec<WorkloadStep>,
    pub timings: BTreeMap<&'static str, Timing>,
    pub checked_sectors: u64,
    pub final_crc32c: u32,
    pub host_bytes: u64,
    pub programmed_bytes: u64,
    pub trim_pages: u64,
    pub erased_blocks: u64,
    pub moved_pages: u64,
    pub final_state: DeviceReport,
}

impl Workload {
    pub fn read(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let contents =
            std::fs::read_to_string(path).map_err(|e| Error::io("read workload", path, e))?;
        Self::parse(&contents)
    }

    pub fn parse(contents: &str) -> Result<Self> {
        let mut steps = Vec::new();
        for (index, line) in contents.lines().enumerate() {
            let head = line.split('#').next().unwrap_or_default();
            let args: Vec<_> = head.split_whitespace().collect();
            if args.is_empty() {
                continue;
            }
            let source_line = index + 1;
            if steps.len() == MAX_STEPS {
                return Err(Error::Invalid(format!(
                    "workload exceeds {MAX_STEPS} operations"
                )));
            }
            let action = parse_action(&args, source_line)?;
            steps.push(Step {
                source_line,
                action,
            });
        }
        if steps.is_empty() {
            return Err(Error::Invalid("workload has no operations".into()));
        }
        Ok(Self { steps })
    }

    pub fn run(&self, controller: &Controller) -> Result<WorkloadReport> {
        let first = controller.statistics()?;
        if first.journal.last_lsn != 0
            || first.journal.tail_bytes != 0
            || first.inventory.live + first.inventory.stale + first.inventory.torn != 0
        {
            return Err(Error::Invalid(
                "workload requires a clean formatted device".into(),
            ));
        }
        for step in &self.steps {
            step.action.validate(first.geometry).map_err(|error| {
                Error::Invalid(format!("workload line {}: {error}", step.source_line))
            })?;
        }
        let mut reference = Reference::new(first.geometry);
        let mut device = controller.clone();
        let mut steps = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            let result = reference.execute(&mut device, step)?;
            steps.push(result);
        }

        let mut final_check = Verification::new(&reference, 0);
        let _ = device.read(0, reference.high_water, &mut final_check)?;
        final_check.check_complete(reference.high_water)?;
        let final_crc32c = final_check.digest.finish();
        reference.check_classes(&device)?;
        let state = device.statistics()?;
        reference.check_accounting(&state)?;
        Ok(WorkloadReport {
            timings: summarize(&steps),
            steps,
            checked_sectors: reference.high_water,
            final_crc32c,
            host_bytes: reference.host_pages * u64::from(reference.geometry.sector_bytes),
            programmed_bytes: (reference.host_pages + reference.moved)
                * u64::from(reference.geometry.sector_bytes),
            trim_pages: reference.trimmed,
            erased_blocks: reference.erases,
            moved_pages: reference.moved,
            final_state: state,
        })
    }
}

fn parse_action(args: &[&str], line: usize) -> Result<Action> {
    fn number<T: std::str::FromStr>(value: &str, line: usize) -> Result<T> {
        value
            .parse()
            .map_err(|_| Error::Invalid(format!("workload line {line}: invalid integer {value:?}")))
    }
    Ok(match args {
        ["write", start, sectors, seed] => Action::Write {
            start: number(start, line)?,
            sectors: number(sectors, line)?,
            seed: number(seed, line)?,
            class: DataClass::Hot,
        },
        ["write", start, sectors, seed, class] => Action::Write {
            start: number(start, line)?,
            sectors: number(sectors, line)?,
            seed: number(seed, line)?,
            class: DataClass::parse(class)
                .map_err(|error| Error::Invalid(format!("workload line {line}: {error}")))?,
        },
        ["read", start, sectors] => Action::Read {
            start: number(start, line)?,
            sectors: number(sectors, line)?,
        },
        ["trim", start, sectors] => Action::Trim {
            start: number(start, line)?,
            sectors: number(sectors, line)?,
        },
        ["gc"] => Action::Collect,
        ["wear"] => Action::Wear,
        ["retire", block] => Action::Retire {
            block: number(block, line)?,
        },
        ["checkpoint"] => Action::Checkpoint,
        ["reopen"] => Action::Reopen,
        _ => {
            return Err(Error::Invalid(format!(
                "workload line {line}: unknown action or arity"
            )))
        }
    })
}

fn summarize(steps: &[WorkloadStep]) -> BTreeMap<&'static str, Timing> {
    let mut samples = BTreeMap::<_, Vec<_>>::new();
    for step in steps {
        samples
            .entry(step.action)
            .or_default()
            .push(step.elapsed_ns);
    }
    samples
        .into_iter()
        .map(|(name, mut times)| {
            times.sort_unstable();
            let count = times.len();
            let percentile = |p: usize| times[(count * p).div_ceil(100) - 1];
            (
                name,
                Timing {
                    samples: count,
                    median_ns: percentile(50),
                    p95_ns: percentile(95),
                },
            )
        })
        .collect()
}

struct Reference {
    geometry: Geometry,
    seeds: BTreeMap<u64, u64>,
    classes: BTreeMap<u64, DataClass>,
    host_pages: u64,
    trimmed: u64,
    moved: u64,
    erases: u64,
    high_water: u64,
    last_lsn: u64,
}

impl Reference {
    fn new(geometry: Geometry) -> Self {
        Self {
            geometry,
            seeds: BTreeMap::new(),
            classes: BTreeMap::new(),
            host_pages: 0,
            trimmed: 0,
            moved: 0,
            erases: 0,
            high_water: 0,
            last_lsn: 0,
        }
    }

    fn execute(&mut self, device: &mut Controller, step: &Step) -> Result<WorkloadStep> {
        let action = step.action;
        let clock = Instant::now();
        let mut result = WorkloadStep {
            source_line: step.source_line,
            action: action.name(),
            lsn: self.last_lsn,
            elapsed_ns: 0,
            logical_bytes: 0,
            verified_crc32c: None,
            media_reads: 0,
            media_bytes: 0,
            maintenance: None,
        };
        let width = u64::from(self.geometry.sector_bytes);
        match action {
            Action::Write {
                start,
                sectors,
                seed,
                class,
            } => {
                let mut data = PatternInput {
                    start,
                    seed,
                    width,
                    position: 0,
                    bytes: sectors * width,
                };
                let written = device.write_from_class(start, sectors, &mut data, class)?;
                result.lsn = written.lsn;
                result.logical_bytes = sectors * width;
                result.maintenance = written.foreground_gc;
                if written.entries.len() as u64 != sectors {
                    return Err(Error::Corrupt(
                        "workload mismatched host program receipt".into(),
                    ));
                }
                for (index, entry) in written.entries.iter().enumerate() {
                    let lba = start + index as u64;
                    if entry.lba != lba {
                        return Err(Error::Corrupt("workload misplaced host sector".into()));
                    }
                    if entry.class != class {
                        return Err(Error::Corrupt(
                            "workload host sector lost its temperature class".into(),
                        ));
                    }
                    self.seeds.insert(lba, seed);
                    self.classes.insert(lba, class);
                }
                self.host_pages += sectors;
                self.high_water = self.high_water.max(start + sectors);
            }
            Action::Read { start, sectors } => {
                let mut checked = Verification::new(self, start);
                let receipt = device.read(start, sectors, &mut checked)?;
                checked.check_complete(sectors)?;
                result.lsn = receipt.lsn;
                result.logical_bytes = receipt.bytes;
                result.verified_crc32c = Some(checked.digest.finish());
                result.media_reads = receipt.physical.read_calls;
                result.media_bytes = receipt.physical.read_bytes;
                self.high_water = self.high_water.max(start + sectors);
            }
            Action::Trim { start, sectors } => {
                let to_remove: Vec<_> = self
                    .seeds
                    .range(start..start + sectors)
                    .map(|(&lba, _)| lba)
                    .collect();
                let done = device.trim(start, sectors)?;
                if done.removed as usize != to_remove.len() {
                    return Err(Error::Corrupt(
                        "workload TRIM disagrees with independent map".into(),
                    ));
                }
                for lba in to_remove {
                    self.seeds.remove(&lba);
                    self.classes.remove(&lba);
                }
                self.trimmed += u64::from(done.removed);
                self.high_water = self.high_water.max(start + sectors);
                result.lsn = done.lsn;
            }
            Action::Collect => {
                result.maintenance = device.collect_step()?;
            }
            Action::Wear => {
                result.maintenance = device.level_step()?;
            }
            Action::Retire { block } => {
                result.maintenance = device.retire_block(block)?;
            }
            Action::Checkpoint => result.lsn = device.checkpoint()?,
            Action::Reopen => {
                *device = Controller::open(device.root())?;
                result.lsn = device.recover()?.last_lsn;
            }
        }
        if let Some(work) = &result.maintenance {
            self.moved += work.moves.len() as u64;
            if work.kind != crate::reclaim::PlanKind::Retire {
                self.erases += 1;
            }
            result.lsn = result.lsn.max(work.completed_lsn);
        }
        if result.lsn < self.last_lsn {
            return Err(Error::Corrupt(
                "workload observed a regressing journal LSN".into(),
            ));
        }
        self.last_lsn = result.lsn;
        result.elapsed_ns = clock.elapsed().as_nanos();
        Ok(result)
    }

    fn check_classes(&self, device: &Controller) -> Result<()> {
        let mapped = device.map(0, self.geometry.logical_sectors)?;
        let mut expected: BTreeMap<u64, DataClass> = BTreeMap::new();
        for (&lba, &class) in &self.classes {
            expected.insert(lba, class);
        }
        let observed: BTreeMap<u64, DataClass> = mapped
            .iter()
            .map(|entry| (entry.lba, entry.class))
            .collect();
        if observed != expected {
            return Err(Error::Corrupt(
                "workload temperature classes disagree with the independent model".into(),
            ));
        }
        Ok(())
    }

    fn check_accounting(&self, state: &DeviceReport) -> Result<()> {
        let width = u64::from(self.geometry.sector_bytes);
        if state.host_bytes != self.host_pages * width
            || state.programmed_bytes != (self.host_pages + self.moved) * width
            || state.trim_pages != self.trimmed
            || state.moved_pages != self.moved
            || state.erased_blocks != self.erases
            || state.inventory.live != self.seeds.len()
        {
            return Err(Error::Corrupt(
                "workload accounting disagrees with the independent operation ledger".into(),
            ));
        }
        Ok(())
    }
}

struct PatternInput {
    start: u64,
    seed: u64,
    width: u64,
    position: u64,
    bytes: u64,
}

impl Read for PatternInput {
    fn read(&mut self, input: &mut [u8]) -> io::Result<usize> {
        let count = (self.bytes - self.position).min(input.len() as u64) as usize;
        for byte in &mut input[..count] {
            let lba = self.start + self.position / self.width;
            let offset = self.position % self.width;
            *byte = pattern(self.seed, lba, offset);
            self.position += 1;
        }
        Ok(count)
    }
}

struct Verification<'a> {
    reference: &'a Reference,
    start: u64,
    position: u64,
    buffered_lba: Option<u64>,
    buffered_seed: Option<u64>,
    digest: Checksum,
}

impl<'a> Verification<'a> {
    fn new(reference: &'a Reference, start: u64) -> Self {
        Self {
            reference,
            start,
            position: 0,
            buffered_lba: None,
            buffered_seed: None,
            digest: Checksum::default(),
        }
    }

    fn check_complete(&self, sectors: u64) -> Result<()> {
        if self.position != sectors * u64::from(self.reference.geometry.sector_bytes) {
            return Err(Error::Corrupt(
                "workload read returned the wrong byte length".into(),
            ));
        }
        Ok(())
    }
}

impl Write for Verification<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let width = u64::from(self.reference.geometry.sector_bytes);
        for actual in bytes {
            let lba = self.start + self.position / width;
            let offset = self.position % width;
            if self.buffered_lba != Some(lba) {
                self.buffered_lba = Some(lba);
                self.buffered_seed = self.reference.seeds.get(&lba).copied();
            }
            let expected = self
                .buffered_seed
                .map_or(0, |seed| pattern(seed, lba, offset));
            if *actual != expected {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("workload LBA {lba} differs at byte {offset}"),
                ));
            }
            self.position += 1;
        }
        self.digest.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn pattern(seed: u64, lba: u64, offset: u64) -> u8 {
    // Vary both positions within a sector and adjacent sectors. The generator
    // is deliberately stable so two implementations can compare fixture bytes.
    let mut v = seed ^ lba.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (offset / 8);
    v ^= v >> 30;
    v = v.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    v ^= v >> 27;
    v = v.wrapping_mul(0x94d0_49bb_1331_11eb);
    v ^= v >> 31;
    (v >> (offset % 8 * 8)) as u8
}
