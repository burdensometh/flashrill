mod common;

use std::fs::{self, OpenOptions};
use std::io::Cursor;
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use common::{data, read, FailAt, Workspace};
use flashrill::controller::{AdmissionStatus, RecoveryAction};
use flashrill::reclaim::{CandidateReason, PlanKind};
use flashrill::{Boundary, Checkpoint, Controller, Error, MediaTransfer, Result, TransferKind};

#[test]
fn stream_rejects_short_and_long_input_before_allocating() {
    let work = Workspace::new();
    let controller = work.format();
    let clean = controller.inspect_prefix().unwrap();
    for length in [511, 513] {
        let mut input = Cursor::new(vec![1; length]);
        assert!(matches!(
            controller.write_from(0, 1, &mut input),
            Err(Error::Invalid(_))
        ));
        assert_eq!(controller.inspect_prefix().unwrap(), clean);
    }
    let exact = data(&[1, 255, 3]);
    controller
        .write_from(2, 3, &mut Cursor::new(&exact))
        .unwrap();
    assert_eq!(read(&controller, 2, 3), exact);
}

struct HalfPayload;

impl Checkpoint for HalfPayload {
    fn hit(&self, _: Boundary, _: &str) -> Result<()> {
        Ok(())
    }

    fn physical_write_limit(&self, transfer: MediaTransfer) -> Result<usize> {
        Ok(if transfer.kind == TransferKind::PagePayload {
            transfer.bytes / 2
        } else {
            transfer.bytes
        })
    }
}

#[test]
fn actual_short_file_transfer_recovers_a_torn_unmapped_slot() {
    let work = Workspace::new();
    let controller = work.format();
    let failed = controller.clone().with_checkpoints(HalfPayload);
    assert!(
        matches!(failed.write(4,&data(&[18])),Err(Error::Fault(message)) if message.contains("wrote 256/512"))
    );
    let prefix = controller.inspect_prefix().unwrap();
    let actions = controller.recovery_plan().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].action, RecoveryAction::RecordTornSlot);
    let address = actions[0].address.unwrap();
    let image = flashrill::media::Image::open(work.device().join("image.bin"), false).unwrap();
    let bytes = fs::read(work.device().join("image.bin")).unwrap();
    let start = image.payload_offset(address).unwrap() as usize;
    assert_eq!(bytes[start..start + 256], [18; 256]);
    assert_eq!(bytes[start + 256..start + 512], [255; 256]);
    assert_eq!(controller.inspect_prefix().unwrap(), prefix);
    controller.recover().unwrap();
    assert!(controller.recovery_plan().unwrap().is_empty());
    assert_eq!(read(&controller, 4, 1), data(&[0]));
}

#[test]
fn explicitly_torn_commit_footer_rolls_back_the_full_multi_sector_mapping() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[7, 8])).unwrap();
    controller.write(0, &data(&[5, 6])).unwrap();
    let log = work.device().join("journal.v1");
    let length = fs::metadata(&log).unwrap().len();
    let f = OpenOptions::new().write(true).open(&log).unwrap();
    f.set_len(length - 5).unwrap();
    f.sync_all().unwrap();
    let old = Controller::open(work.device()).unwrap();
    assert!(old.inspect_prefix().unwrap().tail_bytes > 5);
    assert_eq!(read(&old, 0, 2), data(&[7, 8]));
    old.recover().unwrap();
    assert_eq!(old.statistics().unwrap().completed_orphans, 2);
}

#[test]
fn confirmed_batch_survives_failure_to_deliver_the_acknowledgment() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let stopped = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::AfterLogicalCommit, "origin=host"));
    assert!(matches!(
        stopped.write(0, &data(&[3, 4])),
        Err(Error::Fault(_))
    ));
    assert_eq!(read(&controller, 0, 2), data(&[3, 4]));
    assert!(controller.recovery_plan().unwrap().is_empty());
    assert_eq!(controller.statistics().unwrap().host_bytes, 4 * 512);
}

#[test]
fn decision_analysis_reports_the_same_victim_and_reasons_as_execution() {
    let workspace = Workspace::new();
    let mut layout = common::options();
    layout.factory_bad.insert(9);
    let controller = Controller::format(workspace.device(), layout).unwrap();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.trim(0, 2).unwrap();
    let report = controller
        .analyze_maintenance(PlanKind::GarbageCollect)
        .unwrap();
    let plan = report.selected.unwrap();
    assert_eq!(plan.block, 0);
    assert_eq!(report.candidates[9].reason, CandidateReason::BadBlock);
    assert_eq!(
        report.candidates[1].reason,
        CandidateReason::NoReclaimablePages
    );
    assert_eq!(report.candidates[0].available_destination_pages, Some(32));
    assert_eq!(report.candidates[0].net_pages, Some(2));
    let outcome = controller.collect_step().unwrap().unwrap();
    assert_eq!(outcome.source, plan.block);
    assert_eq!(outcome.available_change, plan.expected_available_change);
}

struct PauseCommit {
    signal: mpsc::Sender<()>,
    resume: Mutex<mpsc::Receiver<()>>,
}

impl Checkpoint for PauseCommit {
    fn hit(&self, boundary: Boundary, _: &str) -> Result<()> {
        if boundary == Boundary::BeforeLogicalCommit {
            self.signal.send(()).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .unwrap();
        }
        Ok(())
    }
}

#[test]
fn reader_does_not_observe_a_partially_programmed_span() {
    let workspace = Workspace::new();
    let controller = workspace.format();
    controller.write(0, &data(&[1, 2])).unwrap();
    let (stop, seen) = mpsc::channel();
    let (proceed, resume) = mpsc::channel();
    let paused = controller.clone().with_checkpoints(PauseCommit {
        signal: stop,
        resume: Mutex::new(resume),
    });
    let writer = std::thread::spawn(move || paused.write(0, &data(&[3, 4])).unwrap());
    seen.recv_timeout(Duration::from_secs(10)).unwrap();
    let (response, collected) = mpsc::channel();
    let reader = std::thread::spawn(move || response.send(read(&controller, 0, 2)).unwrap());
    assert!(matches!(
        collected.recv_timeout(Duration::from_millis(60)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    proceed.send(()).unwrap();
    writer.join().unwrap();
    assert_eq!(
        collected.recv_timeout(Duration::from_secs(10)).unwrap(),
        data(&[3, 4])
    );
    reader.join().unwrap();
}

struct BlankHeader;

impl Checkpoint for BlankHeader {
    fn hit(&self, _: Boundary, _: &str) -> Result<()> {
        Ok(())
    }

    fn physical_write_limit(&self, transfer: MediaTransfer) -> Result<usize> {
        Ok(if transfer.kind == TransferKind::PageHeader {
            0
        } else {
            transfer.bytes
        })
    }
}

#[test]
fn blank_slot_under_pending_intent_is_reserved_until_recovery() {
    let work = Workspace::new();
    let controller = work.format();
    let issued = controller.clone().with_checkpoints(BlankHeader);
    let before = controller.statistics().unwrap().inventory.ready_pages;
    assert!(matches!(
        issued.write(4, &data(&[18])),
        Err(Error::Fault(_))
    ));
    let report = controller.statistics().unwrap();
    assert_eq!(report.inventory.held_erased, 1);
    assert_eq!(report.inventory.ready_pages, before - 1);
    assert_eq!(
        controller.plan_write(4, 1).unwrap().status,
        AdmissionStatus::RecoveryRequired
    );
    assert_eq!(
        controller.recovery_plan().unwrap()[0].action,
        RecoveryAction::ReleaseBlankSlot
    );
    controller.recover().unwrap();
    assert_eq!(
        controller.statistics().unwrap().inventory.ready_pages,
        before
    );
}

#[test]
fn read_view_counts_physical_reads_without_materializing_unmapped_sectors() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(3, &data(&[99])).unwrap();
    let mut view = controller.pin_read().unwrap();
    let mut out = Vec::new();
    let receipt = view.read(0, 8, &mut out).unwrap();
    assert_eq!(receipt.lsn, view.lsn());
    assert_eq!(receipt.physical.read_calls, 1);
    assert_eq!(receipt.physical.read_bytes, 568);
    assert_eq!(out, data(&[0, 0, 0, 99, 0, 0, 0, 0]));
}

#[test]
fn rejected_write_and_empty_trim_leave_truncated_tail_for_explicit_recovery() {
    use std::io::Write;
    let work = Workspace::new();
    let controller = work.format();
    let path = work.device().join("journal.v1");
    let mut log = OpenOptions::new().append(true).open(path).unwrap();
    log.write_all(b"FR").unwrap();
    assert!(matches!(controller.write(28, &[1]), Err(Error::Invalid(_))));
    assert_eq!(controller.trim(28, 0).unwrap().removed, 0);
    assert_eq!(controller.inspect_prefix().unwrap().tail_bytes, 2);
    assert_eq!(controller.recover().unwrap().tail_bytes, 0);
}
