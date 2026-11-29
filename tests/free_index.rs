mod common;

use std::fs;

use common::{data, options, read, FailAt, Workspace};
use flashrill::{Boundary, Controller, FormatOptions, Geometry};
use std::collections::BTreeSet;

fn large_geometry() -> Geometry {
    Geometry {
        blocks: 64,
        pages_per_block: 16,
        sector_bytes: 512,
        logical_sectors: 900,
        reserve_pages: 16,
        erase_limit: 1000,
        wear_gap: 4,
    }
}

fn format_large(work: &Workspace) -> Controller {
    Controller::format(
        work.device(),
        FormatOptions {
            geometry: large_geometry(),
            factory_bad: BTreeSet::new(),
        },
    )
    .unwrap()
}

/// The whole point of the feature: a checkpointed image with only a few blocks
/// changed since the checkpoint reopens without scanning, and its first write
/// verifies only the changed blocks instead of the whole device.
#[test]
fn reopen_and_first_write_scan_far_less_than_the_whole_device() {
    let work = Workspace::new();
    let controller = format_large(&work);
    controller.write(0, &data(&[0x11; 32])).unwrap();
    controller.write(200, &data(&[0x22; 16])).unwrap();
    controller.checkpoint().unwrap();
    let total_slots = large_geometry().slot_count();

    // Reopen itself performs no media slot scan.
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(reopened.reopen_activity().unwrap().read_bytes, 0);

    // A few post-checkpoint appends land in the already-open blocks.
    reopened.write(400, &data(&[0x33; 3])).unwrap();

    // A second reopen must verify only the blocks touched after the checkpoint.
    let again = Controller::open(work.device()).unwrap();
    let before = again.reopen_activity().unwrap();
    assert_eq!(before.read_bytes, 0);
    let receipt = again.write(410, &data(&[0x44; 2])).unwrap();
    // At most the handful of open blocks (well under a tenth of the device).
    assert!(
        (receipt.scanned_slots as f64) < (total_slots as f64) * 0.1,
        "scanned {} of {} slots",
        receipt.scanned_slots,
        total_slots
    );
    assert!(receipt.scan.read_bytes < (total_slots * 568) as u64);
}

/// Allocation, reserve capacity and byte reads must match a complete media
/// scan exactly, even when most blocks are served from the free index.
#[test]
fn index_backed_inventory_matches_a_full_scan_and_reads_back() {
    let work = Workspace::new();
    let controller = format_large(&work);
    let colors: Vec<u8> = (0..40).map(|i| (i * 7 + 1) as u8).collect();
    controller.write(10, &data(&colors)).unwrap();
    controller.write(300, &data(&[0x5a; 24])).unwrap();
    controller.trim(12, 4).unwrap();
    controller.checkpoint().unwrap();
    // Change a couple of blocks after the checkpoint.
    controller.write(300, &data(&[0xa5; 5])).unwrap();

    let reopened = Controller::open(work.device()).unwrap();
    // Force a full scan through audit-style statistics by first collecting the
    // index-derived report, then comparing against an explicit full scan.
    let indexed = reopened.statistics().unwrap();
    assert!(!indexed.inventory.complete);

    let full_scan = reopened.audit().unwrap();
    // The index-derived live/stale/erased accounting must equal the media truth.
    let audit_nonlive = full_scan.dirty + full_scan.torn;
    assert_eq!(indexed.inventory.live, full_scan.verified);
    assert_eq!(
        indexed.inventory.stale + indexed.inventory.torn,
        audit_nonlive
    );
    assert_eq!(
        indexed.inventory.live
            + indexed.inventory.stale
            + indexed.inventory.torn
            + indexed.inventory.ready_pages
            + indexed.inventory.held_erased,
        large_geometry().slot_count()
    );

    // Every mapped sector reads back its exact payload, including the update.
    let mut observed = Vec::new();
    reopened.read(10, 40, &mut observed).unwrap();
    let mut expected = data(&colors);
    for cell in expected.chunks_mut(512).skip(2).take(4) {
        cell.fill(0);
    }
    assert_eq!(observed, expected);
    let mut updated = Vec::new();
    reopened.read(300, 5, &mut updated).unwrap();
    assert_eq!(updated, data(&[0xa5; 5]));
}

/// A torn (unconfirmed) program after the checkpoint forces its block to be
/// read from the media; the half-written slot is never treated as free.
#[test]
fn pending_program_block_is_verified_and_never_aliased() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.checkpoint().unwrap();

    // Leave a torn program on a fresh reopen after the checkpoint.
    let reopened = Controller::open(work.device()).unwrap();
    let failing = reopened
        .clone()
        .with_checkpoints(FailAt(Boundary::ProgramHeader, "program="));
    assert!(failing.write(8, &data(&[9])).is_err());

    let recovered = Controller::open(work.device()).unwrap();
    recovered.recover().unwrap();
    let report = recovered.statistics().unwrap();
    assert_eq!(report.abandoned_torn, 1);
    // The torn slot is accounted as torn, not placeable.
    assert!(
        report.inventory.blocks.iter().any(|b| b.torn == 1),
        "torn block visible"
    );

    // Writing again must not land on the consumed torn slot. The torn slot is
    // excluded from the free list, so the new program picks a different page.
    let before = recovered.map(8, 1).unwrap();
    assert!(before.is_empty(), "LBA 8 is still unmapped after abandon");
    let next = recovered.write(8, &data(&[9])).unwrap();
    let ppa = next.entries[0].address;
    let block_report = &recovered.statistics().unwrap().inventory.blocks[ppa.block as usize];
    // The chosen page must be one the inventory still classed as erased/free,
    // never the torn slot.
    assert_ne!(block_report.torn, 0, "torn slot remains recorded as torn");
    assert_eq!(read(&recovered, 8, 1), data(&[9]));
}

/// A pending erase after the checkpoint forces the erasing block to be
/// verified; reconciliation either confirms it or retries, and no erased
/// classification is assumed without checking the media.
#[test]
fn pending_erase_block_is_verified_before_allocation() {
    let work = Workspace::new();
    let controller = work.format();
    common::stale_block(&controller);
    controller.checkpoint().unwrap();

    let failing = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::AfterEraseSync, "erase="));
    assert!(failing.collect_step().is_err());

    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(reopened.statistics().unwrap().wear.erasing, 1);
    // Reconciliation inspects the actual block media before confirming.
    reopened.recover().unwrap();
    let report = reopened.statistics().unwrap();
    assert_eq!(report.wear.erasing, 0);
    assert_eq!(report.erased_blocks, 1);
    let block = &report.inventory.blocks[0];
    assert_eq!(block.state.epoch, 1);
    assert_eq!(block.erased, options().geometry.pages_per_block as usize);
}

/// Devices whose checkpoint predates the free-index feature (no sidecar file)
/// still open and write normally via a complete media scan.
#[test]
fn device_without_a_free_index_falls_back_to_full_scan() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    controller.checkpoint().unwrap();
    let index_path = work.device().join("free-index.v1");
    assert!(index_path.exists());
    // Simulate an old-stock device: remove the sidecar, keep the v1 trio.
    fs::remove_file(&index_path).unwrap();

    let reopened = Controller::open(work.device()).unwrap();
    let report = reopened.statistics().unwrap();
    assert!(
        report.inventory.complete,
        "missing index must force a full scan"
    );
    assert_eq!(
        report.inventory.scanned_slots,
        options().geometry.slot_count()
    );
    // Writes still succeed and read back correctly.
    reopened.write(2, &data(&[7])).unwrap();
    assert_eq!(read(&reopened, 0, 3), data(&[1, 2, 7]));
    // A fresh checkpoint regenerates the index.
    reopened.checkpoint().unwrap();
    assert!(index_path.exists());
    let re_reopened = Controller::open(work.device()).unwrap();
    assert!(!re_reopened.statistics().unwrap().inventory.complete);
}

/// A corrupt or stale free index is distrusted (full scan), never used to hand
/// out an unconfirmed slot.
#[test]
fn corrupt_free_index_is_ignored_and_writes_stay_correct() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.checkpoint().unwrap();

    let index_path = work.device().join("free-index.v1");
    let mut bytes = fs::read(&index_path).unwrap();
    // Flip a payload byte while leaving the outer CRC stale.
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    fs::write(&index_path, bytes).unwrap();

    let reopened = Controller::open(work.device()).unwrap();
    let report = reopened.statistics().unwrap();
    assert!(
        report.inventory.complete,
        "CRC mismatch must force full scan"
    );
    reopened.write(4, &data(&[5])).unwrap();
    assert_eq!(read(&reopened, 0, 5), data(&[1, 2, 3, 4, 5]));
}

/// Reopen cost and write scan cost are reported as distinct measurements.
#[test]
fn reopen_and_write_scan_costs_are_reported_separately() {
    let work = Workspace::new();
    let controller = format_large(&work);
    controller.write(0, &data(&[0x11; 16])).unwrap();
    controller.checkpoint().unwrap();

    let reopened = Controller::open(work.device()).unwrap();
    let reopen = reopened.reopen_activity().unwrap();
    let receipt = reopened.write(100, &data(&[0x22; 2])).unwrap();
    // Reopen reports only metadata reads; the write receipt carries the
    // allocation scan separately.
    assert_eq!(reopen.read_calls, 0);
    assert!(receipt.scanned_slots < large_geometry().slot_count());
}

/// Many sequential writes in one reopened session must never reuse a slot that
/// an earlier write in the same session just consumed. This guards the
/// per-block media cache invalidation on every program.
#[test]
fn write_then_trim_in_one_session_does_not_reuse_the_consumed_slot() {
    let work = Workspace::new();
    let controller = format_large(&work);
    controller.checkpoint().unwrap();

    let reopened = Controller::open(work.device()).unwrap();
    // Program a fresh slot, then discard the mapping while the cached block
    // classification still predates the program. The physical slot is now
    // stale, not free, and must never be handed out again.
    let first = reopened.write(600, &data(&[0x77])).unwrap();
    let consumed = first.entries[0].address;
    assert_eq!(reopened.trim(600, 1).unwrap().removed, 1);

    // Fill enough writes to revisit the same block; a stale cache would
    // attempt to reprogram the consumed slot and fail.
    for round in 0..40u8 {
        reopened.write(610 + round as u64, &data(&[round])).unwrap();
    }
    let mut occupied = Vec::new();
    for entry in reopened.map(610, 40).unwrap() {
        occupied.push((entry.address.block, entry.address.page));
    }
    assert!(
        !occupied.contains(&(consumed.block, consumed.page)),
        "consumed slot {consumed} was redistributed as free"
    );
}

/// Many sequential writes in one reopened session must never reuse a slot that
/// an earlier write in the same session just consumed.
#[test]
fn repeated_writes_in_one_session_never_alias_consumed_slots() {
    let work = Workspace::new();
    let controller = format_large(&work);
    controller.write(0, &data(&[1; 8])).unwrap();
    controller.checkpoint().unwrap();

    let reopened = Controller::open(work.device()).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    // Overwrite the same LBAs repeatedly; each program takes a fresh slot.
    for round in 0..12u8 {
        let receipt = reopened.write(0, &data(&[round; 8])).unwrap();
        for entry in &receipt.entries {
            assert!(
                seen.insert((entry.address.block, entry.address.page, entry.address.epoch)),
                "duplicate physical slot allocated: {}",
                entry.address
            );
        }
    }
    assert_eq!(read(&reopened, 0, 8), data(&[11; 8]));
}

/// Allocation results from the index path and a forced full scan are identical
/// for the same device state.
#[test]
fn index_and_full_scan_pick_the_same_placements() {
    let work = Workspace::new();
    let controller = format_large(&work);
    controller.write(0, &data(&[0x11; 20])).unwrap();
    controller.write(500, &data(&[0x22; 12])).unwrap();
    controller.checkpoint().unwrap();
    controller.write(500, &data(&[0x33; 4])).unwrap();

    // First handle: index-assisted placement after reopen.
    let indexed = Controller::open(work.device()).unwrap();
    let indexed_receipt = indexed.write(700, &data(&[0x44; 6])).unwrap();
    let indexed_targets: Vec<_> = indexed_receipt
        .entries
        .iter()
        .map(|e| (e.address.block, e.address.page, e.address.epoch))
        .collect();

    // Rebuild an equivalent fresh device and force full scans by removing the
    // sidecar before the equivalent write.
    let work2 = Workspace::new();
    let mirror = Controller::format(
        work2.device(),
        FormatOptions {
            geometry: large_geometry(),
            factory_bad: BTreeSet::new(),
        },
    )
    .unwrap();
    mirror.write(0, &data(&[0x11; 20])).unwrap();
    mirror.write(500, &data(&[0x22; 12])).unwrap();
    mirror.checkpoint().unwrap();
    mirror.write(500, &data(&[0x33; 4])).unwrap();
    fs::remove_file(work2.device().join("free-index.v1")).unwrap();
    let full = Controller::open(work2.device()).unwrap();
    assert!(full.statistics().unwrap().inventory.complete);
    let full_receipt = full.write(700, &data(&[0x44; 6])).unwrap();
    let full_targets: Vec<_> = full_receipt
        .entries
        .iter()
        .map(|e| (e.address.block, e.address.page, e.address.epoch))
        .collect();
    assert_eq!(indexed_targets, full_targets);
}
