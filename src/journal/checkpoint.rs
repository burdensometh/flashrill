use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil::Draft;
use crate::mapping::{checked_span, MapEntry, TrimRange, MAX_BATCH_SECTORS, MAX_BATCH_TOKEN};
use crate::telemetry::Counters;
use crate::{Error, Geometry, Result};

use super::{BadReason, BatchReceipt, BlockState, Health, State};

const MAGIC: &[u8; 8] = b"FRCKPT1\0";
const MIN_BYTES: usize = 40;
const MAX_BYTES: usize = 96 * 1024 * 1024;
const MAX_BATCHES: usize = 1_000_000;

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
    body.count(state.batches.len())?;
    for receipt in state.batches.values() {
        body.count(receipt.token.len())?;
        body.bytes(receipt.token.as_bytes());
        body.u64(receipt.lsn);
        body.count(receipt.maps.len())?;
        for entry in &receipt.maps {
            entry.encode(&mut body);
        }
        body.count(receipt.trims.len())?;
        for trim in &receipt.trims {
            trim.encode(&mut body);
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
        if block.epoch != entry.address.epoch || block.health != Health::Ready {
            return Err(input.invalid("checkpoint mapping references invalid block state"));
        }
        entries.push(entry);
    }
    state.mapping.apply_batch(&entries)?;
    state.counters = Counters::decode(&mut input, geometry, &state.blocks)?;
    if input.remaining() != 0 {
        state.batches = decode_batches(&mut input, geometry, state.last_lsn)?;
    }
    input.finish()?;
    Ok(state)
}

fn decode_batches(
    input: &mut Decode<'_>,
    geometry: Geometry,
    last_lsn: u64,
) -> Result<std::collections::BTreeMap<String, BatchReceipt>> {
    let count = input.count(MAX_BATCHES, 16)?;
    let mut batches = std::collections::BTreeMap::new();
    for _ in 0..count {
        let length = input.count(MAX_BATCH_TOKEN, 1)?;
        let token = std::str::from_utf8(input.bytes(length)?)
            .map_err(|_| input.invalid("batch token is not UTF-8"))?
            .to_owned();
        if token.is_empty() {
            return Err(input.invalid("empty batch token"));
        }
        let lsn = input.u64()?;
        if lsn == 0 || lsn > last_lsn {
            return Err(input.invalid("batch receipt LSN exceeds checkpoint"));
        }
        let maps = decode_entries(input, MAX_BATCH_SECTORS)?;
        let trims = decode_trims(input, MAX_BATCH_SECTORS)?;
        if maps.is_empty() && trims.is_empty() {
            return Err(input.invalid("empty batch receipt"));
        }
        for item in &maps {
            if item.lba >= geometry.logical_sectors || !geometry.supports(item.address) {
                return Err(input.invalid("batch receipt map outside geometry"));
            }
        }
        for trim in &trims {
            checked_span(geometry, trim.start, trim.sectors).map_err(|e| input.invalid(e))?;
        }
        let receipt = BatchReceipt {
            token: token.clone(),
            lsn,
            maps,
            trims,
        };
        if batches.insert(token, receipt).is_some() {
            return Err(input.invalid("duplicate batch receipt token"));
        }
    }
    Ok(batches)
}

fn decode_entries(input: &mut Decode<'_>, maximum: usize) -> Result<Vec<MapEntry>> {
    let count = input.count(maximum, 28)?;
    (0..count).map(|_| MapEntry::decode(input)).collect()
}

fn decode_trims(input: &mut Decode<'_>, maximum: usize) -> Result<Vec<TrimRange>> {
    let count = input.count(maximum, 20)?;
    (0..count).map(|_| TrimRange::decode(input)).collect()
}

fn block(input: &mut Decode<'_>, geometry: Geometry, lsn: u64) -> Result<BlockState> {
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
        Health::Ready if bad == 0 && erases < geometry.erase_limit => None,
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
    })
}
