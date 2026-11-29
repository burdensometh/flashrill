//! Incremental replication deltas derived from the durable journal.
//!
//! A replica that has already confirmed a watermark (a committed journal LSN)
//! only needs the *logical* changes that followed it. The journal is the single
//! source of truth:
//!
//! * only host [`Record::Commit`] publications and [`Record::Trim`] discards
//!   change what a logical sector contains; relocation programs (GC, static
//!   wear leveling, operator retirement) preserve the logical version and are
//!   physical moves, so they never appear in a delta;
//! * repeated overwrites or discards of one LBA collapse to whichever state the
//!   chosen end watermark proves last (final payload, or a deletion);
//! * the result is bound to the device identity and one committed end LSN, and a
//!   read-only open never reconciles work in flight, so uncommitted programs can
//!   never leak into the result;
//! * when the start watermark is older than the oldest retained journal history
//!   (the checkpoint/compaction base), the request fails with
//!   [`Error::ReplicationGap`] instead of presenting a partial log as a complete
//!   delta. The caller must then perform a full rebuild.

use std::collections::BTreeMap;

use crate::binary::crc32c;
use crate::journal::{Origin, Record};
use crate::mapping::MapEntry;
use crate::{Controller, Error, Result};

/// Committed coordinates that identify one point-in-time device state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReplicationCursor {
    /// 16-byte identity of the media the cursor belongs to.
    pub identity: [u8; 16],
    /// LSN of the latest committed logical publication or discard.
    pub committed_lsn: u64,
    /// Oldest LSN whose history remains provable from the journal.
    pub oldest_lsn: u64,
}

/// Immutable coordinates of a complete incremental transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReplicationHeader {
    /// Device identity; a replica must reject a delta whose identity differs.
    pub identity: [u8; 16],
    /// Confirmed watermark the replica already held (exclusive lower bound).
    pub since_lsn: u64,
    /// Committed watermark this delta brings the replica up to (inclusive).
    pub end_lsn: u64,
    /// Number of distinct logical sectors whose state changed in the window.
    pub changed_sectors: usize,
    /// Subset of [`Self::changed_sectors`] that are discards rather than data.
    pub deleted_sectors: usize,
}

/// The final state of one logical sector at the end watermark.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplicationChange {
    /// The sector holds `data` at this mapping address and logical version.
    Update {
        lba: u64,
        entry: MapEntry,
        data: Vec<u8>,
        /// CRC32C of `data`, matching the durable page payload checksum.
        crc32c: u32,
    },
    /// The sector mapping was discarded and now reads back as unmapped zeros.
    Delete { lba: u64 },
}

impl ReplicationChange {
    pub fn lba(&self) -> u64 {
        match self {
            Self::Update { lba, .. } | Self::Delete { lba } => *lba,
        }
    }
}

/// A self-describing, fully merged logical delta between two committed points.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplicationDelta {
    pub header: ReplicationHeader,
    /// Changes in ascending LBA order, at most one entry per logical sector.
    pub changes: Vec<ReplicationChange>,
}

impl Controller {
    /// Returns the latest committed watermark a replica may synchronize to.
    ///
    /// The cursor LSN is the last host publication or discard present in the
    /// verified journal prefix. It is zero on a freshly formatted device that
    /// has never accepted a logical change, together with the oldest provable
    /// LSN so a caller can decide whether an incremental transfer is possible.
    pub fn replication_cursor(&self) -> Result<ReplicationCursor> {
        let session = self.load(false, 0)?;
        let base = session.journal.info.journal_base_lsn;
        let frames = session.journal.scan_range(base, session.state.last_lsn)?;
        // The latest logical publication or discard in the live journal wins;
        // after a checkpoint compaction the journal holds no frames, and the
        // checkpoint LSN itself is the most recent fully committed watermark.
        let committed = frames
            .iter()
            .rev()
            .find(|(_, record)| matches!(record, Record::Commit { .. } | Record::Trim { .. }))
            .map_or(session.journal.info.checkpoint_lsn, |(lsn, _)| *lsn);
        Ok(ReplicationCursor {
            identity: session.image.identity,
            committed_lsn: committed,
            oldest_lsn: base,
        })
    }

    /// Builds the merged logical delta for `(since_lsn, end_lsn]`.
    ///
    /// `end_lsn` must identify a committed host publication or discard; pass
    /// the value from [`Self::replication_cursor`] (or an earlier committed
    /// LSN) rather than an arbitrary frame. A `since_lsn` older than the
    /// retained journal base fails with [`Error::ReplicationGap`].
    pub fn replicate(&self, since_lsn: u64, end_lsn: u64) -> Result<ReplicationDelta> {
        if since_lsn > end_lsn {
            return Err(Error::Invalid(format!(
                "replication start LSN {since_lsn} is after end LSN {end_lsn}"
            )));
        }
        let session = self.load(false, 0)?;
        let info = session.journal.info;
        if since_lsn < info.journal_base_lsn {
            return Err(Error::ReplicationGap {
                requested: since_lsn,
                oldest: info.journal_base_lsn,
            });
        }
        if end_lsn > info.last_lsn {
            return Err(Error::Invalid(format!(
                "replication end LSN {end_lsn} is beyond committed tip {}",
                info.last_lsn
            )));
        }
        if since_lsn == end_lsn {
            return Ok(empty_delta(session.image.identity, since_lsn));
        }

        // Replay the verified suffix up to the end watermark. The replay base
        // is the durable checkpoint (state ends exactly at the checkpoint LSN),
        // not the open session state which has already advanced to the journal
        // tip. Physical relocations are replayed so the end-state mapping
        // resolves, but only host publications and discards inside (since, end]
        // mark LBAs changed.
        let frames = session.journal.scan_range(info.journal_base_lsn, end_lsn)?;
        let mut state = self.checkpoint_state(session.state.geometry, session.image.identity)?;
        let checkpoint_lsn = info.checkpoint_lsn;
        debug_assert_eq!(state.last_lsn, checkpoint_lsn);
        let mut touched: BTreeMap<u64, bool> = BTreeMap::new();
        let mut end_is_logical = false;
        for (lsn, record) in frames {
            if lsn <= checkpoint_lsn {
                continue;
            }
            let in_window = lsn > since_lsn;
            match &record {
                Record::Commit { ids } => {
                    if in_window && commit_origin(&state, ids)? == Origin::Host {
                        for lba in commit_lbas(&state, ids)? {
                            touched.insert(lba, false);
                        }
                    }
                    end_is_logical = true;
                }
                Record::Trim { start, count, .. } => {
                    if in_window {
                        for lba in *start..(*start + *count) {
                            touched.insert(lba, true);
                        }
                    }
                    end_is_logical = true;
                }
                _ => end_is_logical = false,
            }
            state.apply(lsn, record)?;
        }
        if !end_is_logical {
            return Err(Error::Invalid(format!(
                "replication end LSN {end_lsn} is not a committed publication or discard"
            )));
        }

        let mut changes = Vec::with_capacity(touched.len());
        let mut deleted = 0;
        for (lba, was_deleted) in touched {
            match state.mapping.entry(lba) {
                Some(entry) => {
                    let (_, data) = session.read_entry(entry)?;
                    let checksum = crc32c(&data);
                    changes.push(ReplicationChange::Update {
                        lba,
                        entry,
                        data,
                        crc32c: checksum,
                    });
                }
                None => {
                    deleted += 1;
                    debug_assert!(was_deleted);
                    changes.push(ReplicationChange::Delete { lba });
                }
            }
        }

        Ok(ReplicationDelta {
            header: ReplicationHeader {
                identity: session.image.identity,
                since_lsn,
                end_lsn,
                changed_sectors: changes.len(),
                deleted_sectors: deleted,
            },
            changes,
        })
    }
}

fn empty_delta(identity: [u8; 16], lsn: u64) -> ReplicationDelta {
    ReplicationDelta {
        header: ReplicationHeader {
            identity,
            since_lsn: lsn,
            end_lsn: lsn,
            changed_sectors: 0,
            deleted_sectors: 0,
        },
        changes: Vec::new(),
    }
}

/// Resolves the single shared origin of a pending map commit before it applies.
fn commit_origin(state: &crate::journal::State, ids: &[u64]) -> Result<Origin> {
    let mut origin = None;
    for id in ids {
        let attempt = state.programs.get(id).ok_or_else(|| {
            Error::Corrupt(format!("replication references unknown program {id}"))
        })?;
        match origin {
            None => origin = Some(attempt.program.origin),
            Some(first) if first == attempt.program.origin => {}
            Some(_) => return Err(Error::Corrupt("mixed origins in map commit".into())),
        }
    }
    origin.ok_or_else(|| Error::Corrupt("empty map commit during replication".into()))
}

fn commit_lbas(state: &crate::journal::State, ids: &[u64]) -> Result<Vec<u64>> {
    ids.iter()
        .map(|id| {
            state
                .programs
                .get(id)
                .map(|attempt| attempt.program.incoming.lba)
                .ok_or_else(|| {
                    Error::Corrupt(format!("replication references unknown program {id}"))
                })
        })
        .collect()
}
