use std::fs::File;

use crate::allocator::Placement;
use crate::binary::crc32c;
use crate::journal::{Journal, Origin, Program, Record, State};
use crate::mapping::MapEntry;
use crate::media::{Image, PageTag};
use crate::{Boundary, Checkpoint, Error, PageAddress, Result};

pub(crate) struct Session<'a> {
    pub image: Image,
    pub state: State,
    pub journal: Journal,
    pub fault: &'a dyn Checkpoint,
    pub _lock: File,
}

/// Everything needed to program one host page except its program ID, which
/// is assigned when the batch stages its durable intent frames.
#[derive(Clone, Debug)]
pub(crate) struct ProgramDraft {
    pub lba: u64,
    pub ppa: PageAddress,
    pub previous: Option<PageAddress>,
    /// `None` means a host write, whose logical version equals its program ID.
    pub logical_version: Option<u64>,
    pub payload_crc: u32,
    pub origin: Origin,
}

impl Session<'_> {
    pub fn append(&mut self, record: Record) -> Result<u64> {
        self.journal.append(&mut self.state, record, self.fault)
    }

    /// Appends a journal frame without forcing it to stable storage.
    pub fn stage(&mut self, record: Record) -> Result<u64> {
        self.journal.stage(&mut self.state, record)
    }

    /// Makes the frames staged since the given stable point durable as one
    /// journal prefix.
    pub fn flush_journal(
        &mut self,
        context: &str,
        stable_lsn: u64,
        stable_length: u64,
    ) -> Result<()> {
        self.journal
            .flush(context, stable_lsn, stable_length, self.fault)
    }

    pub fn journal_bytes(&self) -> u64 {
        self.journal.info.valid_bytes
    }

    pub fn placement(&self) -> Result<Placement> {
        Placement::reconcile(&self.image, &self.state)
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

    /// The legacy single-page path used by relocation: every frame and the
    /// physical slot are forced to stable storage individually.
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
        Ok(incoming)
    }

    /// Resolves the predecessor and logical version for one page of a host
    /// batch without consuming an LSN. The batch stages its intents first to
    /// assign real program IDs, then builds the physical page tags.
    pub fn prepare_program(
        &self,
        lba: u64,
        ppa: PageAddress,
        data: &[u8],
        origin: Origin,
    ) -> Result<ProgramDraft> {
        let old = self.state.mapping.entry(lba);
        let logical_version = match (origin, old) {
            (Origin::Host, _) => None,
            (_, Some(entry)) => Some(entry.logical_version),
            _ => {
                return Err(Error::Corrupt(format!(
                    "missing predecessor of move on LBA {lba}"
                )))
            }
        };
        Ok(ProgramDraft {
            lba,
            ppa,
            previous: old.map(|entry| entry.address),
            logical_version,
            payload_crc: crc32c(data),
            origin,
        })
    }

    /// Programs and atomically publishes a contiguous host span using three
    /// synchronization barriers regardless of its length, instead of two per
    /// sector plus one for the commit. The durable ordering preserves every
    /// crash and accounting rule:
    ///
    /// 1. all ProgramIntent frames are staged and synced, so every page that
    ///    reaches the media has a recoverable intent and counts when complete;
    /// 2. every slot is written and one image sync makes the whole batch
    ///    physically durable together;
    /// 3. the ProgramDone frames and the single MapCommit are staged and
    ///    synced together, so the new mapping appears atomically and only
    ///    acknowledged work enters the host-write denominator.
    pub fn commit_host_batch(
        &mut self,
        items: &[(ProgramDraft, Vec<u8>)],
    ) -> Result<(Vec<MapEntry>, u64)> {
        let snapshot = self.state.clone();
        let stable_journal = self.journal.info;
        let outcome = self.commit_host_batch_inner(items);
        if outcome.is_err() {
            // The journal truncates itself back to the last durable prefix on
            // a flush fault; restore the matching in-memory view so this same
            // handle observes exactly what a reopened process would recover.
            self.state = snapshot;
            self.journal.info = stable_journal;
        }
        outcome
    }

    fn commit_host_batch_inner(
        &mut self,
        items: &[(ProgramDraft, Vec<u8>)],
    ) -> Result<(Vec<MapEntry>, u64)> {
        let stable_lsn = self.state.last_lsn;
        let stable_length = self.journal_bytes();

        // Barrier 1: stage and sync every intent before any media write.
        let mut entries = Vec::with_capacity(items.len());
        for (draft, _) in items {
            let id = self.state.next_lsn()?;
            let logical_version = draft.logical_version.unwrap_or(id);
            let incoming = MapEntry {
                lba: draft.lba,
                address: draft.ppa,
                logical_version,
                program_id: id,
            };
            let pending = Program {
                incoming,
                previous: draft.previous,
                crc: draft.payload_crc,
                origin: draft.origin,
            };
            self.stage(Record::Program(pending))?;
            entries.push(incoming);
        }
        self.flush_journal("batch=program-intent", stable_lsn, stable_length)?;

        // Barrier 2: write every slot, then force the whole batch to media with
        // a single synchronization. The page-sync boundaries bracket that one
        // shared flush; their detail names every program so a fault can still
        // target a specific program id even though the flush itself is shared.
        let mut page_detail = String::from("program=");
        for (index, (draft, data)) in items.iter().enumerate() {
            let entry = &entries[index];
            debug_assert_eq!(entry.lba, draft.lba);
            let tag = PageTag {
                lba: draft.lba,
                logical_version: entry.logical_version,
                erase_epoch: draft.ppa.epoch,
                program_id: entry.program_id,
                payload_crc: draft.payload_crc,
            };
            if index > 0 {
                page_detail.push(',');
            }
            page_detail.push_str(&entry.program_id.to_string());
            self.image.write_page(draft.ppa, tag, data, self.fault)?;
        }
        self.fault.hit(Boundary::BeforePageSync, &page_detail)?;
        self.image.sync()?;
        self.fault.hit(Boundary::AfterPageSync, &page_detail)?;

        // Barrier 3: done frames and the single atomic map commit sync together.
        let commit_stable_lsn = self.state.last_lsn;
        let commit_stable_length = self.journal_bytes();
        for entry in &entries {
            self.stage(Record::ProgramDone {
                id: entry.program_id,
            })?;
        }
        let commit_detail = format!("origin=host count={}", entries.len());
        self.fault
            .hit(Boundary::BeforeLogicalCommit, &commit_detail)?;
        let commit_lsn = self.stage(Record::Commit {
            ids: entries.iter().map(|entry| entry.program_id).collect(),
        })?;
        self.fault
            .hit(Boundary::AfterLogicalCommit, &format!("{commit_detail} lsn={commit_lsn}"))?;
        self.flush_journal(
            &format!("lsn={commit_lsn} kind=map-commit"),
            commit_stable_lsn,
            commit_stable_length,
        )?;
        Ok((entries, commit_lsn))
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
