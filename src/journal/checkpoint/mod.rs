pub(crate) mod v1;
pub(crate) mod v2;

use std::path::{Path, PathBuf};

use crate::binary::Decode;
use crate::{Error, Geometry, Result};

use super::State;

pub(crate) const V1_FILE: &str = "checkpoint.v1";
pub(crate) const V2_FILE: &str = "checkpoint.v2";

const IDENTITY_LEN: usize = 16;

pub(crate) fn load_checkpoint(
    dir: &Path,
    identity: [u8; 16],
    geometry: Geometry,
) -> Result<State> {
    let v2_path = dir.join(V2_FILE);
    if v2_path.try_exists().map_err(|e| Error::io("find checkpoint", dir, e))? {
        return v2::load(&v2_path, identity, geometry);
    }
    let v1_path = dir.join(V1_FILE);
    if v1_path.try_exists().map_err(|e| Error::io("find checkpoint", dir, e))? {
        return v1::load(&v1_path, identity, geometry);
    }
    Err(Error::Corrupt("device has no checkpoint file".into()))
}

/// A device is upgraded from v1 to v2 when its first compact checkpoint is
/// installed. The stale v1 copy is removed after the new file is durable.
pub(crate) fn upgrade_to_v2(
    dir: &Path,
    identity: [u8; 16],
    state: &State,
) -> Result<(v2::PublishedDraft, Option<PathBuf>)> {
    let v2_path = dir.join(V2_FILE);
    let draft = v2::save(&v2_path, identity, state)?;
    let stale_v1 = dir.join(V1_FILE);
    let remove_v1 = stale_v1
        .try_exists()
        .map_err(|e| Error::io("find checkpoint", dir, e))?;
    Ok((draft, remove_v1.then_some(stale_v1)))
}

/// Reads the outer checkpoint envelope (magic, identity, body, CRC) and
/// hands the verified body to the version-specific decoder.
fn read_envelope<'a>(
    identity: [u8; 16],
    magic: &[u8; 8],
    min_bytes: usize,
    max_bytes: usize,
    bytes: &'a [u8],
) -> Result<Decode<'a>> {
    if !(min_bytes..=max_bytes).contains(&bytes.len()) {
        return Err(Error::Corrupt("checkpoint size outside format bounds".into()));
    }
    let end = bytes.len() - 4;
    let crc = u32::from_le_bytes(bytes[end..].try_into().unwrap());
    if crate::binary::crc32c(&bytes[..end]) != crc {
        return Err(Error::Corrupt("checkpoint CRC32C mismatch".into()));
    }
    let mut head = Decode::new(&bytes[..end], "checkpoint header");
    if head.bytes(8)? != magic || head.bytes(IDENTITY_LEN)? != identity {
        return Err(head.invalid("checkpoint format or device identity mismatch"));
    }
    let length = head.u32()? as usize;
    let input = Decode::new(head.bytes(length)?, "checkpoint payload");
    head.finish()?;
    Ok(input)
}

use crate::journal::state::{BlockState, Health};
use crate::journal::BadReason;

fn decode_block(input: &mut Decode<'_>, geometry: Geometry, lsn: u64) -> Result<BlockState> {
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
