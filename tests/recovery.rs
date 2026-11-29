mod common;

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};

use common::{data, read, stale_block, FailAt, Workspace};
use flashrill::journal::Health;
use flashrill::{Boundary, Controller, Error};

#[test]
fn synced_unpublished_batch_is_counted_but_never_becomes_live() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let failed = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::AfterPageSync, "program="));
    assert!(matches!(
        failed.write(0, &data(&[7, 8])),
        Err(Error::Fault(_))
    ));
    let view = Controller::open(work.device()).unwrap();
    assert_eq!(read(&view, 0, 2), data(&[1, 2]));
    // The whole batch shares one media flush, so both durable intents are
    // pending when the per-program synchronization boundary fails.
    assert_eq!(view.statistics().unwrap().pending_programs, 2);
    view.recover().unwrap();
    let report = view.statistics().unwrap();
    assert_eq!(report.programmed_bytes, 4 * 512);
    assert_eq!(report.host_bytes, 2 * 512);
    assert_eq!(report.completed_orphans, 2);
    view.recover().unwrap();
    assert_eq!(view.statistics().unwrap(), report);
}

#[test]
fn single_sector_failed_after_sync_still_counts_one_orphan() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let failed = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::AfterPageSync, "program="));
    assert!(matches!(
        failed.write(0, &data(&[7])),
        Err(Error::Fault(_))
    ));
    let view = Controller::open(work.device()).unwrap();
    assert_eq!(read(&view, 0, 2), data(&[1, 2]));
    assert_eq!(view.statistics().unwrap().pending_programs, 1);
    view.recover().unwrap();
    let report = view.statistics().unwrap();
    assert_eq!(report.programmed_bytes, 3 * 512);
    assert_eq!(report.host_bytes, 2 * 512);
    assert_eq!(report.completed_orphans, 1);
}

#[test]
fn torn_program_is_consumed_until_erase() {
    let work = Workspace::new();
    let controller = work.format();
    let failed = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::ProgramHeader, "program="));
    assert!(matches!(
        failed.write(2, &data(&[255])),
        Err(Error::Fault(_))
    ));
    controller.recover().unwrap();
    let report = controller.statistics().unwrap();
    assert_eq!(report.abandoned_torn, 1);
    assert_eq!(report.programmed_bytes, 0);
    assert_eq!(report.inventory.torn, 1);
    let next = controller.write(2, &data(&[255])).unwrap();
    assert_ne!(next.entries[0].address.page, 0);
    assert_eq!(read(&controller, 2, 1), data(&[255]));
}

#[test]
fn journal_failure_discards_logical_batch_and_truncation_is_read_only_until_recovery() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let failed = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::BeforeJournalSync, "kind=map-commit"));
    assert!(matches!(
        failed.write(0, &data(&[7, 8])),
        Err(Error::Fault(_))
    ));
    assert_eq!(read(&controller, 0, 2), data(&[1, 2]));
    let log = work.device().join("journal.v1");
    let prefix = fs::metadata(&log).unwrap().len();
    OpenOptions::new()
        .append(true)
        .open(&log)
        .unwrap()
        .write_all(b"FRJ")
        .unwrap();
    assert_eq!(
        Controller::open(work.device())
            .unwrap()
            .inspect_prefix()
            .unwrap()
            .tail_bytes,
        3
    );
    assert_eq!(fs::metadata(&log).unwrap().len(), prefix + 3);
    controller.recover().unwrap();
    assert_eq!(controller.inspect_prefix().unwrap().tail_bytes, 0);
    assert_eq!(controller.statistics().unwrap().completed_orphans, 2);
    controller.write(0, &data(&[3, 4])).unwrap();
    assert_eq!(read(&controller, 0, 2), data(&[3, 4]));
}

#[test]
fn complete_frame_corruption_is_not_accepted_as_incomplete_tail() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1])).unwrap();
    let log = work.device().join("journal.v1");
    let length = fs::metadata(&log).unwrap().len();
    let mut editor = OpenOptions::new().write(true).open(&log).unwrap();
    editor.seek(SeekFrom::Start(length - 4)).unwrap();
    editor.write_all(&[11; 4]).unwrap();
    editor.sync_all().unwrap();
    assert!(matches!(
        Controller::open(work.device()),
        Err(Error::Corrupt(_))
    ));
    assert_eq!(fs::metadata(&log).unwrap().len(), length);
}

#[test]
fn erase_interrupted_at_two_physical_boundaries_counts_once() {
    for (point, retries) in [(Boundary::DuringErase, 1), (Boundary::AfterEraseSync, 0)] {
        let work = Workspace::new();
        let controller = work.format();
        stale_block(&controller);
        let failing = controller.clone().with_checkpoints(FailAt(point, "erase="));
        assert!(matches!(failing.collect_step(), Err(Error::Fault(_))));
        let reopened = Controller::open(work.device()).unwrap();
        let waiting = reopened.statistics().unwrap();
        assert_eq!(waiting.wear.erasing, 1);
        assert_eq!(waiting.erased_blocks, 0);
        assert_eq!(waiting.inventory.blocks[0].placeable(), 0);
        assert_eq!(read(&reopened, 0, 4), data(&[21, 22, 23, 24]));
        reopened.recover().unwrap();
        let done = reopened.statistics().unwrap();
        assert_eq!(done.inventory.blocks[0].state.health, Health::Ready);
        assert_eq!(done.inventory.blocks[0].state.epoch, 1);
        assert_eq!(done.erased_blocks, 1);
        assert_eq!(done.erase_retries, retries);
        reopened.recover().unwrap();
        assert_eq!(reopened.statistics().unwrap(), done);
    }
}

#[test]
fn relocation_publishes_before_source_erase_and_keeps_logical_version() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.trim(0, 2).unwrap();
    let earlier = controller.map(2, 2).unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::BeforeSourceErase, "block=0"));
    assert!(matches!(failing.collect_step(), Err(Error::Fault(_))));
    let after = Controller::open(work.device()).unwrap();
    assert_eq!(read(&after, 0, 4), data(&[0, 0, 3, 4]));
    assert!(after
        .map(2, 2)
        .unwrap()
        .iter()
        .zip(earlier)
        .all(|(now, then)| now.address.block != then.address.block
            && now.logical_version == then.logical_version));
    assert_eq!(after.statistics().unwrap().erased_blocks, 0);
    assert_eq!(after.collect_step().unwrap().unwrap().source, 0);
}

#[test]
fn checkpoint_install_before_log_trim_keeps_old_prefix_safe() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(7, &data(&[1, 2, 3])).unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::AfterCheckpointInstall, "checkpoint"));
    assert!(matches!(failing.checkpoint(), Err(Error::Fault(_))));
    let info = controller.inspect_prefix().unwrap();
    assert_eq!(info.last_lsn, info.checkpoint_lsn);
    assert_eq!(info.journal_base_lsn, 0);
    controller.write(8, &data(&[5])).unwrap();
    controller.checkpoint().unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(reopened.statistics().unwrap().host_bytes, 4 * 512);
    assert_eq!(read(&reopened, 7, 3), data(&[1, 5, 3]));
    let compact = reopened.inspect_prefix().unwrap();
    assert_eq!(compact.journal_base_lsn, compact.last_lsn);
    assert_eq!(compact.valid_bytes, 36);
}
