use std::collections::BTreeMap;

use crate::allocator::Inventory;
use crate::binary::{Decode, Encode};
use crate::journal::{BlockState, Health, JournalInfo, Origin, State};
use crate::{Error, Geometry, Result};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Counters {
    host_bytes: u64,
    programmed: [u64; 4],
    /// Completed programs whose all-zero payload was never physically written.
    elided: u64,
    moved: u64,
    orphans: u64,
    torn: u64,
    trimmed: u64,
    erase_count: u64,
    erase_retries: u64,
}

fn plus(target: &mut u64, count: u64) -> Result<()> {
    *target = target
        .checked_add(count)
        .ok_or_else(|| Error::Corrupt("telemetry counter overflow".into()))?;
    Ok(())
}

impl Counters {
    pub fn program(&mut self, cause: Origin) -> Result<()> {
        plus(&mut self.programmed[cause.index()], 1)
    }

    pub fn elide(&mut self) -> Result<()> {
        plus(&mut self.elided, 1)
    }

    pub fn host(&mut self, bytes: u64) -> Result<()> {
        plus(&mut self.host_bytes, bytes)
    }

    pub fn move_pages(&mut self, pages: u64) -> Result<()> {
        plus(&mut self.moved, pages)
    }

    pub fn trim(&mut self, pages: u64) -> Result<()> {
        plus(&mut self.trimmed, pages)
    }

    pub fn erase(&mut self) -> Result<()> {
        plus(&mut self.erase_count, 1)
    }

    pub fn retry_erase(&mut self) -> Result<()> {
        plus(&mut self.erase_retries, 1)
    }

    pub fn abandon(&mut self, complete: bool, torn: bool) -> Result<()> {
        if complete {
            plus(&mut self.orphans, 1)?;
        }
        if torn {
            plus(&mut self.torn, 1)?;
        }
        Ok(())
    }

    fn physical_bytes(&self, geometry: Geometry) -> Result<u64> {
        self.programmed
            .iter()
            .try_fold(0_u64, |acc, pages| acc.checked_add(*pages))
            .and_then(|pages| pages.checked_mul(u64::from(geometry.sector_bytes)))
            .ok_or_else(|| Error::Corrupt("programmed byte count overflow".into()))
    }

    /// Actual media payload bytes: completed programs minus elided zero payloads.
    pub fn payload_bytes(&self, geometry: Geometry) -> Result<u64> {
        if self.elided > self.programmed.iter().sum::<u64>() {
            return Err(Error::Corrupt("elided count exceeds programs".into()));
        }
        (self.programmed.iter().sum::<u64>() - self.elided)
            .checked_mul(u64::from(geometry.sector_bytes))
            .ok_or_else(|| Error::Corrupt("payload byte count overflow".into()))
    }

    pub fn encode(&self, out: &mut Encode) {
        for value in [
            self.host_bytes,
            self.programmed[0],
            self.programmed[1],
            self.programmed[2],
            self.programmed[3],
            self.moved,
            self.orphans,
            self.torn,
            self.trimmed,
            self.erase_count,
            self.erase_retries,
            self.elided,
        ] {
            out.u64(value);
        }
    }

    pub fn decode(
        input: &mut Decode<'_>,
        geometry: Geometry,
        blocks: &[BlockState],
    ) -> Result<Self> {
        let result = Self {
            host_bytes: input.u64()?,
            programmed: [input.u64()?, input.u64()?, input.u64()?, input.u64()?],
            moved: input.u64()?,
            orphans: input.u64()?,
            torn: input.u64()?,
            trimmed: input.u64()?,
            erase_count: input.u64()?,
            erase_retries: input.u64()?,
            // The elided counter is appended after the eleven v1 counters.
            // Checkpoints written before it decode as zero.
            elided: if input.remaining() >= 8 {
                input.u64()?
            } else {
                0
            },
        };
        let wear = blocks
            .iter()
            .try_fold(0_u64, |acc, block| acc.checked_add(block.erase_count));
        let sector = u64::from(geometry.sector_bytes);
        let physical_pages = result.physical_bytes(geometry)? / sector;
        if wear != Some(result.erase_count)
            || result.host_bytes % sector != 0
            || result.host_bytes / sector > result.programmed[0]
            || result.elided > result.programmed.iter().sum::<u64>()
            || result.moved > physical_pages - result.programmed[0]
            || result.host_bytes / sector + result.moved > physical_pages
            || result.orphans != physical_pages - result.host_bytes / sector - result.moved
        {
            return Err(
                input.invalid("telemetry counters disagree with wear or acknowledged programs")
            );
        }
        Ok(result)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WearSummary {
    pub all: BTreeMap<u64, usize>,
    pub writable: BTreeMap<u64, usize>,
    pub retired: usize,
    pub erasing: usize,
}

impl WearSummary {
    pub fn minimum(&self) -> Option<u64> {
        self.writable.first_key_value().map(|(&count, _)| count)
    }

    pub fn maximum(&self) -> Option<u64> {
        self.writable.last_key_value().map(|(&count, _)| count)
    }

    fn from_blocks(blocks: &[BlockState]) -> Self {
        let mut result = Self::default();
        for block in blocks {
            *result.all.entry(block.erase_count).or_default() += 1;
            match block.health {
                Health::Ready => *result.writable.entry(block.erase_count).or_default() += 1,
                Health::Erasing(_) => result.erasing += 1,
                Health::Retired(_) => result.retired += 1,
            }
        }
        result
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceReport {
    pub identity: String,
    pub geometry: Geometry,
    pub journal: JournalInfo,
    pub inventory: Inventory,
    pub wear: WearSummary,
    pub host_bytes: u64,
    pub programmed_bytes: u64,
    pub payload_bytes: u64,
    pub elided_pages: u64,
    pub program_origins: [u64; 4],
    pub moved_pages: u64,
    pub completed_orphans: u64,
    pub abandoned_torn: u64,
    pub trim_pages: u64,
    pub erased_blocks: u64,
    pub erase_retries: u64,
    pub pending_programs: usize,
}

impl DeviceReport {
    pub(crate) fn from_state(
        identity: [u8; 16],
        journal: JournalInfo,
        inventory: Inventory,
        state: &State,
    ) -> Result<Self> {
        let counters = &state.counters;
        Ok(Self {
            identity: crate::fsutil::hex(&identity),
            geometry: state.geometry,
            journal,
            inventory,
            wear: WearSummary::from_blocks(&state.blocks),
            host_bytes: counters.host_bytes,
            programmed_bytes: counters.physical_bytes(state.geometry)?,
            payload_bytes: counters.payload_bytes(state.geometry)?,
            elided_pages: counters.elided,
            program_origins: counters.programmed,
            moved_pages: counters.moved,
            completed_orphans: counters.orphans,
            abandoned_torn: counters.torn,
            trim_pages: counters.trimmed,
            erased_blocks: counters.erase_count,
            erase_retries: counters.erase_retries,
            pending_programs: state.programs.len(),
        })
    }

    pub fn write_amplification(&self) -> Option<f64> {
        if self.host_bytes == 0 {
            None
        } else {
            Some(self.payload_bytes as f64 / self.host_bytes as f64)
        }
    }
}
