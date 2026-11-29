use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil::Draft;
use crate::mapping::MapEntry;
use crate::telemetry::Counters;
use crate::{Error, Geometry, Result};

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
            Health::Quarantined(BadReason::Operator) => 4,
            Health::Quarantined(BadReason::Endurance) => 5,
            Health::Quarantined(BadReason::Factory) | Health::Erasing(_) => {
                unreachable!("checked invalid health")
            }
        });
        body.u64(block.bad_lsn.unwrap_or(0));
    }
    body.count(state.mapping.len())?;
    for entry in state.mapping.entries() {
        entry.encode(&mut body);
    }
    state.counters.encode(&mut body);
    // Quarantine evidence is optional so checkpoints written before quarantine
    // existed still decode. Legacy retired blocks simply have no entry, and
    // a device that never quarantined writes the original layout unchanged.
    if state
        .blocks
        .iter()
        .any(|block| block.quarantine_lsn.is_some())
    {
        let quarantined = state
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(block, state)| state.quarantine_lsn.map(|lsn| (block as u32, lsn)));
        body.count(
            state
                .blocks
                .iter()
                .filter(|b| b.quarantine_lsn.is_some())
                .count(),
        )?;
        for (block, lsn) in quarantined {
            body.u32(block);
            body.u64(lsn);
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
        return Err(Error::Invalid("checkpoint exceeds v1 limit".into()));
    }
    let mut draft = Draft::new(path)?;
    draft.write(&out.0)?;
    draft.sync()?;
    Ok(draft)
}

pub(crate) fn load_checkpoint(
    path: &Path,
    identity: [u8; 16],
    geometry: Geometry,
) -> Result<State> {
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

    let mut state = State::blank(geometry, &Default::default());
    state.last_lsn = input.u64()?;
    if input.count(geometry.blocks as usize, 17)? != geometry.blocks as usize {
        return Err(input.invalid("incorrect block count"));
    }
    for saved in &mut state.blocks {
        *saved = block(&mut input, geometry, state.last_lsn)?;
    }
    let count = input.count(geometry.logical_sectors as usize, 40)?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let entry = MapEntry::decode(&mut input)?;
        if !geometry.supports(entry.address)
            || entry.lba >= geometry.logical_sectors
            || entry.logical_version == 0
            || entry.logical_version > entry.program_id
            || entry.program_id > state.last_lsn
        {
            return Err(input.invalid("invalid checkpoint mapping"));
        }
        let block = state.blocks[entry.address.block as usize];
        if block.epoch != entry.address.epoch
            || !matches!(block.health, Health::Ready | Health::Quarantined(_))
        {
            return Err(input.invalid("checkpoint mapping references invalid block state"));
        }
        entries.push(entry);
    }
    state.mapping.apply_batch(&entries)?;
    state.counters = Counters::decode(&mut input, geometry, &state.blocks)?;
    if input.remaining() > 0 {
        let count = input.count(geometry.blocks as usize, 12)?;
        for _ in 0..count {
            let block = input.u32()?;
            let lsn = input.u64()?;
            let saved = state
                .blocks
                .get_mut(block as usize)
                .ok_or_else(|| input.invalid("quarantine evidence names an unknown block"))?;
            if saved.quarantine_lsn.is_some()
                || !matches!(saved.health, Health::Quarantined(_) | Health::Retired(_))
                || lsn == 0
                || lsn > state.last_lsn
            {
                return Err(input.invalid("quarantine evidence disagrees with block state"));
            }
            saved.quarantine_lsn = Some(lsn);
        }
    }
    input.finish()?;
    Ok(state)
}

fn block(input: &mut Decode<'_>, geometry: Geometry, lsn: u64) -> Result<BlockState> {
    let erases = input.u64()?;
    let health = match input.u8()? {
        0 => Health::Ready,
        1 => Health::Retired(BadReason::Factory),
        2 => Health::Retired(BadReason::Operator),
        3 => Health::Retired(BadReason::Endurance),
        4 => Health::Quarantined(BadReason::Operator),
        5 => Health::Quarantined(BadReason::Endurance),
        _ => return Err(input.invalid("unknown checkpoint block health")),
    };
    let bad = input.u64()?;
    let bad_lsn = match health {
        Health::Ready if bad == 0 && erases < geometry.erase_limit => None,
        Health::Quarantined(_) if bad == 0 && erases < geometry.erase_limit => None,
        Health::Retired(BadReason::Factory) if bad == 0 && erases == 0 => Some(0),
        Health::Retired(BadReason::Operator)
            if bad > 0 && bad <= lsn && erases < geometry.erase_limit =>
        {
            Some(bad)
        }
        Health::Retired(BadReason::Endurance)
            if bad > 0 && bad <= lsn && erases == geometry.erase_limit =>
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
        quarantine_lsn: None,
    })
}
