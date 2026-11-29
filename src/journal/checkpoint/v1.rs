use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil::Draft;
use crate::mapping::MapEntry;
use crate::telemetry::Counters;
use crate::{Error, Geometry, Result};

use super::{decode_block, read_envelope};
use crate::journal::Health;
use crate::journal::State;

const MAGIC: &[u8; 8] = b"FRCKPT1\0";
const MIN_BYTES: usize = 40;
pub(crate) const MAX_BYTES: usize = 96 * 1024 * 1024;

pub(crate) fn save(path: &Path, identity: [u8; 16], state: &State) -> Result<Draft> {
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
            Health::Retired(crate::journal::BadReason::Factory) => 1,
            Health::Retired(crate::journal::BadReason::Operator) => 2,
            Health::Retired(crate::journal::BadReason::Endurance) => 3,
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

pub(crate) fn load(
    path: &Path,
    identity: [u8; 16],
    geometry: Geometry,
) -> Result<State> {
    let bytes = read_file(path)?;
    let mut input = read_envelope(identity, MAGIC, MIN_BYTES, MAX_BYTES, &bytes)?;

    let mut state = State::blank(geometry, &Default::default());
    state.last_lsn = input.u64()?;
    if input.count(geometry.blocks as usize, 17)? != geometry.blocks as usize {
        return Err(input.invalid("incorrect block count"));
    }
    for saved in &mut state.blocks {
        *saved = decode_block(&mut input, geometry, state.last_lsn)?;
    }
    let count = input.count(geometry.logical_sectors as usize, 40)?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let entry = decode_mapping(&mut input, geometry, state.last_lsn, &state)?;
        entries.push(entry);
    }
    state.mapping.apply_batch(&entries)?;
    state.counters = Counters::decode(&mut input, geometry, &state.blocks)?;
    input.finish()?;
    Ok(state)
}

pub(crate) fn decode_mapping(
    input: &mut Decode<'_>,
    geometry: Geometry,
    last_lsn: u64,
    state: &State,
) -> Result<MapEntry> {
    let entry = MapEntry::decode(input)?;
    if !geometry.supports(entry.address)
        || entry.lba >= geometry.logical_sectors
        || entry.logical_version == 0
        || entry.logical_version > entry.program_id
        || entry.program_id > last_lsn
    {
        return Err(input.invalid("invalid checkpoint mapping"));
    }
    let block = state.blocks[entry.address.block as usize];
    if block.epoch != entry.address.epoch || block.health != Health::Ready {
        return Err(input.invalid("checkpoint mapping references invalid block state"));
    }
    Ok(entry)
}

pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).map_err(|e| Error::io("open checkpoint", path, e))?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io("read checkpoint", path, e))?;
    Ok(bytes)
}
