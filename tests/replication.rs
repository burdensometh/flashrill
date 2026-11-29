mod common;

use common::{data, read, FailAt, Workspace};
use flashrill::{Boundary, Controller, Error, ReplicationChange};

/// Independent CRC32C (Castagnoli) implementation so the test does not trust the
/// device's own checksum routine when validating delta payloads.
fn crc32c_independent(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82f6_3b78u32 & u32::wrapping_neg(crc & 1));
        }
    }
    !crc
}

/// Resolves the latest committed replication watermark on a controller.
fn tip(controller: &Controller) -> u64 {
    controller.replication_cursor().unwrap().committed_lsn
}

fn updates(delta: &flashrill::ReplicationDelta) -> Vec<(u64, Vec<u8>)> {
    delta
        .changes
        .iter()
        .filter_map(|change| match change {
            ReplicationChange::Update { lba, data, .. } => Some((*lba, data.clone())),
            ReplicationChange::Delete { .. } => None,
        })
        .collect()
}

fn deletes(delta: &flashrill::ReplicationDelta) -> Vec<u64> {
    delta
        .changes
        .iter()
        .filter_map(|change| match change {
            ReplicationChange::Delete { lba } => Some(*lba),
            ReplicationChange::Update { .. } => None,
        })
        .collect()
}

#[test]
fn full_delta_from_zero_returns_every_committed_sector_with_payload_and_identity() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(1, &data(&[7, 8, 9])).unwrap();
    let end = tip(&controller);

    let delta = controller.replicate(0, end).unwrap();
    assert_eq!(
        delta.header.identity,
        controller.replication_cursor().unwrap().identity
    );
    assert_eq!(delta.header.since_lsn, 0);
    assert_eq!(delta.header.end_lsn, end);
    assert_eq!(delta.header.changed_sectors, 3);
    assert_eq!(delta.header.deleted_sectors, 0);

    let got = updates(&delta);
    assert_eq!(
        got,
        vec![(1, data(&[7])), (2, data(&[8])), (3, data(&[9])),]
    );
    // LBAs are emitted in ascending order and carry a matching payload CRC.
    let lbas: Vec<u64> = delta.changes.iter().map(ReplicationChange::lba).collect();
    assert_eq!(lbas, vec![1, 2, 3]);
    for change in &delta.changes {
        if let ReplicationChange::Update { data, crc32c, .. } = change {
            assert_eq!(*crc32c, crc32c_independent(data));
        }
    }
}

#[test]
fn repeated_overwrite_collapses_to_the_final_payload_only() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1])).unwrap();
    let base = tip(&controller);
    controller.write(0, &data(&[2])).unwrap();
    controller.write(0, &data(&[3])).unwrap();
    let end = tip(&controller);

    let delta = controller.replicate(base, end).unwrap();
    assert_eq!(delta.header.changed_sectors, 1);
    assert_eq!(updates(&delta), vec![(0, data(&[3]))]);
    // The physical page holding version 2 is stale and absent from the result.
    assert_eq!(read(&controller, 0, 1), data(&[3]));
}

#[test]
fn overwrite_then_trim_emits_a_single_delete() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(2, &data(&[5, 6])).unwrap();
    let base = tip(&controller);
    controller.write(2, &data(&[9])).unwrap();
    controller.trim(2, 1).unwrap();
    let end = tip(&controller);

    let delta = controller.replicate(base, end).unwrap();
    assert_eq!(delta.header.changed_sectors, 1);
    assert_eq!(delta.header.deleted_sectors, 1);
    assert_eq!(deletes(&delta), vec![2]);
    assert!(updates(&delta).is_empty());
    assert!(controller.map(2, 1).unwrap().is_empty());
}

#[test]
fn trim_then_republish_emits_the_final_value_not_a_delete() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(4, &data(&[1])).unwrap();
    let base = tip(&controller);
    controller.trim(4, 1).unwrap();
    controller.write(4, &data(&[2])).unwrap();
    let end = tip(&controller);

    let delta = controller.replicate(base, end).unwrap();
    assert_eq!(delta.header.changed_sectors, 1);
    assert_eq!(delta.header.deleted_sectors, 0);
    assert_eq!(updates(&delta), vec![(4, data(&[2]))]);
}

#[test]
fn empty_window_returns_a_bound_empty_delta() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1])).unwrap();
    let lsn = tip(&controller);

    let delta = controller.replicate(lsn, lsn).unwrap();
    assert_eq!(delta.header.since_lsn, lsn);
    assert_eq!(delta.header.end_lsn, lsn);
    assert!(delta.changes.is_empty());
}

#[test]
fn gc_relocation_does_not_produce_logical_changes() {
    let work = Workspace::new();
    let controller = work.format();
    // Fill block 0, then overwrite only half of it. The block now holds two
    // stale pages plus two still-live pages, so GC must relocate the live pair
    // (a real move publication) rather than merely erase an empty block.
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.write(0, &data(&[9, 8])).unwrap();
    let base = tip(&controller);

    let report = controller
        .collect_step()
        .unwrap()
        .expect("a GC victim exists");
    assert!(!report.moves.is_empty());
    assert!(report.publication_lsn > base);
    let end = tip(&controller);
    // The GC move advanced the committed watermark but changed no logical bytes.
    assert!(end > base);

    let delta = controller.replicate(base, end).unwrap();
    assert!(delta.changes.is_empty());
    assert_eq!(delta.header.changed_sectors, 0);

    // Logical contents are unchanged and still readable at their new locations.
    assert_eq!(read(&controller, 0, 4), data(&[9, 8, 3, 4]));
}

#[test]
fn relocation_interleaved_with_host_writes_only_reports_the_host_change() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.write(0, &data(&[9, 8])).unwrap();
    let base = tip(&controller);

    // A relocation move and an independent host write both land in the window.
    controller.collect_step().unwrap();
    controller.write(6, &data(&[42])).unwrap();
    let end = tip(&controller);

    let delta = controller.replicate(base, end).unwrap();
    assert_eq!(delta.header.changed_sectors, 1);
    assert_eq!(updates(&delta), vec![(6, data(&[42]))]);
}

#[test]
fn host_change_relocated_within_the_window_is_reported_at_its_new_location() {
    let work = Workspace::new();
    let controller = work.format();
    // Fill block 0 so every LBA initially has a home there.
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let base = tip(&controller);

    // Two host overwrites land elsewhere, leaving block 0 with stale pages plus
    // still-live LBA 2 and 3 pages that GC must relocate before erasing it.
    controller.write(0, &data(&[9])).unwrap();
    controller.write(1, &data(&[8])).unwrap();
    assert_eq!(controller.map(2, 1).unwrap()[0].address.block, 0);

    let report = controller.collect_step().unwrap().expect("a GC victim");
    assert!(!report.moves.is_empty());
    for moved in &report.moves {
        assert_ne!(moved.previous.block, moved.current.block);
    }
    let end = tip(&controller);

    // Only the two host overwrites are logical changes; the GC move is invisible.
    let delta = controller.replicate(base, end).unwrap();
    assert_eq!(delta.header.changed_sectors, 2);
    assert_eq!(updates(&delta), vec![(0, data(&[9])), (1, data(&[8]))]);
    assert_eq!(read(&controller, 0, 4), data(&[9, 8, 3, 4]));
}

#[test]
fn multiple_windows_chain_into_the_full_logical_state() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let lsn1 = tip(&controller);
    controller.write(0, &data(&[3])).unwrap();
    controller.trim(1, 1).unwrap();
    let lsn2 = tip(&controller);
    controller.write(1, &data(&[4])).unwrap();
    let lsn3 = tip(&controller);

    // Applying successive deltas must reproduce the single end-to-end delta.
    let first = controller.replicate(0, lsn1).unwrap();
    let second = controller.replicate(lsn1, lsn2).unwrap();
    let third = controller.replicate(lsn2, lsn3).unwrap();
    let whole = controller.replicate(0, lsn3).unwrap();

    let mut merged: std::collections::BTreeMap<u64, ReplicationChange> =
        std::collections::BTreeMap::new();
    for delta in [first, second, third] {
        for change in delta.changes {
            merged.insert(change.lba(), change);
        }
    }
    let chained: Vec<_> = merged.into_values().collect();
    assert_eq!(chained, whole.changes);
    assert_eq!(updates(&whole), vec![(0, data(&[3])), (1, data(&[4]))]);
}

#[test]
fn start_before_journal_base_demands_full_rebuild_with_specific_error() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let pre_compaction = tip(&controller);
    controller.checkpoint().unwrap();
    // A further committed publication advances the journal base beyond the
    // watermark the stale replica still holds.
    controller.write(2, &data(&[3])).unwrap();
    controller.checkpoint().unwrap();
    let end = tip(&controller);

    let base = controller.inspect_prefix().unwrap().journal_base_lsn;
    assert!(base > pre_compaction);

    let err = controller.replicate(pre_compaction, end).unwrap_err();
    match err {
        Error::ReplicationGap { requested, oldest } => {
            assert_eq!(requested, pre_compaction);
            assert_eq!(oldest, base);
        }
        other => panic!("expected ReplicationGap, got {other:?}"),
    }
}

#[test]
fn incremental_from_the_compaction_base_still_works() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    controller.checkpoint().unwrap();
    let base = controller.inspect_prefix().unwrap().journal_base_lsn;
    controller.write(2, &data(&[3])).unwrap();
    let end = tip(&controller);

    let delta = controller.replicate(base, end).unwrap();
    assert_eq!(updates(&delta), vec![(2, data(&[3]))]);
}

#[test]
fn end_watermark_must_be_a_committed_publication_or_discard() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1])).unwrap();
    let committed = tip(&controller);
    // A physical maintenance frame (program intent/done) is not a logical bound.
    let physical = committed - 1;

    let err = controller.replicate(0, physical).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)));
}

#[test]
fn end_watermark_beyond_tip_is_rejected() {
    let work = Workspace::new();
    let controller = work.format();
    let err = controller.replicate(0, 4096).unwrap_err();
    assert!(matches!(err, Error::Invalid(_)));
}

#[test]
fn uncommitted_in_flight_program_never_enters_the_delta() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let base = tip(&controller);

    // The page reaches media and is synced, but the logical MapCommit is never
    // durable, so from the committed view the write simply does not exist.
    let failing = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::BeforeLogicalCommit, "origin=host"));
    assert!(matches!(
        failing.write(1, &data(&[7])),
        Err(Error::Fault(_))
    ));

    // A fresh read-only handle sees only the verified, committed prefix.
    let reopened = Controller::open(work.device()).unwrap();
    let end = reopened.replication_cursor().unwrap().committed_lsn;
    assert_eq!(end, base);
    let delta = reopened.replicate(base, end).unwrap();
    assert!(delta.changes.is_empty());
    assert_eq!(read(&reopened, 0, 2), data(&[1, 2]));
}

#[test]
fn delta_payloads_match_independent_full_reads() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.write(1, &data(&[9])).unwrap();
    controller.trim(3, 1).unwrap();
    let end = tip(&controller);

    let delta = controller.replicate(0, end).unwrap();
    let mut expected = read(&controller, 0, 4);
    for change in &delta.changes {
        match change {
            ReplicationChange::Update { lba, data, .. } => {
                let start = (*lba as usize) * 512;
                assert_eq!(&expected[start..start + 512], data.as_slice());
            }
            ReplicationChange::Delete { lba } => {
                let start = (*lba as usize) * 512;
                assert!(expected[start..start + 512].iter().all(|b| *b == 0));
            }
        }
    }
    // Consume `expected` so the comparison above is unmistakably exercised.
    expected.fill(0);
    assert_eq!(expected.len(), 4 * 512);
}

#[test]
fn cursor_tracks_logical_commits_and_reports_oldest_provable_lsn() {
    let work = Workspace::new();
    let controller = work.format();
    let fresh = controller.replication_cursor().unwrap();
    assert_eq!(fresh.committed_lsn, 0);
    assert_eq!(fresh.oldest_lsn, 0);

    controller.write(0, &data(&[1])).unwrap();
    let write_lsn = tip(&controller);
    assert_eq!(write_lsn, controller.inspect_prefix().unwrap().last_lsn);

    controller.checkpoint().unwrap();
    let after = controller.replication_cursor().unwrap();
    assert_eq!(after.committed_lsn, write_lsn);
    assert_eq!(after.oldest_lsn, write_lsn);
    assert_eq!(after.identity, fresh.identity);
}

#[test]
fn delta_is_bound_to_the_device_identity() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1])).unwrap();
    let end = tip(&controller);
    let delta = controller.replicate(0, end).unwrap();
    assert_eq!(
        delta.header.identity,
        controller.replication_cursor().unwrap().identity
    );
}
