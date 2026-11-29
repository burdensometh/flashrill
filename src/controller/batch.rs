use std::collections::BTreeMap;
use std::io::Write;
use std::ops::Range;
use std::path::Path;

use crate::journal::{BatchReceipt, Origin, Record, State};
use crate::mapping::{checked_span, MapEntry, TrimRange, MAX_BATCH_SECTORS, MAX_BATCH_TOKEN};
use crate::reclaim::MaintenanceReport;
use crate::{Controller, Error, Result};

/// One staged action inside an open batch. Actions apply in call order, so a
/// later write or discard supersedes an earlier one for the same sector.
#[derive(Clone, Debug)]
enum Staged {
    Write { lba: u64, data: Vec<u8> },
    Trim { start: u64, sectors: u64 },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchCommitReceipt {
    pub token: String,
    pub lsn: u64,
    pub maps: Vec<MapEntry>,
    pub trims: Vec<TrimRange>,
    pub foreground_gc: Option<MaintenanceReport>,
    /// True when this token was already durable, so this call published
    /// nothing and programmed no page. Repeated confirmation is safe.
    pub replayed: bool,
}

impl BatchCommitReceipt {
    fn from_durable(receipt: &BatchReceipt) -> Self {
        Self {
            token: receipt.token.clone(),
            lsn: receipt.lsn,
            maps: receipt.maps.clone(),
            trims: receipt.trims.clone(),
            foreground_gc: None,
            replayed: true,
        }
    }
}

/// An open transaction against one device handle.
///
/// Writes and discards are staged in memory. The handle that issued them reads
/// its own staged view through [`Batch::read`], while every other open handle
/// keeps reading the committed mapping until
/// [`commit_batch`](Controller::commit_batch) publishes the barrier. Dropping
/// the value abandons the staged work without touching the device.
pub struct Batch {
    controller: Controller,
    token: String,
    staged: Vec<Staged>,
}

impl Batch {
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Stages one sector write. Nothing is programmed until the barrier.
    pub fn write(&mut self, lba: u64, data: &[u8]) -> Result<()> {
        let session = self.controller.load(false, 0)?;
        let geometry = session.state.geometry;
        if data.len() != geometry.sector_bytes as usize {
            return Err(Error::Invalid(format!(
                "batch sector must be exactly {} bytes",
                geometry.sector_bytes
            )));
        }
        checked_span(session.state.geometry, lba, 1)?;
        self.reserve_action()?;
        self.staged.push(Staged::Write {
            lba,
            data: data.to_vec(),
        });
        Ok(())
    }

    /// Stages a discard of `sectors` beginning at `start`.
    pub fn trim(&mut self, start: u64, sectors: u64) -> Result<()> {
        let session = self.controller.load(false, 0)?;
        checked_span(session.state.geometry, start, sectors)?;
        if sectors == 0 {
            return Ok(());
        }
        self.reserve_action()?;
        self.staged.push(Staged::Trim { start, sectors });
        Ok(())
    }

    /// Reads through the staged overlay. Sectors written or discarded in this
    /// batch are visible here; untouched sectors come from the committed map.
    /// Other handles see only the committed map until the barrier commits.
    pub fn read(&self, start: u64, sectors: u64, out: &mut impl Write) -> Result<u64> {
        let session = self.controller.load(false, 0)?;
        let geometry = session.state.geometry;
        let span = checked_span(geometry, start, sectors)?;
        let pieces = self.overlay(&session.state, span.clone());
        let width = u64::from(geometry.sector_bytes);
        let zeros = [0; 64 * 1024];
        let mut cursor = span.start;
        for (lba, piece) in pieces {
            if lba > cursor {
                write_zeros(out, (lba - cursor) * width, &zeros)?;
            }
            match piece {
                Piece::Zero => write_zeros(out, width, &zeros)?,
                Piece::Committed(entry) => {
                    let (_, data) = session.read_entry(entry)?;
                    out.write_all(&data).map_err(|e| output_error(e))?;
                }
                Piece::Staged(data) => out.write_all(data).map_err(|e| output_error(e))?,
            }
            cursor = lba + 1;
        }
        if cursor < span.end {
            write_zeros(out, (span.end - cursor) * width, &zeros)?;
        }
        Ok(sectors * width)
    }

    /// Returns the committed bytes an overlay did not supersede, or `None`
    /// for a sector the batch discards.
    pub fn read_sector(&self, lba: u64) -> Result<Option<Vec<u8>>> {
        let session = self.controller.load(false, 0)?;
        checked_span(session.state.geometry, lba, 1)?;
        Ok(
            match self.overlay(&session.state, lba..lba + 1).remove(&lba) {
                Some(Piece::Staged(data)) => Some(data.to_vec()),
                Some(Piece::Zero) => None,
                Some(Piece::Committed(entry)) => Some(session.read_entry(entry)?.1),
                None => Some(vec![0; session.state.geometry.sector_bytes as usize]),
            },
        )
    }

    fn overlay<'a>(&'a self, state: &'a State, span: Range<u64>) -> BTreeMap<u64, Piece<'a>> {
        let mut pieces: BTreeMap<u64, Piece<'a>> = state
            .mapping
            .resolve_span(span.clone())
            .map(|entry| (entry.lba, Piece::Committed(entry)))
            .collect();
        for action in &self.staged {
            match action {
                Staged::Write { lba, data } if span.contains(lba) => {
                    pieces.insert(*lba, Piece::Staged(data));
                }
                Staged::Trim { start, sectors } => {
                    let end = *start + *sectors;
                    let low = (*start).max(span.start);
                    let high = end.min(span.end);
                    for (_, piece) in pieces.range_mut(low..high) {
                        *piece = Piece::Zero;
                    }
                }
                _ => {}
            }
        }
        pieces
    }

    fn reserve_action(&self) -> Result<()> {
        if self.staged.len() >= MAX_BATCH_SECTORS {
            return Err(Error::Invalid(format!(
                "batch exceeds {MAX_BATCH_SECTORS} staged actions"
            )));
        }
        Ok(())
    }
}

enum Piece<'a> {
    Committed(MapEntry),
    Zero,
    Staged(&'a [u8]),
}

impl Controller {
    /// Opens an in-memory batch. Nothing is programmed or journaled until the
    /// barrier commits it, so an abandoned batch costs no media wear.
    pub fn begin_batch(&self, token: impl Into<String>) -> Result<Batch> {
        let token = token.into();
        check_token(&token)?;
        let session = self.load(false, 0)?;
        if let Some(receipt) = session.state.batch(&token) {
            return Err(Error::Invalid(format!(
                "batch token {token:?} was already committed at LSN {}; confirm it instead",
                receipt.lsn
            )));
        }
        if !session.state.programs.is_empty() {
            return Err(Error::Invalid(
                "device has unresolved program intents; recover before beginning a batch".into(),
            ));
        }
        Ok(Batch {
            controller: self.clone(),
            token,
            staged: Vec::new(),
        })
    }

    /// Publishes the staged writes and discards in one durable barrier.
    ///
    /// Every page is programmed and its program receipt synced before the
    /// single `BatchCommit` journal frame. Other handles keep reading committed
    /// values until that frame lands. After a crash the batch is entirely old
    /// or entirely new: the commit frame carries both the mappings and the
    /// discards, and read recovery applies it or not as a unit.
    ///
    /// Re-using a token that is already durable returns its original receipt
    /// (with `replayed` set) and programs nothing, so a lost barrier
    /// acknowledgment can be retried safely.
    pub fn commit_batch(&self, batch: Batch) -> Result<BatchCommitReceipt> {
        check_token(&batch.token)?;
        let mut session = self.load(true, 0)?;
        if let Some(receipt) = session.state.batch(&batch.token).cloned() {
            check_replay_matches(&receipt, &batch.staged, session.state.geometry)?;
            return Ok(BatchCommitReceipt::from_durable(&receipt));
        }
        if batch.staged.is_empty() {
            return Err(Error::Invalid("batch has no staged actions".into()));
        }
        session.reconcile()?;
        if let Some(receipt) = session.state.batch(&batch.token).cloned() {
            check_replay_matches(&receipt, &batch.staged, session.state.geometry)?;
            return Ok(BatchCommitReceipt::from_durable(&receipt));
        }

        let collapsed = Collapsed::fold(&batch.staged, session.state.geometry)?;
        let trims = collapsed.trim_ranges(&session.state)?;
        let requested = collapsed.writes.len();

        let mut placement = session.placement()?;
        let mut foreground_gc = None;
        if let Some(plan) = session.host_gc_plan(&placement, requested) {
            foreground_gc = Some(session.execute_gc(&placement, plan)?);
            placement = session.placement()?;
        }
        let targets = placement.reserve(requested, crate::allocator::Pool::Host)?;

        let mut maps = Vec::with_capacity(requested);
        for ((lba, data), target) in collapsed.writes.iter().zip(targets) {
            maps.push(session.program(*lba, target, data, Origin::Host)?);
        }
        let detail = format!("token={}", batch.token);
        session
            .fault
            .hit(crate::Boundary::BeforeBatchCommit, &detail)?;
        let lsn = session.append(Record::BatchCommit {
            token: batch.token.clone(),
            maps: maps.clone(),
            trims: trims.clone(),
        })?;
        session.fault.hit(
            crate::Boundary::AfterBatchCommit,
            &format!("{detail} lsn={lsn}"),
        )?;
        Ok(BatchCommitReceipt {
            token: batch.token,
            lsn,
            maps,
            trims,
            foreground_gc,
            replayed: false,
        })
    }

    /// Reads the durable receipt for a batch token without mutating the device.
    /// A caller that lost the barrier acknowledgment can confirm the outcome
    /// here as many times as it likes; no page is ever programmed again.
    pub fn confirm_batch(&self, token: &str) -> Result<Option<BatchCommitReceipt>> {
        check_token(token)?;
        let session = self.load(false, 0)?;
        Ok(session
            .state
            .batch(token)
            .map(BatchCommitReceipt::from_durable))
    }

    /// Reads the committed span, for comparison with an open batch. This never
    /// observes staged batch data.
    pub fn committed_snapshot(&self, start: u64, sectors: u64) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.read(start, sectors, &mut out)?;
        Ok(out)
    }
}

/// Final per-sector outcome of an ordered action list.
struct Collapsed<'a> {
    writes: BTreeMap<u64, &'a [u8]>,
    trims: BTreeMap<u64, u64>,
}

impl<'a> Collapsed<'a> {
    fn fold(actions: &'a [Staged], geometry: crate::Geometry) -> Result<Self> {
        let mut result = Self {
            writes: BTreeMap::new(),
            trims: BTreeMap::new(),
        };
        for action in actions {
            match action {
                Staged::Write { lba, data } => {
                    result.writes.insert(*lba, data.as_slice());
                    remove_point(&mut result.trims, *lba);
                }
                Staged::Trim { start, sectors } => {
                    let end = *start + *sectors;
                    checked_span(geometry, *start, *sectors)?;
                    let dropped: Vec<u64> = result
                        .writes
                        .range(*start..end)
                        .map(|(&lba, _)| lba)
                        .collect();
                    for lba in dropped {
                        result.writes.remove(&lba);
                    }
                    add_interval(&mut result.trims, *start, *sectors);
                }
            }
        }
        if result.writes.len() > MAX_BATCH_SECTORS || result.trims.len() > MAX_BATCH_SECTORS {
            return Err(Error::Invalid(format!(
                "batch final state exceeds {MAX_BATCH_SECTORS} ranges"
            )));
        }
        Ok(result)
    }

    /// Counts what the discards remove from the committed map before the
    /// barrier. Finally written sectors are already excluded from the ranges.
    fn trim_ranges(&self, state: &State) -> Result<Vec<TrimRange>> {
        self.trims
            .iter()
            .map(|(&start, &sectors)| {
                let span = checked_span(state.geometry, start, sectors)?;
                let removed = state.mapping.resolve_span(span).count() as u32;
                Ok(TrimRange {
                    start,
                    sectors,
                    removed,
                })
            })
            .collect()
    }
}

fn add_interval(map: &mut BTreeMap<u64, u64>, start: u64, sectors: u64) {
    let mut low = start;
    let mut high = start + sectors;
    let hits: Vec<(u64, u64)> = map
        .range(..=high)
        .filter(|(&key, &length)| key + length >= low)
        .map(|(&key, &length)| (key, length))
        .collect();
    for (key, length) in hits {
        map.remove(&key);
        low = low.min(key);
        high = high.max(key + length);
    }
    map.insert(low, high - low);
}

fn remove_point(map: &mut BTreeMap<u64, u64>, lba: u64) {
    let containing = map
        .range(..=lba)
        .next_back()
        .map(|(&key, &length)| (key, length))
        .filter(|&(key, length)| lba < key + length);
    let Some((key, length)) = containing else {
        return;
    };
    map.remove(&key);
    if key < lba {
        map.insert(key, lba - key);
    }
    if lba + 1 < key + length {
        map.insert(lba + 1, key + length - lba - 1);
    }
}

/// A retry of a committed token must describe the same logical change. The
/// physical addresses and versions are fixed by the first commitment, so only
/// the surviving written LBAs and the discarded intervals are compared.
fn check_replay_matches(
    receipt: &BatchReceipt,
    staged: &[Staged],
    geometry: crate::Geometry,
) -> Result<()> {
    let collapsed = Collapsed::fold(staged, geometry)?;
    let same_writes = collapsed.writes.len() == receipt.maps.len()
        && collapsed
            .writes
            .keys()
            .zip(receipt.maps.iter())
            .all(|(lba, entry)| *lba == entry.lba);
    let mut replay_trims: Vec<(u64, u64)> = collapsed
        .trims
        .iter()
        .map(|(&start, &len)| (start, len))
        .collect();
    let mut durable_trims: Vec<(u64, u64)> = receipt
        .trims
        .iter()
        .map(|trim| (trim.start, trim.sectors))
        .collect();
    replay_trims.sort_unstable();
    durable_trims.sort_unstable();
    if !same_writes || replay_trims != durable_trims {
        return Err(Error::Invalid(format!(
            "batch token {:?} was already committed with different changes",
            receipt.token
        )));
    }
    Ok(())
}

fn check_token(token: &str) -> Result<()> {
    if token.is_empty() || token.len() > MAX_BATCH_TOKEN {
        return Err(Error::Invalid(format!(
            "batch token must be 1..={MAX_BATCH_TOKEN} bytes"
        )));
    }
    if !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(Error::Invalid(
            "batch token must be printable ASCII without spaces".into(),
        ));
    }
    Ok(())
}

fn write_zeros(out: &mut impl Write, mut bytes: u64, zeros: &[u8]) -> Result<()> {
    while bytes > 0 {
        let n = bytes.min(zeros.len() as u64);
        out.write_all(&zeros[..n as usize]).map_err(output_error)?;
        bytes -= n;
    }
    Ok(())
}

fn output_error(e: std::io::Error) -> Error {
    Error::io("write batch output", Path::new("<batch>"), e)
}
