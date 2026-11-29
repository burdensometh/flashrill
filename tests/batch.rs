mod common;

use std::fs::{self, OpenOptions};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use common::{data, read, FailAt, Workspace};
use flashrill::{Boundary, Checkpoint, Controller, Error, Result};

fn sector(byte: u8) -> Vec<u8> {
    data(&[byte])
}

fn expected_sectors(values: &[u8]) -> Vec<u8> {
    data(values)
}

#[test]
fn barrier_publishes_writes_and_discards_together() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();

    let mut batch = controller.begin_batch("tx-1").unwrap();
    batch.write(1, &sector(9)).unwrap();
    batch.trim(2, 2).unwrap();
    let receipt = controller.commit_batch(batch).unwrap();
    assert_eq!(receipt.token, "tx-1");
    assert!(!receipt.replayed);
    assert_eq!(receipt.maps.len(), 1);
    assert_eq!(receipt.trims.len(), 1);
    assert_eq!(receipt.trims[0].removed, 2);

    assert_eq!(read(&controller, 0, 4), data(&[1, 9, 0, 0]));
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[1, 9, 0, 0]));
    // Either the whole barrier is visible or none of it.
    let stats = reopened.statistics().unwrap();
    assert_eq!(stats.trim_pages, 2);
    assert_eq!(stats.host_bytes, 5 * 512);
    assert_eq!(reopened.audit().unwrap().problems.len(), 0);
}

#[test]
fn issuing_handle_reads_staged_view_while_others_keep_committed_values() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3])).unwrap();
    let prefix = controller.inspect_prefix().unwrap();

    let mut batch = controller.begin_batch("held").unwrap();
    batch.write(1, &sector(7)).unwrap();
    batch.trim(2, 1).unwrap();
    let mut own = Vec::new();
    batch.read(0, 3, &mut own).unwrap();
    assert_eq!(own, expected_sectors(&[1, 7, 0]));

    // Another open handle, and a fresh read on the same controller, still see
    // only the committed mapping.
    let other = Controller::open(work.device()).unwrap();
    assert_eq!(read(&other, 0, 3), data(&[1, 2, 3]));
    assert_eq!(read(&controller, 0, 3), data(&[1, 2, 3]));
    assert_eq!(other.confirm_batch("held").unwrap(), None);
    assert_eq!(controller.inspect_prefix().unwrap(), prefix);

    // Dropping an open batch discards staged work without side effects.
    drop(batch);
    assert_eq!(read(&other, 0, 3), data(&[1, 2, 3]));
    assert_eq!(other.statistics().unwrap().host_bytes, 3 * 512);
}

#[test]
fn last_staged_action_wins_within_one_batch() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();

    let mut batch = controller.begin_batch("overlay").unwrap();
    batch.write(1, &sector(2)).unwrap();
    batch.trim(1, 2).unwrap(); // drops the write and commits a discard
    batch.write(3, &sector(5)).unwrap();
    batch.write(3, &sector(6)).unwrap(); // overwrite staged value
    batch.trim(0, 1).unwrap();
    let receipt = controller.commit_batch(batch).unwrap();
    assert_eq!(receipt.trims.len(), 1);
    assert_eq!(receipt.trims[0].start, 0);
    assert_eq!(receipt.trims[0].sectors, 3);
    assert_eq!(receipt.trims[0].removed, 3);
    assert_eq!(receipt.maps.len(), 1);
    assert_eq!(receipt.maps[0].lba, 3);
    assert_eq!(read(&controller, 0, 4), expected_sectors(&[0, 0, 0, 6]));
}

#[test]
fn lost_barrier_acknowledgment_is_confirmed_with_the_same_token() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let interrupted = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::AfterBatchCommit, "token=tx-7"));
    let mut batch = interrupted.begin_batch("tx-7").unwrap();
    batch.write(0, &sector(8)).unwrap();
    batch.write(1, &sector(9)).unwrap();
    assert!(matches!(
        interrupted.commit_batch(batch),
        Err(Error::Fault(_))
    ));

    // The barrier landed even though the caller never saw the receipt.
    assert_eq!(read(&controller, 0, 2), data(&[8, 9]));
    let confirmed = controller.confirm_batch("tx-7").unwrap().unwrap();
    assert!(confirmed.replayed);
    assert_eq!(confirmed.maps.len(), 2);
    let durable = controller.inspect_prefix().unwrap();
    let before = controller.statistics().unwrap();

    // Confirming again, and re-committing the same token, neither publishes
    // nor programs anything.
    for _ in 0..3 {
        let again = controller.confirm_batch("tx-7").unwrap().unwrap();
        assert_eq!(again, confirmed);
    }
    let mut retried = controller.begin_batch("other").unwrap();
    retried.write(0, &sector(1)).unwrap();
    drop(retried);
    assert_eq!(controller.inspect_prefix().unwrap(), durable);
    assert_eq!(controller.statistics().unwrap(), before);
    assert!(matches!(
        controller.begin_batch("tx-7"),
        Err(Error::Invalid(message)) if message.contains("already committed")
    ));
}

#[test]
fn torn_commit_frame_reopens_to_the_complete_old_state() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.checkpoint().unwrap();
    let mut batch = controller.begin_batch("cut").unwrap();
    batch.write(0, &sector(9)).unwrap();
    batch.trim(2, 2).unwrap();
    controller.commit_batch(batch).unwrap();
    assert_eq!(read(&controller, 0, 4), data(&[9, 2, 0, 0]));

    // Drop only the final commit frame's footer. Read-only open ignores the
    // short tail; writable recovery discards it. Either way the batch is not
    // half applied.
    let log = work.device().join("journal.v1");
    let length = fs::metadata(&log).unwrap().len();
    let cut = OpenOptions::new().write(true).open(&log).unwrap();
    cut.set_len(length - 5).unwrap();
    cut.sync_all().unwrap();

    let old = Controller::open(work.device()).unwrap();
    assert!(old.inspect_prefix().unwrap().tail_bytes > 5);
    // The durable barrier is gone with its frame, so the complete pre-batch
    // value is what any reader observes, and the token is uncommitted.
    assert_eq!(read(&old, 0, 4), data(&[1, 2, 3, 4]));
    assert_eq!(old.confirm_batch("cut").unwrap(), None);
    old.recover().unwrap();
    assert_eq!(read(&old, 0, 4), data(&[1, 2, 3, 4]));
    let stats = old.statistics().unwrap();
    assert_eq!(stats.host_bytes, 4 * 512);
    assert_eq!(stats.completed_orphans, 1);
    assert_eq!(stats.trim_pages, 0);
    // The discarded commit frame's batch did not publish its discard either.
    assert_eq!(old.map(2, 2).unwrap().len(), 2);
}

#[test]
fn simultaneous_retry_of_the_same_token_commits_only_once() {
    let work = Workspace::new();
    let controller = work.format();
    // Two handles can both open the same token before either barrier lands.
    let mut first = controller.begin_batch("once").unwrap();
    first.write(0, &sector(4)).unwrap();
    let mut second = Controller::open(work.device())
        .unwrap()
        .begin_batch("once")
        .unwrap();
    second.write(0, &sector(5)).unwrap();

    let receipt = controller.commit_batch(first).unwrap();
    assert!(!receipt.replayed);
    let log = controller.inspect_prefix().unwrap();
    let stats = controller.statistics().unwrap();

    // The loser replays the token: it gets the winner's receipt and the
    // staged value it never won is not programmed.
    let replay = controller.commit_batch(second).unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.lsn, receipt.lsn);
    assert_eq!(replay.maps, receipt.maps);
    assert_eq!(read(&controller, 0, 1), data(&[4]));
    assert_eq!(controller.inspect_prefix().unwrap(), log);
    assert_eq!(controller.statistics().unwrap(), stats);
    assert!(matches!(
        controller.begin_batch("once"),
        Err(Error::Invalid(message)) if message.contains("already committed")
    ));
}

#[test]
fn reusing_a_committed_token_for_different_work_is_refused() {
    let work = Workspace::new();
    let controller = work.format();
    // Both batches are opened before either commits, so the second survives
    // to retry a token that has since been claimed.
    let mut first = controller.begin_batch("shape").unwrap();
    first.write(0, &sector(4)).unwrap();
    let mut altered = controller.begin_batch("shape").unwrap();
    altered.write(1, &sector(9)).unwrap();

    controller.commit_batch(first).unwrap();
    let log = controller.inspect_prefix().unwrap();
    assert!(matches!(
        controller.commit_batch(altered),
        Err(Error::Invalid(message)) if message.contains("different changes")
    ));
    assert_eq!(controller.inspect_prefix().unwrap(), log);
    assert_eq!(read(&controller, 0, 2), data(&[4, 0]));
}

#[test]
fn barrier_before_commit_leaves_committed_map_untouched() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3])).unwrap();
    let prefix = controller.inspect_prefix().unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::BeforeBatchCommit, "token=stall"));
    let mut batch = failing.begin_batch("stall").unwrap();
    batch.write(1, &sector(7)).unwrap();
    assert!(matches!(failing.commit_batch(batch), Err(Error::Fault(_))));
    assert_eq!(read(&controller, 0, 3), data(&[1, 2, 3]));
    assert_eq!(controller.confirm_batch("stall").unwrap(), None);
    // The program was synced but not published; recovery keeps it an orphan.
    controller.recover().unwrap();
    assert_eq!(read(&controller, 0, 3), data(&[1, 2, 3]));
    let stats = controller.statistics().unwrap();
    assert_eq!(stats.host_bytes, 3 * 512);
    assert_eq!(stats.completed_orphans, 1);
    assert!(prefix.last_lsn < controller.inspect_prefix().unwrap().last_lsn);
}

#[test]
fn barrier_survives_checkpoint_compaction_and_crash_between_old_files() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let mut batch = controller.begin_batch("durable").unwrap();
    batch.write(0, &sector(7)).unwrap();
    batch.trim(1, 1).unwrap();
    let receipt = controller.commit_batch(batch).unwrap();
    assert_eq!(read(&controller, 0, 2), data(&[7, 0]));

    let failing = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::AfterCheckpointInstall, "checkpoint"));
    assert!(matches!(failing.checkpoint(), Err(Error::Fault(_))));
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 2), data(&[7, 0]));
    assert_eq!(
        reopened.confirm_batch("durable").unwrap().unwrap().lsn,
        receipt.lsn
    );

    // A clean checkpoint compacts the covered prefix; the receipt stays.
    reopened.checkpoint().unwrap();
    assert_eq!(read(&reopened, 0, 2), data(&[7, 0]));
    assert_eq!(
        reopened.confirm_batch("durable").unwrap().unwrap().lsn,
        receipt.lsn
    );
    let info = reopened.inspect_prefix().unwrap();
    assert_eq!(info.journal_base_lsn, info.last_lsn);
}

#[test]
fn empty_or_abandoned_batch_leaves_the_device_clean() {
    let work = Workspace::new();
    let controller = work.format();
    let prefix = controller.inspect_prefix().unwrap();
    let batch = controller.begin_batch("empty").unwrap();
    assert!(matches!(
        controller.commit_batch(batch),
        Err(Error::Invalid(message)) if message.contains("no staged")
    ));
    assert_eq!(controller.inspect_prefix().unwrap(), prefix);
    assert!(controller.confirm_batch("empty").unwrap().is_none());
}

#[test]
fn batch_write_rejects_wrong_sector_width_and_range() {
    let work = Workspace::new();
    let controller = work.format();
    let mut batch = controller.begin_batch("shape").unwrap();
    assert!(matches!(batch.write(0, &[1]), Err(Error::Invalid(_))));
    assert!(matches!(
        batch.write(29, &sector(1)),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(batch.trim(28, 1), Err(Error::Invalid(_))));
    assert!(matches!(controller.begin_batch(""), Err(Error::Invalid(_))));
    assert!(matches!(
        controller.begin_batch("space token"),
        Err(Error::Invalid(_))
    ));
}

struct PauseBarrier {
    reached: mpsc::Sender<()>,
    proceed: Mutex<mpsc::Receiver<()>>,
}

impl Checkpoint for PauseBarrier {
    fn hit(&self, boundary: Boundary, _: &str) -> Result<()> {
        if boundary == Boundary::BeforeBatchCommit {
            self.reached.send(()).unwrap();
            self.proceed
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
        Ok(())
    }
}

#[test]
fn other_readers_block_until_the_barrier_confirms() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let (reached, waiting) = mpsc::channel();
    let (resume, proceed) = mpsc::channel();
    let paused = controller.clone().with_checkpoints(PauseBarrier {
        reached,
        proceed: Mutex::new(proceed),
    });
    let writer = std::thread::spawn(move || {
        let mut batch = paused.begin_batch("slow").unwrap();
        batch.write(0, &sector(3)).unwrap();
        paused.commit_batch(batch).unwrap()
    });
    waiting.recv_timeout(Duration::from_secs(10)).unwrap();
    let reader = {
        let controller = controller.clone();
        std::thread::spawn(move || read(&controller, 0, 2))
    };
    std::thread::sleep(Duration::from_millis(40));
    resume.send(()).unwrap();
    writer.join().unwrap();
    assert_eq!(reader.join().unwrap(), data(&[3, 2]));
}

#[test]
fn committed_snapshot_never_observes_staged_data() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let mut batch = controller.begin_batch("view").unwrap();
    batch.write(0, &sector(9)).unwrap();
    assert_eq!(controller.committed_snapshot(0, 2).unwrap(), data(&[1, 2]));
    assert_eq!(batch.read_sector(0).unwrap().unwrap(), sector(9));
    controller.commit_batch(batch).unwrap();
    assert_eq!(controller.committed_snapshot(0, 2).unwrap(), data(&[9, 2]));
}
