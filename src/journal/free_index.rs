use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil::Draft;
use crate::media::Slot;
use crate::{Error, Geometry, Result};

use super::State;

const MAGIC: &[u8; 8] = b"FRFREE1\0";
const MIN_BYTES: usize = 48;
const MAX_BYTES: usize = 96 * 1024 * 1024;

/// Slot class recorded per physical page in the checkpoint free index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IndexSlot {
    Erased = 0,
    Programmed = 1,
    Torn = 2,
}

impl IndexSlot {
    fn from_slot(slot: &Slot) -> Self {
        match slot {
            Slot::Erased => Self::Erased,
            Slot::Programmed(_) => Self::Programmed,
            Slot::Torn => Self::Torn,
        }
    }

    fn from_byte(byte: u8) -> Result<Self> {
        match byte {
            0 => Ok(Self::Erased),
            1 => Ok(Self::Programmed),
            2 => Ok(Self::Torn),
            _ => Err(Error::Corrupt(
                "free index contains an unknown slot class".into(),
            )),
        }
    }
}

/// Checkpoint-era inventory of every physical slot, grouped by block.
///
/// The index only describes media as observed while taking a checkpoint, when
/// no program or erase is outstanding. On a later open it stays authoritative
/// solely for blocks whose erase epoch is unchanged and which carry no
/// unresolved action; every other block is re-read from the media first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FreeIndex {
    pub checkpoint_lsn: u64,
    /// Erase epoch of each block when the index was captured.
    pub epochs: Vec<u64>,
    pub blocks: Vec<Vec<IndexSlot>>,
}

impl FreeIndex {
    pub fn save(
        path: &Path,
        identity: [u8; 16],
        geometry: Geometry,
        state: &State,
        slots: &[Vec<Slot>],
    ) -> Result<Draft> {
        if slots.len() != geometry.blocks as usize
            || slots
                .iter()
                .any(|block| block.len() != geometry.pages_per_block as usize)
        {
            return Err(Error::Corrupt(
                "free index scan does not match device geometry".into(),
            ));
        }
        let mut body = Encode::default();
        body.u64(state.last_lsn);
        body.u32(geometry.blocks);
        body.u32(geometry.pages_per_block);
        for block_state in &state.blocks {
            body.u64(block_state.epoch);
        }
        for block in slots {
            for slot in block {
                body.u8(IndexSlot::from_slot(slot) as u8);
            }
        }

        let mut out = Encode::default();
        out.bytes(MAGIC);
        out.bytes(&identity);
        out.count(body.0.len())?;
        out.bytes(&body.0);
        let crc = crc32c(&out.0);
        out.u32(crc);
        if out.0.len() > MAX_BYTES {
            return Err(Error::Invalid("free index exceeds v1 limit".into()));
        }
        let mut draft = Draft::new(path)?;
        draft.write(&out.0)?;
        draft.sync()?;
        Ok(draft)
    }

    /// Opens a free index. A missing file means the checkpoint predates the
    /// feature, which is ordinary: callers fall back to a complete media scan.
    /// A present but unreadable index is distrusted the same way rather than
    /// ever letting unconfirmed slots be treated as free.
    pub fn load(
        path: &Path,
        identity: [u8; 16],
        geometry: Geometry,
        checkpoint_lsn: u64,
    ) -> Result<Option<Self>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(Error::io("open free index", path, error)),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::io("read free index", path, e))?;
        if !(MIN_BYTES..=MAX_BYTES).contains(&bytes.len()) {
            return Ok(None);
        }
        let end = bytes.len() - 4;
        let crc = u32::from_le_bytes(bytes[end..].try_into().unwrap());
        if crc32c(&bytes[..end]) != crc {
            return Ok(None);
        }
        let mut head = Decode::new(&bytes[..end], "free index header");
        if head.bytes(8)? != MAGIC || head.bytes(16)? != identity {
            return Ok(None);
        }
        let length = head.u32()? as usize;
        let mut input = Decode::new(head.bytes(length)?, "free index payload");
        head.finish()?;

        let lsn = input.u64()?;
        let blocks = input.u32()?;
        let pages_per_block = input.u32()?;
        // An index from the current or an older checkpoint is acceptable: the
        // journal suffix after it is replayed, and per-block epoch matching
        // plus taint handling decide which blocks still trust the index.
        if lsn > checkpoint_lsn
            || blocks != geometry.blocks
            || pages_per_block != geometry.pages_per_block
        {
            return Ok(None);
        }
        let mut epochs = Vec::with_capacity(blocks as usize);
        for _ in 0..blocks {
            epochs.push(input.u64()?);
        }
        let mut index = Vec::with_capacity(blocks as usize);
        for _ in 0..blocks {
            let mut block = Vec::with_capacity(pages_per_block as usize);
            for _ in 0..pages_per_block {
                block.push(IndexSlot::from_byte(input.u8()?)?);
            }
            index.push(block);
        }
        input.finish()?;
        Ok(Some(Self {
            checkpoint_lsn: lsn,
            epochs,
            blocks: index,
        }))
    }
}

pub(crate) fn save(
    path: &Path,
    identity: [u8; 16],
    geometry: Geometry,
    state: &State,
    slots: &[Vec<Slot>],
) -> Result<Draft> {
    FreeIndex::save(path, identity, geometry, state, slots)
}

pub(crate) fn load(
    path: &Path,
    identity: [u8; 16],
    geometry: Geometry,
    checkpoint_lsn: u64,
) -> Result<Option<FreeIndex>> {
    FreeIndex::load(path, identity, geometry, checkpoint_lsn)
}
