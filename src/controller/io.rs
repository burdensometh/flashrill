use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use crate::allocator::Pool;
use crate::fsutil::{self, Draft};
use crate::journal::{Origin, Record};
use crate::mapping::{checked_span, MapEntry, VersionConflict, MAX_BATCH_SECTORS};
use crate::media::IoActivity;
use crate::reclaim::MaintenanceReport;
use crate::{Controller, Error, Geometry, Result};

use super::Session;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadReceipt {
    pub lsn: u64,
    pub start: u64,
    pub sectors: u64,
    pub mapped: usize,
    pub bytes: u64,
    pub physical: IoActivity,
}

/// An observed version for one conditional target. `None` requires the
/// sector to be unmapped at the moment the batch is checked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConditionalTarget {
    pub lba: u64,
    pub version: Option<u64>,
}

impl ConditionalTarget {
    pub fn mapped(lba: u64, version: u64) -> Self {
        Self {
            lba,
            version: Some(version),
        }
    }

    pub fn unmapped(lba: u64) -> Self {
        Self { lba, version: None }
    }
}

/// A consistent logical view under the shared device lock.
/// Drop it before issuing a write on the same device from the current thread.
pub struct ReadView<'a> {
    session: Session<'a>,
}

impl ReadView<'_> {
    pub fn geometry(&self) -> Geometry {
        self.session.state.geometry
    }

    pub fn lsn(&self) -> u64 {
        self.session.state.last_lsn
    }

    pub fn read(&mut self, start: u64, sectors: u64, out: &mut impl Write) -> Result<ReadReceipt> {
        let span = checked_span(self.geometry(), start, sectors)?;
        read_span(&self.session, span, out)
    }

    pub fn map(&self, start: u64, sectors: u64) -> Result<Vec<MapEntry>> {
        let span = checked_span(self.geometry(), start, sectors)?;
        Ok(self.session.state.mapping.resolve_span(span).collect())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WriteReceipt {
    pub lsn: u64,
    pub entries: Vec<MapEntry>,
    pub foreground_gc: Option<MaintenanceReport>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrimReceipt {
    pub lsn: u64,
    pub start: u64,
    pub sectors: u64,
    pub removed: u32,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerifyReport {
    pub lsn: u64,
    pub mapped: usize,
    pub valid: usize,
    pub damaged: Vec<String>,
}

impl Controller {
    pub fn write(&self, start: u64, data: &[u8]) -> Result<WriteReceipt> {
        let session = self.load(true, 0)?;
        let geometry = session.state.geometry;
        let width = geometry.sector_bytes as usize;
        if data.len() % width != 0 {
            return Err(Error::Invalid(format!(
                "payload is not a multiple of {width} sector bytes"
            )));
        }
        let span = write_span(geometry, start, (data.len() / width) as u64)?;
        write_sectors(session, span, &mut Cursor::new(data))
    }

    /// Spools an exact-length input before issuing any physical actions.
    /// The spool is private to the call and consumes bounded memory.
    pub fn write_from(
        &self,
        start: u64,
        sectors: u64,
        input: &mut impl Read,
    ) -> Result<WriteReceipt> {
        let geometry = self.geometry()?;
        let span = write_span(geometry, start, sectors)?;
        let total = sectors * u64::from(geometry.sector_bytes);
        let spool_path = std::env::temp_dir().join("flashrill-input");
        let mut spool = fsutil::anonymous_scratch(fsutil::parent(&spool_path))?;
        let actual = std::io::copy(&mut input.take(total + 1), &mut spool)
            .map_err(|e| Error::io("spool sector input", &spool_path, e))?;
        if actual != total {
            return Err(Error::Invalid(format!(
                "stream must contain exactly {total} bytes; observed {actual}"
            )));
        }
        spool
            .seek(SeekFrom::Start(0))
            .map_err(|e| Error::io("rewind input spool", &spool_path, e))?;
        let session = self.load(true, 0)?;
        if session.state.geometry != geometry {
            return Err(Error::Invalid(
                "device geometry changed while staging input".into(),
            ));
        }
        write_sectors(session, span, &mut spool)
    }

    /// Programs each observed mapping of `plan` from `data` as one atomic,
    /// version-conditional batch.
    ///
    /// `plan` came from [`Controller::scan_conditional`] against some
    /// committed prefix. The recorded versions are revalidated here under the
    /// exclusive device lock. If any target changed since the scan (an
    /// overwrite, a trim, or a block erase behind a TRIM), nothing is
    /// programmed and [`Error::Conflict`] lists the mismatched sectors.
    /// Physical relocation of a target leaves its version intact, so a move
    /// alone is not a conflict. On success every sector is programmed, the
    /// whole batch is published by a single durable commit record, and all
    /// targets become visible together after a reopen.
    pub fn write_conditional(
        &self,
        plan: &[ConditionalTarget],
        data: &[u8],
    ) -> Result<WriteReceipt> {
        let geometry = self.geometry()?;
        let expected = (plan.len() as u64)
            .checked_mul(u64::from(geometry.sector_bytes))
            .ok_or_else(|| Error::Invalid("conditional payload length overflows".into()))?;
        if data.len() as u64 != expected {
            return Err(Error::Invalid(format!(
                "conditional payload is {} bytes; {} targets need exactly {expected}",
                data.len(),
                plan.len()
            )));
        }
        self.assemble_conditional(plan, DataInput::Memory(data))
    }

    /// Streams exactly `plan.len()` sectors from `input`, then publishes them
    /// under the same atomic, version-conditional contract as
    /// [`Controller::write_conditional`].
    pub fn write_conditional_from(
        &self,
        plan: &[ConditionalTarget],
        input: &mut impl Read,
    ) -> Result<WriteReceipt> {
        let geometry = self.geometry()?;
        let width = u64::from(geometry.sector_bytes);
        let total = (plan.len() as u64)
            .checked_mul(width)
            .ok_or_else(|| Error::Invalid("conditional payload length overflows".into()))?;
        let spool_path = std::env::temp_dir().join("flashrill-conditional-input");
        let mut spool = fsutil::anonymous_scratch(fsutil::parent(&spool_path))?;
        let actual = std::io::copy(&mut input.take(total + 1), &mut spool)
            .map_err(|e| Error::io("spool conditional input", &spool_path, e))?;
        if actual != total {
            return Err(Error::Invalid(format!(
                "stream must contain exactly {total} bytes for {} targets; observed {actual}",
                plan.len()
            )));
        }
        spool
            .seek(SeekFrom::Start(0))
            .map_err(|e| Error::io("rewind conditional spool", &spool_path, e))?;
        self.assemble_conditional(plan, DataInput::Stream(&mut spool))
    }

    /// Confirms the conditional plan is currently writable without reserving
    /// space or changing media. Reports the same conflicts as a rejected
    /// [`Controller::write_conditional`] but with no side effects.
    pub fn check_conditional(&self, plan: &[ConditionalTarget]) -> Result<()> {
        let session = self.load(false, 0)?;
        validate_conditional_targets(session.state.geometry, plan)?;
        session.detect_conflicts(plan)
    }

    /// Reads the current version of every conditional target under the shared
    /// device lock. Unmapped sectors show as `None`; the tuple also returns
    /// the committed LSN the observation refers to.
    pub fn scan_conditional(&self, lbas: &[u64]) -> Result<(u64, Vec<ConditionalTarget>)> {
        let session = self.load(false, 0)?;
        let mut targets = Vec::with_capacity(lbas.len());
        for &lba in lbas {
            if lba >= session.state.geometry.logical_sectors {
                return Err(Error::Invalid(format!(
                    "LBA {lba} exceeds {}",
                    session.state.geometry.logical_sectors
                )));
            }
            targets.push(ConditionalTarget {
                lba,
                version: session
                    .state
                    .mapping
                    .entry(lba)
                    .map(|entry| entry.logical_version),
            });
        }
        Ok((session.state.last_lsn, targets))
    }

    fn assemble_conditional(
        &self,
        plan: &[ConditionalTarget],
        source: DataInput<'_>,
    ) -> Result<WriteReceipt> {
        let mut session = self.load(true, 0)?;
        validate_conditional_targets(session.state.geometry, plan)?;
        if plan.is_empty() {
            return Ok(WriteReceipt {
                lsn: session.state.last_lsn,
                entries: Vec::new(),
                foreground_gc: None,
            });
        }
        session.reconcile()?;
        session.detect_conflicts(plan)?;
        write_conditional_sectors(session, plan, source)
    }

    pub fn trim(&self, start: u64, sectors: u64) -> Result<TrimReceipt> {
        let mut session = self.load(true, 0)?;
        let span = checked_span(session.state.geometry, start, sectors)?;
        if span.is_empty() {
            return Ok(TrimReceipt {
                lsn: session.state.last_lsn,
                start,
                sectors,
                removed: 0,
            });
        }
        session.reconcile()?;
        let removed = session.state.mapping.resolve_span(span).count() as u32;
        let lsn = if removed == 0 {
            session.state.last_lsn
        } else {
            session.append(Record::Trim {
                start,
                count: sectors,
                removed,
            })?
        };
        Ok(TrimReceipt {
            lsn,
            start,
            sectors,
            removed,
        })
    }

    pub fn read(&self, start: u64, sectors: u64, out: &mut impl Write) -> Result<ReadReceipt> {
        self.pin_read()?.read(start, sectors, out)
    }

    pub fn pin_read(&self) -> Result<ReadView<'_>> {
        Ok(ReadView {
            session: self.load(false, 0)?,
        })
    }

    pub fn read_file(&self, start: u64, sectors: u64, output: &Path) -> Result<ReadReceipt> {
        let root = self
            .root()
            .canonicalize()
            .map_err(|e| Error::io("resolve device root", self.root(), e))?;
        let parent = fsutil::parent(output);
        let directory = parent
            .canonicalize()
            .map_err(|e| Error::io("resolve output directory", parent, e))?;
        if directory.starts_with(root) {
            return Err(Error::Invalid(
                "named output must be outside device root".into(),
            ));
        }
        let mut draft = Draft::new(output)?;
        let receipt = self.read(start, sectors, &mut draft.file)?;
        draft.sync()?;
        draft.publish(output)?;
        Ok(receipt)
    }

    pub fn map(&self, start: u64, sectors: u64) -> Result<Vec<MapEntry>> {
        self.pin_read()?.map(start, sectors)
    }

    pub fn verify(&self) -> Result<VerifyReport> {
        let session = self.load(false, 0)?;
        let mut damaged = Vec::new();
        let mut valid = 0;
        for entry in session.state.mapping.entries() {
            match session.read_entry(entry) {
                Ok(_) => valid += 1,
                Err(failure) => damaged.push(failure.to_string()),
            }
        }
        Ok(VerifyReport {
            lsn: session.state.last_lsn,
            mapped: valid + damaged.len(),
            valid,
            damaged,
        })
    }
}

pub(super) fn write_span(geometry: Geometry, start: u64, count: u64) -> Result<Range<u64>> {
    if count > MAX_BATCH_SECTORS as u64 {
        return Err(Error::Invalid(format!(
            "request exceeds {MAX_BATCH_SECTORS} sectors"
        )));
    }
    checked_span(geometry, start, count)
}

fn write_sectors(
    mut session: Session<'_>,
    span: Range<u64>,
    input: &mut impl Read,
) -> Result<WriteReceipt> {
    if span.is_empty() {
        return Ok(WriteReceipt {
            lsn: session.state.last_lsn,
            entries: Vec::new(),
            foreground_gc: None,
        });
    }
    session.reconcile()?;
    let count = (span.end - span.start) as usize;
    let mut placement = session.placement()?;
    let mut foreground_gc = None;
    if let Some(plan) = session.host_gc_plan(&placement, count) {
        foreground_gc = Some(session.execute_gc(&placement, plan)?);
        placement = session.placement()?;
    }
    let targets = placement.reserve(count, Pool::Host)?;
    let mut entries = Vec::with_capacity(count);
    let mut sector = vec![0; session.state.geometry.sector_bytes as usize];
    for (lba, target) in span.zip(targets) {
        input
            .read_exact(&mut sector)
            .map_err(|e| Error::io("read staged input", Path::new("<input>"), e))?;
        entries.push(session.program(lba, target, &sector, Origin::Host)?);
    }
    let lsn = session.publish(&entries, Origin::Host)?;
    Ok(WriteReceipt {
        lsn,
        entries,
        foreground_gc,
    })
}

enum DataInput<'a> {
    Memory(&'a [u8]),
    Stream(&'a mut dyn Read),
}

impl DataInput<'_> {
    fn next_sector(&mut self, width: usize) -> Result<Vec<u8>> {
        let mut sector = vec![0; width];
        match self {
            Self::Memory(data) => {
                if data.len() < width {
                    return Err(Error::Invalid(format!(
                        "conditional payload ended with {} bytes short of one sector",
                        width - data.len()
                    )));
                }
                let (head, tail) = data.split_at(width);
                *data = tail;
                sector.copy_from_slice(head);
            }
            Self::Stream(stream) => stream
                .read_exact(&mut sector)
                .map_err(|e| Error::io("read staged input", Path::new("<input>"), e))?,
        }
        Ok(sector)
    }
}

fn validate_conditional_targets(geometry: Geometry, plan: &[ConditionalTarget]) -> Result<()> {
    if plan.len() > MAX_BATCH_SECTORS {
        return Err(Error::Invalid(format!(
            "conditional batch exceeds {MAX_BATCH_SECTORS} sectors"
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    for target in plan {
        if target.lba >= geometry.logical_sectors {
            return Err(Error::Invalid(format!(
                "LBA {} exceeds {}",
                target.lba, geometry.logical_sectors
            )));
        }
        if target.version == Some(0) {
            return Err(Error::Invalid(format!(
                "LBA {} cannot expect version 0",
                target.lba
            )));
        }
        if !seen.insert(target.lba) {
            return Err(Error::Invalid(format!(
                "conditional batch repeats LBA {}",
                target.lba
            )));
        }
    }
    Ok(())
}

impl Session<'_> {
    /// Compares each observed version to the committed mapping behind the
    /// exclusive lock. Relocation preserves a version, so a physically moved
    /// target still matches; an overwrite, a TRIM or an erase changes it.
    pub fn detect_conflicts(&self, plan: &[ConditionalTarget]) -> Result<()> {
        let conflicts: Vec<_> = plan
            .iter()
            .filter_map(|target| {
                let actual = self
                    .state
                    .mapping
                    .entry(target.lba)
                    .map(|entry| entry.logical_version);
                (actual != target.version).then_some(VersionConflict {
                    lba: target.lba,
                    expected: target.version,
                    actual,
                })
            })
            .collect();
        if conflicts.is_empty() {
            Ok(())
        } else {
            Err(Error::Conflict { conflicts })
        }
    }
}

fn write_conditional_sectors(
    mut session: Session<'_>,
    plan: &[ConditionalTarget],
    mut input: DataInput<'_>,
) -> Result<WriteReceipt> {
    let count = plan.len();
    let mut placement = session.placement()?;
    let mut foreground_gc = None;
    if let Some(selected) = session.host_gc_plan(&placement, count) {
        foreground_gc = Some(session.execute_gc(&placement, selected)?);
        placement = session.placement()?;
    }
    let targets = placement.reserve(count, Pool::Host)?;
    let width = session.state.geometry.sector_bytes as usize;
    let mut entries = Vec::with_capacity(count);
    for (target, address) in plan.iter().zip(targets) {
        let data = input.next_sector(width)?;
        entries.push(session.program(target.lba, address, &data, Origin::Host)?);
    }
    let lsn = session.publish(&entries, Origin::Host)?;
    Ok(WriteReceipt {
        lsn,
        entries,
        foreground_gc,
    })
}

fn read_span(session: &Session<'_>, span: Range<u64>, out: &mut impl Write) -> Result<ReadReceipt> {
    let before = session.image.activity();
    let width = u64::from(session.state.geometry.sector_bytes);
    let mut cursor = span.start;
    let mut mapped = 0;
    let zeros = [0; 64 * 1024];
    let output = Path::new("<output>");
    for entry in session.state.mapping.resolve_span(span.clone()) {
        zero_fill(out, (entry.lba - cursor) * width, &zeros)?;
        let (_, data) = session.read_entry(entry)?;
        out.write_all(&data)
            .map_err(|e| Error::io("write sector output", output, e))?;
        cursor = entry.lba + 1;
        mapped += 1;
    }
    zero_fill(out, (span.end - cursor) * width, &zeros)?;
    let sectors = span.end - span.start;
    Ok(ReadReceipt {
        lsn: session.state.last_lsn,
        start: span.start,
        sectors,
        mapped,
        bytes: sectors * width,
        physical: session.image.activity().since(before),
    })
}

fn zero_fill(output: &mut impl Write, mut bytes: u64, zeros: &[u8]) -> Result<()> {
    while bytes > 0 {
        let n = bytes.min(zeros.len() as u64);
        output
            .write_all(&zeros[..n as usize])
            .map_err(|e| Error::io("write sparse output", Path::new("<output>"), e))?;
        bytes -= n;
    }
    Ok(())
}
