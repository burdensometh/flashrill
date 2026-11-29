use std::fs::File;

use crate::allocator::{MediaDirectory, Placement};
use crate::journal::{FreeIndex, Journal, Origin, Program, Record, State};
use crate::mapping::MapEntry;
use crate::media::{Image, IoActivity, PageTag};
use crate::{Boundary, Checkpoint, Error, PageAddress, Result};

pub(crate) struct Session<'a> {
    pub image: Image,
    pub state: State,
    pub journal: Journal,
    pub fault: &'a dyn Checkpoint,
    pub _lock: File,
    /// Checkpoint free index loaded with the session, or `None` for devices
    /// whose checkpoint predates the feature or whose index could not be
    /// trusted. Absence forces a complete media scan.
    pub free_index: Option<FreeIndex>,
    pub media: MediaDirectory,
    /// Media activity already spent opening the image header before any
    /// allocation scan; lets reopen cost be reported separately.
    pub open_activity: IoActivity,
}

impl Session<'_> {
    pub fn append(&mut self, record: Record) -> Result<u64> {
        self.journal.append(&mut self.state, record, self.fault)
    }

    pub fn placement(&mut self) -> Result<Placement> {
        Placement::open(
            &self.image,
            &self.state,
            self.free_index.as_ref(),
            &mut self.media,
        )
    }

    pub fn read_entry(&self, entry: MapEntry) -> Result<(PageTag, Vec<u8>)> {
        let (tag, data) = self
            .image
            .read_page(entry.address, entry.lba, entry.logical_version)?;
        if tag.program_id != entry.program_id {
            return Err(Error::BadPage {
                lba: entry.lba,
                ppa: entry.address,
                detail: "unexpected physical program identity".into(),
            });
        }
        Ok((tag, data))
    }

    pub fn program(
        &mut self,
        lba: u64,
        ppa: PageAddress,
        data: &[u8],
        origin: Origin,
    ) -> Result<MapEntry> {
        let id = self.state.next_lsn()?;
        let old = self.state.mapping.entry(lba);
        let logical_version = match (origin, old) {
            (Origin::Host, _) => id,
            (_, Some(entry)) => entry.logical_version,
            _ => {
                return Err(Error::Corrupt(format!(
                    "missing predecessor of move on LBA {lba}"
                )))
            }
        };
        let tag = PageTag::new(lba, logical_version, ppa.epoch, id, data);
        let incoming = MapEntry {
            lba,
            address: ppa,
            logical_version,
            program_id: id,
        };
        let pending = Program {
            incoming,
            previous: old.map(|entry| entry.address),
            crc: tag.payload_crc,
            origin,
        };
        self.append(Record::Program(pending))?;
        self.image.program(ppa, tag, data, self.fault)?;
        self.append(Record::ProgramDone { id })?;
        // The slot is no longer erased. Invalidate any cached classification
        // of this block so a later placement in the same operation re-reads it
        // instead of handing the just-consumed slot out again.
        self.media.note_block(ppa.block);
        Ok(incoming)
    }

    pub fn publish(&mut self, entries: &[MapEntry], origin: Origin) -> Result<u64> {
        if entries.is_empty() {
            return Ok(self.state.last_lsn);
        }
        let detail = format!("origin={origin} count={}", entries.len());
        self.fault.hit(Boundary::BeforeLogicalCommit, &detail)?;
        let lsn = self.append(Record::Commit {
            ids: entries.iter().map(|entry| entry.program_id).collect(),
        })?;
        self.fault
            .hit(Boundary::AfterLogicalCommit, &format!("{detail} lsn={lsn}"))?;
        Ok(lsn)
    }

    pub fn erase_block(&mut self, block: u32) -> Result<u64> {
        self.fault
            .hit(Boundary::BeforeSourceErase, &format!("block={block}"))?;
        let epoch = self.state.block(block)?.epoch;
        let id = self.append(Record::Erase { block, epoch })?;
        self.image.erase(block, id, self.fault)?;
        self.append(Record::EraseDone { id })
    }
}
