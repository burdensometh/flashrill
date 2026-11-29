use std::path::{Path, PathBuf};

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil::Draft;
use crate::mapping::{MapRun, RunVersions};
use crate::telemetry::Counters;
use crate::{Error, Geometry, Result};

use super::v1;
use super::{decode_block, read_envelope};
use crate::journal::{Health, State};

const MAGIC: &[u8; 8] = b"FRCKPT2\0";
const MIN_BYTES: usize = 40;
pub(crate) const MAX_BYTES: usize = 96 * 1024 * 1024;

/// Record tags inside the v2 mapping section.
const SINGLE: u8 = 1;
const RUN: u8 = 2;
/// Run version modes.
const VERSION_IMPLICIT: u8 = 0;
const VERSION_EXPLICIT: u8 = 1;

/// A draft already written and synced, ready to be published over the v2
/// path. Kept separate so the controller can straddle the install gate.
pub(crate) struct PublishedDraft {
    pub path: PathBuf,
    pub draft: Draft,
}

pub(crate) fn save(path: &Path, identity: [u8; 16], state: &State) -> Result<PublishedDraft> {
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

    let runs: Vec<&MapRun> = state.mapping.runs().collect();
    body.count(runs.len())?;
    for run in &runs {
        encode_run(&mut body, run)?;
    }
    state.counters.encode(&mut body);

    let mut out = Encode::default();
    out.bytes(MAGIC);
    out.bytes(&identity);
    out.count(body.0.len())?;
    out.bytes(&body.0);
    out.u32(crc32c(&out.0));
    if out.0.len() > MAX_BYTES {
        return Err(Error::Invalid("checkpoint exceeds v2 limit".into()));
    }
    let mut draft = Draft::new(path)?;
    draft.write(&out.0)?;
    draft.sync()?;
    Ok(PublishedDraft {
        path: path.to_owned(),
        draft,
    })
}

fn encode_run(out: &mut Encode, run: &MapRun) -> Result<()> {
    if run.length == 1 {
        let entry = run.entry_at(run.start_lba);
        out.u8(SINGLE);
        entry.encode(out);
        return Ok(());
    }
    if run.length > u64::from(u32::MAX)
        || u64::from(run.first_page) + run.length > u64::from(u32::MAX) + 1
        || run.first_program_id
            .checked_add((run.length - 1) * u64::from(run.program_step))
            .is_none()
    {
        return Err(Error::Invalid("mapping run exceeds v2 field limits".into()));
    }
    out.u8(RUN);
    out.u64(run.start_lba);
    out.u32(run.length as u32);
    out.u32(run.first_block);
    out.u32(run.first_page);
    out.u64(run.epoch);
    out.u64(run.first_program_id);
    out.u32(run.program_step);
    match &run.versions {
        RunVersions::Implicit => out.u8(VERSION_IMPLICIT),
        RunVersions::Explicit(values) => {
            out.u8(VERSION_EXPLICIT);
            for value in values {
                out.u64(*value);
            }
        }
    }
    Ok(())
}

pub(crate) fn load(
    path: &Path,
    identity: [u8; 16],
    geometry: Geometry,
) -> Result<State> {
    let bytes = v1::read_file(path)?;
    let mut input = read_envelope(identity, MAGIC, MIN_BYTES, MAX_BYTES, &bytes)?;

    let mut state = State::blank(geometry, &Default::default());
    state.last_lsn = input.u64()?;
    if input.count(geometry.blocks as usize, 17)? != geometry.blocks as usize {
        return Err(input.invalid("incorrect block count"));
    }
    for saved in &mut state.blocks {
        *saved = decode_block(&mut input, geometry, state.last_lsn)?;
    }

    let run_count = input.count(geometry.logical_sectors as usize, 9)?;
    let mut total_sectors: u64 = 0;
    let mut runs = Vec::with_capacity(run_count);
    for _ in 0..run_count {
        let run = decode_run(&mut input, geometry, state.last_lsn, &state)?;
        total_sectors = total_sectors
            .checked_add(run.length)
            .ok_or_else(|| input.invalid("mapping run count overflow"))?;
        if total_sectors > geometry.logical_sectors {
            return Err(input.invalid("mapping runs cover more sectors than the device"));
        }
        runs.push(run);
    }
    state.mapping.apply_runs(runs)?;
    state.counters = Counters::decode(&mut input, geometry, &state.blocks)?;
    input.finish()?;
    Ok(state)
}

fn decode_run(
    input: &mut Decode<'_>,
    geometry: Geometry,
    last_lsn: u64,
    state: &State,
) -> Result<MapRun> {
    let tag = input.u8()?;
    if tag == SINGLE {
        let entry = v1::decode_mapping(input, geometry, last_lsn, state)?;
        return Ok(MapRun {
            start_lba: entry.lba,
            length: 1,
            first_block: entry.address.block,
            first_page: entry.address.page,
            epoch: entry.address.epoch,
            first_program_id: entry.program_id,
            program_step: 1,
            versions: if entry.logical_version == entry.program_id {
                RunVersions::Implicit
            } else {
                RunVersions::explicit(&[entry.logical_version])
            },
        });
    }
    if tag != RUN {
        return Err(input.invalid("unknown checkpoint mapping record"));
    }

    let start_lba = input.u64()?;
    let length = u64::from(input.u32()?);
    let first_block = input.u32()?;
    let first_page = input.u32()?;
    let epoch = input.u64()?;
    let first_program_id = input.u64()?;
    let program_step = input.u32()?;
    let version_mode = input.u8()?;

    if length < 2 || program_step == 0 {
        return Err(input.invalid("empty or stationary mapping run"));
    }
    let end_lba = start_lba
        .checked_add(length)
        .ok_or_else(|| input.invalid("mapping LBA overflow"))?;
    if end_lba > geometry.logical_sectors {
        return Err(input.invalid("mapping run exceeds logical geometry"));
    }
    let last_page = u64::from(first_page) + length - 1;
    if first_block >= geometry.blocks || last_page >= u64::from(geometry.pages_per_block) {
        return Err(input.invalid("mapping run exceeds physical geometry"));
    }
    let block = state.blocks[first_block as usize];
    if block.epoch != epoch || block.health != Health::Ready {
        return Err(input.invalid("mapping run references invalid block state"));
    }
    if first_program_id == 0 || first_program_id > last_lsn {
        return Err(input.invalid("mapping run program id outside journal prefix"));
    }
    let last_program = first_program_id
        .checked_add((length - 1) * u64::from(program_step))
        .ok_or_else(|| input.invalid("mapping program id overflow"))?;
    if last_program > last_lsn {
        return Err(input.invalid("mapping run program id outside journal prefix"));
    }

    let versions = match version_mode {
        VERSION_IMPLICIT => RunVersions::Implicit,
        VERSION_EXPLICIT => {
            let mut values = Vec::with_capacity(length as usize);
            for index in 0..length {
                let version = input.u64()?;
                let program = first_program_id + index * u64::from(program_step);
                if version == 0 || version > program {
                    return Err(input.invalid("invalid logical version in mapping run"));
                }
                values.push(version);
            }
            RunVersions::Explicit(values)
        }
        _ => return Err(input.invalid("unknown mapping run version mode")),
    };
    Ok(MapRun {
        start_lba,
        length,
        first_block,
        first_page,
        epoch,
        first_program_id,
        program_step,
        versions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::MapEntry;
    use crate::media::PageAddress;
    use std::collections::BTreeSet;
    use std::fs;

    fn geometry() -> Geometry {
        Geometry {
            blocks: 8,
            pages_per_block: 4,
            sector_bytes: 512,
            logical_sectors: 24,
            reserve_pages: 4,
            erase_limit: 100,
            wear_gap: 1,
        }
    }

    fn entry(lba: u64, block: u32, page: u32, program: u64, version: u64) -> MapEntry {
        MapEntry {
            lba,
            address: PageAddress {
                block,
                page,
                epoch: 0,
            },
            logical_version: version,
            program_id: program,
        }
    }

    fn roundtrip_path(state: &State) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fr-v2-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("checkpoint.v2");
        let published = save(&path, [7; 16], state).unwrap();
        published.draft.publish(&path).unwrap();
        path
    }

    #[test]
    fn implicit_and_explicit_runs_round_trip_with_compact_encoding() {
        let geometry = geometry();
        let mut state = State::blank(geometry, &BTreeSet::new());
        state.last_lsn = 40;
        // Host write: implicit versions (version == program id).
        state
            .mapping
            .apply_batch(&[
                entry(0, 0, 0, 1, 1),
                entry(1, 0, 1, 3, 3),
                entry(2, 0, 2, 5, 5),
                entry(3, 0, 3, 7, 7),
            ])
            .unwrap();
        // Relocation: explicit preserved versions, new program ids.
        state
            .mapping
            .apply_batch(&[
                entry(4, 1, 0, 21, 1),
                entry(5, 1, 1, 23, 3),
                entry(6, 1, 2, 25, 5),
            ])
            .unwrap();

        let path = roundtrip_path(&state);
        let decoded = load(&path, [7; 16], geometry).unwrap();
        assert_eq!(decoded.mapping.len(), 7);
        assert_eq!(decoded.mapping.entry(2).unwrap().program_id, 5);
        let moved = decoded.mapping.entry(6).unwrap();
        assert_eq!(moved.program_id, 25);
        assert_eq!(moved.logical_version, 5);
        assert_eq!(decoded.mapping.runs().count(), 2);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn runs_extending_past_physical_or_logical_geometry_are_rejected() {
        let geometry = geometry();
        let mut state = State::blank(geometry, &BTreeSet::new());
        state.last_lsn = 40;
        state
            .mapping
            .apply_batch(&[
                entry(0, 0, 0, 1, 1),
                entry(1, 0, 1, 3, 3),
                entry(2, 0, 2, 5, 5),
                entry(3, 0, 3, 7, 7),
            ])
            .unwrap();
        let path = roundtrip_path(&state);
        let mut bytes = fs::read(&path).unwrap();

        // Locate the RUN record tag (first mapping tag after block rows).
        let tag_pos = bytes
            .windows(1)
            .position(|w| w == [RUN])
            .expect("run record present");
        // Corrupt the run length field: 4 bytes starting at tag+1+8.
        let len_pos = tag_pos + 1 + 8;
        let original = u32::from_le_bytes(bytes[len_pos..len_pos + 4].try_into().unwrap());
        bytes[len_pos..len_pos + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            load(&path, [7; 16], geometry),
            Err(Error::Corrupt(_))
        ));

        // A wrong device identity is also rejected.
        bytes[len_pos..len_pos + 4].copy_from_slice(&original.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            load(&path, [8; 16], geometry),
            Err(Error::Corrupt(_))
        ));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn overlapping_checkpoint_runs_are_rejected_as_corruption() {
        use crate::mapping::{MapRun, RunVersions};
        let mut mapping = crate::mapping::Mapping::default();
        let run = |start: u64, length: u64, block: u32| MapRun {
            start_lba: start,
            length,
            first_block: block,
            first_page: 0,
            epoch: 0,
            first_program_id: 1,
            program_step: 2,
            versions: RunVersions::Implicit,
        };
        mapping.apply_runs(vec![run(0, 4, 0)]).unwrap();
        let result = mapping.apply_runs(vec![run(3, 2, 1)]);
        assert!(matches!(result, Err(Error::Corrupt(_))));
    }
}
