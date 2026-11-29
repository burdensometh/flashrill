use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil::Draft;
use crate::mapping::MapEntry;
use crate::media::Layout;
use crate::telemetry::Counters;
use crate::{Error, Result};

use super::{BadReason, BlockState, Health, State};

const MAGIC: &[u8; 8] = b"FRCKPT1\0";
const MIN_BYTES: usize = 40;
const MAX_BYTES: usize = 96 * 1024 * 1024;

pub(crate) fn save_checkpoint(path: &Path, identity: [u8; 16], state: &State) -> Result<Draft> {
    if !state.programs.is_empty()
        || state
            .blocks
            .iter()
            .any(|b| matches!(b.health, Health::Erasing(_)))
    {
        return Err(Error::Invalid(
            "checkpoint requires reconciled programs and erases".into(),
        ));
    }
    let mut body = Encode::default();
    body.u64(state.last_lsn);
    body.count(state.blocks.len())?;
    for block in &state.blocks {
        body.u64(block.erase_count);
        body.u8(match block.health {
            Health::Ready => 0,
            Health::Retired(BadReason::Factory) => 1,
            Health::Retired(BadReason::Operator) => 2,
            Health::Retired(BadReason::Endurance) => 3,
            Health::Erasing(_) => unreachable!("checked pending erase"),
        });
        body.u64(block.bad_lsn.unwrap_or(0));
    }
    body.count(state.mapping.len())?;
    for entry in state.mapping.entries() {
        entry.encode(&mut body);
    }
    state.counters.encode(&mut body);

    let mut out = Encode::default();
    out.bytes(MAGIC);
    out.bytes(&identity);
    out.count(body.0.len())?;
    out.bytes(&body.0);
    let crc = crc32c(&out.0);
    out.u32(crc);
    if out.0.len() > MAX_BYTES {
        return Err(Error::Invalid("checkpoint exceeds v1 limit".into()));
    }
    let mut draft = Draft::new(path)?;
    draft.write(&out.0)?;
    draft.sync()?;
    Ok(draft)
}

pub(crate) fn load_checkpoint(path: &Path, identity: [u8; 16], layout: &Layout) -> Result<State> {
    let file = File::open(path).map_err(|e| Error::io("open checkpoint", path, e))?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io("read checkpoint", path, e))?;
    if !(MIN_BYTES..=MAX_BYTES).contains(&bytes.len()) {
        return Err(Error::Corrupt("checkpoint size outside v1 bounds".into()));
    }
    let end = bytes.len() - 4;
    let crc = u32::from_le_bytes(bytes[end..].try_into().unwrap());
    if crc32c(&bytes[..end]) != crc {
        return Err(Error::Corrupt("checkpoint CRC32C mismatch".into()));
    }
    let mut head = Decode::new(&bytes[..end], "checkpoint header");
    if head.bytes(8)? != MAGIC || head.bytes(16)? != identity {
        return Err(head.invalid("checkpoint format or device identity mismatch"));
    }
    let length = head.u32()? as usize;
    let mut input = Decode::new(head.bytes(length)?, "checkpoint payload");
    head.finish()?;

    let mut state = State::blank(layout.clone());
    state.last_lsn = input.u64()?;
    let saved = input.count(layout.blocks as usize, 17)?;
    if saved < layout.base_blocks() as usize || saved > layout.blocks as usize {
        return Err(input.invalid("incorrect block count"));
    }
    for slot in &mut state.blocks[..saved] {
        *slot = block(&mut input, layout, state.last_lsn)?;
    }
    // An expansion appends erased blocks after the checkpoint was written.
    // They start ready at epoch zero; factory bad entries come from the
    // layout descriptor that commits the expansion.
    for (index, slot) in state.blocks.iter_mut().enumerate().skip(saved) {
        if layout.factory_bad().contains(&(index as u32)) {
            slot.health = Health::Retired(BadReason::Factory);
            slot.bad_lsn = Some(0);
        }
    }
    let count = input.count(layout.logical_sectors as usize, 40)?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let entry = MapEntry::decode(&mut input)?;
        if !layout.supports(entry.address)
            || entry.lba >= layout.logical_sectors
            || entry.logical_version == 0
            || entry.logical_version > entry.program_id
            || entry.program_id > state.last_lsn
        {
            return Err(input.invalid("invalid checkpoint mapping"));
        }
        let block = state.blocks[entry.address.block as usize];
        if block.epoch != entry.address.epoch || block.health != Health::Ready {
            return Err(input.invalid("checkpoint mapping references invalid block state"));
        }
        entries.push(entry);
    }
    state.mapping.apply_batch(&entries)?;
    state.counters = Counters::decode(&mut input, layout.sector_bytes, &state.blocks)?;
    input.finish()?;
    Ok(state)
}

fn block(input: &mut Decode<'_>, layout: &Layout, lsn: u64) -> Result<BlockState> {
    let erases = input.u64()?;
    let health = match input.u8()? {
        0 => Health::Ready,
        1 => Health::Retired(BadReason::Factory),
        2 => Health::Retired(BadReason::Operator),
        3 => Health::Retired(BadReason::Endurance),
        _ => return Err(input.invalid("unknown checkpoint block health")),
    };
    let bad = input.u64()?;
    let bad_lsn = match health {
        Health::Ready if bad == 0 && erases < layout.erase_limit => None,
        Health::Retired(BadReason::Factory) if bad == 0 && erases == 0 => Some(0),
        Health::Retired(BadReason::Operator)
            if bad > 0 && bad <= lsn && erases < layout.erase_limit =>
        {
            Some(bad)
        }
        Health::Retired(BadReason::Endurance)
            if bad > 0 && bad <= lsn && erases == layout.erase_limit =>
        {
            Some(bad)
        }
        _ => return Err(input.invalid("checkpoint health, wear and retirement evidence disagree")),
    };
    Ok(BlockState {
        epoch: erases,
        erase_count: erases,
        health,
        bad_lsn,
    })
}
