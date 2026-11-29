use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use crate::allocator::Pool;
use crate::fsutil::{self, Draft};
use crate::journal::{Origin, Record};
use crate::mapping::{checked_span, MapEntry, MAX_BATCH_SECTORS};
use crate::media::IoActivity;
use crate::reclaim::{ForegroundMaintenance, MaintenanceBudget, MaintenanceReport};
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
    /// The single foreground GC step, retained for the original one-step API.
    pub foreground_gc: Option<MaintenanceReport>,
    /// Every budgeted maintenance step this write actually performed.
    pub foreground_maintenance: ForegroundMaintenance,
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
        self.write_within(start, data, MaintenanceBudget::legacy_single_step())
    }

    /// Programs a host span while capping foreground maintenance at `budget`.
    /// A zero budget still permits consuming already-erased host pages but
    /// forbids relocation and erases. If the budget cannot free enough pages,
    /// the whole write is rejected before any host page is programmed.
    pub fn write_within(
        &self,
        start: u64,
        data: &[u8],
        budget: MaintenanceBudget,
    ) -> Result<WriteReceipt> {
        let session = self.load(true, 0)?;
        let geometry = session.state.geometry;
        let width = geometry.sector_bytes as usize;
        if data.len() % width != 0 {
            return Err(Error::Invalid(format!(
                "payload is not a multiple of {width} sector bytes"
            )));
        }
        let span = write_span(geometry, start, (data.len() / width) as u64)?;
        write_sectors(session, span, &mut Cursor::new(data), budget)
    }

    /// Spools an exact-length input before issuing any physical actions.
    /// The spool is private to the call and consumes bounded memory.
    pub fn write_from(
        &self,
        start: u64,
        sectors: u64,
        input: &mut impl Read,
    ) -> Result<WriteReceipt> {
        self.write_from_within(
            start,
            sectors,
            input,
            MaintenanceBudget::legacy_single_step(),
        )
    }

    /// Streaming counterpart of [`write_within`](Self::write_within).
    pub fn write_from_within(
        &self,
        start: u64,
        sectors: u64,
        input: &mut impl Read,
        budget: MaintenanceBudget,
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
        write_sectors(session, span, &mut spool, budget)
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
    budget: MaintenanceBudget,
) -> Result<WriteReceipt> {
    if span.is_empty() {
        return Ok(WriteReceipt {
            lsn: session.state.last_lsn,
            entries: Vec::new(),
            foreground_gc: None,
            foreground_maintenance: ForegroundMaintenance::default(),
        });
    }
    session.reconcile()?;
    let count = (span.end - span.start) as usize;

    // Foreground maintenance runs only while host pages are short, and every
    // physical move/erase is charged against the caller's hard budget.
    let foreground_maintenance = session.foreground_maintenance(count, budget)?;

    // Final gate: after spending only confirmed erase capacity, the full range
    // must fit from already-erased host pages. If it does not, publish nothing.
    let placement = session.placement()?;
    if placement.available(Pool::Host) < count {
        let available = placement.available(Pool::Host);
        return Err(Error::NoSpace {
            requested: count,
            available,
            reserve: placement.inventory.reserve_pages,
        });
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
        foreground_gc: foreground_maintenance.first().cloned(),
        foreground_maintenance,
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
