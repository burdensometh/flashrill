use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil::{self, Draft};
use crate::{Boundary, Checkpoint, Error, Result};

use super::{Record, State};

const MAGIC: &[u8; 8] = b"FRLOG1\0\0";
const FRAME: &[u8; 4] = b"FRJ1";
const FOOT: &[u8; 4] = b"FRJE";
const HEADER_LEN: usize = 36;
const FRAME_HEADER: usize = 24;
const FRAME_FOOT: usize = 12;
const MAX_PAYLOAD: usize = 1024 * 1024;
const MAX_TRACE: usize = 10_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct JournalInfo {
    pub checkpoint_lsn: u64,
    pub journal_base_lsn: u64,
    pub last_lsn: u64,
    pub valid_bytes: u64,
    pub tail_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TraceEntry {
    pub lsn: u64,
    pub offset: u64,
    pub event: &'static str,
    pub detail: String,
}

pub(crate) struct Journal {
    path: PathBuf,
    file: File,
    pub info: JournalInfo,
    pub trace: VecDeque<TraceEntry>,
}

impl Journal {
    pub fn create(path: &Path, identity: [u8; 16]) -> Result<()> {
        let mut file = fsutil::write_new(path)?;
        file.write_all(&header(identity, 0))
            .and_then(|()| file.sync_all())
            .map_err(|e| Error::io("write journal header", path, e))
    }

    pub fn recover(
        path: &Path,
        identity: [u8; 16],
        state: &mut State,
        writable: bool,
        trace_limit: usize,
    ) -> Result<Self> {
        if trace_limit > MAX_TRACE {
            return Err(Error::Invalid(format!("trace limit exceeds {MAX_TRACE}")));
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(path)
            .map_err(|e| Error::io("open journal", path, e))?;
        let length = file
            .metadata()
            .map_err(|e| Error::io("inspect journal length", path, e))?
            .len();
        if length < HEADER_LEN as u64 {
            return Err(Error::Corrupt("short journal header".into()));
        }
        let mut header_bytes = [0; HEADER_LEN];
        read(&mut file, path, &mut header_bytes)?;
        let mut input = Decode::new(&header_bytes, "journal header");
        if input.bytes(8)? != MAGIC || input.bytes(16)? != identity {
            return Err(input.invalid("journal format or device identity mismatch"));
        }
        let base = input.u64()?;
        if input.u32()? != crc32c(&header_bytes[..HEADER_LEN - 4]) || base > state.last_lsn {
            return Err(input.invalid("invalid CRC32C or missing checkpoint prefix"));
        }
        let checkpoint_lsn = state.last_lsn;
        let mut pos = HEADER_LEN as u64;
        let mut last = base;
        let mut trace = VecDeque::new();
        while let Some((lsn, record, bytes)) = read_frame(&mut file, path, length, pos)? {
            if last.checked_add(1) != Some(lsn) {
                return Err(Error::Corrupt(format!(
                    "noncontiguous journal prefix at byte {pos}"
                )));
            }
            last = lsn;
            if trace_limit > 0 {
                if trace.len() == trace_limit {
                    trace.pop_front();
                }
                trace.push_back(TraceEntry {
                    lsn,
                    offset: pos,
                    event: record.name(),
                    detail: record.describe(),
                });
            }
            if lsn > checkpoint_lsn {
                state.apply(lsn, record)?;
            }
            pos += bytes;
        }
        if last < checkpoint_lsn {
            return Err(Error::Corrupt(
                "journal does not reach checkpoint LSN".into(),
            ));
        }
        let tail_bytes = length - pos;
        Ok(Self {
            path: path.into(),
            file,
            info: JournalInfo {
                checkpoint_lsn,
                journal_base_lsn: base,
                last_lsn: last,
                valid_bytes: pos,
                tail_bytes,
            },
            trace,
        })
    }

    pub fn normalize_tail(&mut self) -> Result<()> {
        if self.info.tail_bytes != 0 {
            self.file
                .set_len(self.info.valid_bytes)
                .and_then(|()| self.file.sync_all())
                .map_err(|e| Error::io("roll back journal tail", &self.path, e))?;
            self.info.tail_bytes = 0;
        }
        Ok(())
    }

    pub fn append(
        &mut self,
        state: &mut State,
        record: Record,
        fault: &dyn Checkpoint,
    ) -> Result<u64> {
        let lsn = state.next_lsn()?;
        let frame = make_frame(lsn, &record)?;
        let context = format!("lsn={lsn} kind={}", record.name());
        state.apply(lsn, record)?;
        let old_length = self.info.valid_bytes;
        self.file
            .seek(SeekFrom::Start(old_length))
            .and_then(|_| self.file.write_all(&frame))
            .map_err(|e| Error::io("append journal frame", &self.path, e))?;
        if let Err(error) = fault.hit(Boundary::BeforeJournalSync, &context) {
            self.file
                .set_len(old_length)
                .and_then(|()| self.file.sync_all())
                .map_err(|e| Error::io("roll back failed journal sync", &self.path, e))?;
            return Err(error);
        }
        self.file
            .sync_all()
            .map_err(|e| Error::io("sync journal frame", &self.path, e))?;
        self.info.last_lsn = lsn;
        self.info.valid_bytes += frame.len() as u64;
        Ok(lsn)
    }

    pub fn compact(&self, state: &State, identity: [u8; 16]) -> Result<()> {
        let mut draft = Draft::new(&self.path)?;
        draft.write(&header(identity, state.last_lsn))?;
        draft.sync()?;
        draft.publish(&self.path)
    }

    /// Replays the verified frames in `from..=to` without mutating device state.
    ///
    /// The window must stay inside the contiguous, checksum-verified journal
    /// prefix: `from` is at least the journal base LSN and `to` at most the
    /// last valid frame LSN. A torn or short tail is never reached because it
    /// lies beyond `last_lsn`.
    pub fn scan_range(&self, from: u64, to: u64) -> Result<Vec<(u64, Record)>> {
        if from < self.info.journal_base_lsn || to > self.info.last_lsn || from > to {
            return Err(Error::Corrupt(format!(
                "journal scan window [{from},{to}] escapes verified prefix [{},{}]",
                self.info.journal_base_lsn, self.info.last_lsn
            )));
        }
        let mut file = self
            .file
            .try_clone()
            .map_err(|e| Error::io("clone journal handle", &self.path, e))?;
        // A cloned handle shares the original cursor, which recovery left at the
        // end of the verified prefix; seek back to the first frame.
        file.seek(SeekFrom::Start(HEADER_LEN as u64))
            .map_err(|e| Error::io("rewind journal scan", &self.path, e))?;
        let length = self.info.valid_bytes;
        let mut pos = HEADER_LEN as u64;
        let mut lsn = self.info.journal_base_lsn;
        let mut frames = Vec::new();
        while lsn < to {
            let (next, record, size) = match read_frame(&mut file, &self.path, length, pos)? {
                Some(frame) => frame,
                None => break,
            };
            if lsn.checked_add(1) != Some(next) {
                return Err(Error::Corrupt(format!(
                    "noncontiguous journal prefix at byte {pos}"
                )));
            }
            lsn = next;
            pos += size;
            if lsn >= from {
                frames.push((lsn, record));
            }
        }
        if lsn < to {
            return Err(Error::Corrupt(format!(
                "journal scan did not reach committed LSN {to}"
            )));
        }
        Ok(frames)
    }
}

fn header(identity: [u8; 16], base: u64) -> Vec<u8> {
    let mut out = Encode::default();
    out.bytes(MAGIC);
    out.bytes(&identity);
    out.u64(base);
    let crc = crc32c(&out.0);
    out.u32(crc);
    out.0
}

fn read(file: &mut File, path: &Path, data: &mut [u8]) -> Result<()> {
    file.read_exact(data)
        .map_err(|e| Error::io("read journal", path, e))
}

fn make_frame(lsn: u64, record: &Record) -> Result<Vec<u8>> {
    let payload = record.encode()?;
    let mut out = Encode::default();
    out.bytes(FRAME);
    out.u32(payload.len() as u32);
    out.u64(lsn);
    let mut check = Encode::default();
    check.u64(lsn);
    check.bytes(&payload);
    out.u32(crc32c(&check.0));
    let header_crc = crc32c(&out.0);
    out.u32(header_crc);
    out.bytes(&payload);
    out.bytes(FOOT);
    out.u64(lsn);
    Ok(out.0)
}

fn read_frame(
    file: &mut File,
    path: &Path,
    total: u64,
    pos: u64,
) -> Result<Option<(u64, Record, u64)>> {
    if total - pos < FRAME_HEADER as u64 {
        return Ok(None);
    }
    let mut header = [0; FRAME_HEADER];
    read(file, path, &mut header)?;
    let mut input = Decode::new(&header, "frame header");
    if input.bytes(4)? != FRAME {
        return Err(Error::Corrupt(format!(
            "invalid journal frame at byte {pos}"
        )));
    }
    let bytes = input.u32()? as usize;
    let lsn = input.u64()?;
    let crc = input.u32()?;
    if input.u32()? != crc32c(&header[..FRAME_HEADER - 4]) {
        return Err(Error::Corrupt(format!(
            "frame header checksum mismatch at journal byte {pos}"
        )));
    }
    if bytes == 0 || bytes > MAX_PAYLOAD {
        return Err(Error::Corrupt(format!(
            "invalid payload length at journal byte {pos}"
        )));
    }
    let size = (bytes + FRAME_FOOT + FRAME_HEADER) as u64;
    if total - pos < size {
        return Ok(None);
    }
    let mut checksum_bytes = Vec::with_capacity(bytes + 8);
    checksum_bytes.extend_from_slice(&lsn.to_le_bytes());
    checksum_bytes.resize(bytes + 8, 0);
    read(file, path, &mut checksum_bytes[8..])?;
    let mut footer = [0; FRAME_FOOT];
    read(file, path, &mut footer)?;
    if &footer[..4] != FOOT || footer[4..] != lsn.to_le_bytes() || crc32c(&checksum_bytes) != crc {
        return Err(Error::Corrupt(format!(
            "invalid frame checksum or footer at journal byte {pos} (LSN {lsn})"
        )));
    }
    let record = Record::decode(&checksum_bytes[8..])?;
    Ok(Some((lsn, record, size)))
}
