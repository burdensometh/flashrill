mod common;

use std::fs;
use std::path::Path;

use common::{data, read, FailAt, Workspace};
use flashrill::{Boundary, Controller, Error};

fn v1_fixture(dir: &Path, name: &str) -> Controller {
    let origin = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("samples/v1")
        .join(name);
    fs::create_dir(dir).unwrap();
    for name in ["image.bin", "journal.v1", "checkpoint.v1", "device.lock"] {
        fs::copy(origin.join(name), dir.join(name)).unwrap();
    }
    Controller::open(dir).unwrap()
}

#[test]
fn v1_checkpoint_upgrades_to_v2_while_keeping_every_receipt_and_version() {
    let work = Workspace::new();
    let device = work.path().join("upgraded");
    let controller = v1_fixture(&device, "clean");

    // Snapshot the full mapping before the upgrade.
    let before = controller.map(0, 28).unwrap();
    assert!(device.join("checkpoint.v1").exists());
    assert!(!device.join("checkpoint.v2").exists());

    controller.checkpoint().unwrap();

    // The upgrade swaps the file rather than leaving two opinions behind.
    assert!(device.join("checkpoint.v2").exists());
    assert!(!device.join("checkpoint.v1").exists());

    let reopened = Controller::open(&device).unwrap();
    assert_eq!(reopened.map(0, 28).unwrap(), before);
    assert_eq!(read(&reopened, 0, 3), read(&controller, 0, 3));

    // The upgraded device keeps serving ordinary writes, trims and GC.
    reopened.write(2, &data(&[9])).unwrap();
    reopened.trim(0, 1).unwrap();
    reopened.collect_step().unwrap();
    reopened.checkpoint().unwrap();
    let again = Controller::open(&device).unwrap();
    assert!(device.join("checkpoint.v2").exists());
    assert!(!device.join("checkpoint.v1").exists());
    assert_eq!(read(&again, 1, 2), data(&[255, 9]));
    assert!(again.audit().unwrap().problems.is_empty());
}

#[test]
fn large_contiguous_mapping_reopens_compact_and_serves_point_reads_and_gc_plans() {
    let work = Workspace::new();
    let mut config = common::options();
    config.geometry.blocks = 32;
    config.geometry.pages_per_block = 16;
    config.geometry.reserve_pages = 32;
    config.geometry.logical_sectors = 400;
    let controller = Controller::format(work.device(), config).unwrap();
    let payload = data(&(0..200_u8).collect::<Vec<_>>());
    controller.write(0, &payload).unwrap();
    controller.checkpoint().unwrap();
    assert!(work.device().join("checkpoint.v2").exists());

    // Reopen touches only the run covering the requested sector; the other
    // 199 sectors stay encoded as runs rather than materialized receipts.
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 150, 1), data(&[150]));
    assert!(reopened.plan_gc().is_ok());
    assert_eq!(read(&reopened, 0, 200), payload);
    assert!(reopened.verify().unwrap().damaged.is_empty());
}

#[test]
fn split_runs_keep_untouched_sides_through_overwrite_trim_and_relocation() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4, 5, 6, 7, 8])).unwrap();
    let original = controller.map(0, 8).unwrap();
    controller.checkpoint().unwrap();

    // Overwrite the middle and trim another middle sector. Before any
    // relocation the untouched sides keep their exact physical receipts.
    controller.write(3, &data(&[99, 99])).unwrap();
    controller.trim(6, 1).unwrap();
    let split = controller.map(0, 8).unwrap();
    for lba in [0_u64, 1, 2, 7] {
        let kept = original.iter().find(|entry| entry.lba == lba).unwrap();
        let now = split.iter().find(|entry| entry.lba == lba).unwrap();
        assert_eq!(now, kept, "LBA {lba} receipt changed by split");
    }

    // Relocation moves physical pages but must preserve every logical
    // version sector by sector, including the untouched sides.
    controller.collect_step().unwrap();
    controller.level_step().ok();
    controller.checkpoint().unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    let current = reopened.map(0, 8).unwrap();
    for lba in [0_u64, 1, 2, 3, 4, 5, 7] {
        let expected_version = original
            .iter()
            .find(|entry| entry.lba == lba)
            .map(|entry| entry.logical_version);
        let now = current.iter().find(|entry| entry.lba == lba).unwrap();
        if lba == 3 || lba == 4 {
            // Host overwrite establishes fresh logical versions.
            assert_eq!(now.logical_version, now.program_id);
        } else {
            assert_eq!(
                Some(now.logical_version),
                expected_version,
                "LBA {lba} logical version changed across relocation"
            );
        }
    }
    assert!(current.iter().all(|entry| entry.lba != 6));
    assert_eq!(
        read(&reopened, 0, 8),
        data(&[1, 2, 3, 99, 99, 6, 0, 8])
    );
    assert!(reopened.verify().unwrap().damaged.is_empty());
}

#[test]
fn stale_v1_left_by_an_interrupted_upgrade_is_ignored_then_reaped() {
    let work = Workspace::new();
    let device = work.path().join("selfheal");
    let controller = v1_fixture(&device, "clean");
    let expected = read(&controller, 0, 3);
    controller.checkpoint().unwrap();
    assert!(device.join("checkpoint.v2").exists());

    // Replant a genuine v1 checkpoint to simulate a crash between the v2
    // rename and the v1 unlink. v2 must stay authoritative.
    let legacy = work.path().join("legacy");
    v1_fixture(&legacy, "clean");
    fs::copy(
        legacy.join("checkpoint.v1"),
        device.join("checkpoint.v1"),
    )
    .unwrap();
    let reopened = Controller::open(&device).unwrap();
    assert_eq!(read(&reopened, 0, 3), expected);

    // The next checkpoint self-heals by removing the redundant v1 opinion.
    reopened.checkpoint().unwrap();
    assert!(device.join("checkpoint.v2").exists());
    assert!(!device.join("checkpoint.v1").exists());
    assert_eq!(read(&Controller::open(&device).unwrap(), 0, 3), expected);
}

#[test]
fn failed_install_before_publish_leaves_the_v1_checkpoint_intact() {
    let work = Workspace::new();
    let device = work.path().join("held");
    let controller = v1_fixture(&device, "trimmed");
    let failing = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::BeforeCheckpointInstall, "checkpoint"));
    assert!(matches!(failing.checkpoint(), Err(Error::Fault(_))));

    // No v2 opinion was installed; the v1 checkpoint still opens normally.
    assert!(device.join("checkpoint.v1").exists());
    assert!(!device.join("checkpoint.v2").exists());
    let recovered = Controller::open(&device).unwrap();
    assert_eq!(read(&recovered, 0, 4), data(&[34, 0, 34, 0]));
    recovered.checkpoint().unwrap();
    assert!(device.join("checkpoint.v2").exists());
}

#[test]
fn install_after_publish_keeps_v2_and_the_covered_journal_prefix() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(1, &data(&[7, 8])).unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::AfterCheckpointInstall, "checkpoint"));
    assert!(matches!(failing.checkpoint(), Err(Error::Fault(_))));

    // v2 is durable; the journal still holds its covered prefix until compaction.
    assert!(work.device().join("checkpoint.v2").exists());
    assert!(!work.device().join("checkpoint.v1").exists());
    let reopened = Controller::open(work.device()).unwrap();
    let info = reopened.inspect_prefix().unwrap();
    assert_eq!(info.last_lsn, info.checkpoint_lsn);
    assert_eq!(read(&reopened, 1, 2), data(&[7, 8]));
    controller.checkpoint().unwrap();
    let compact = controller.inspect_prefix().unwrap();
    assert_eq!(compact.journal_base_lsn, compact.last_lsn);
}

#[test]
fn corrupt_and_truncated_v2_checkpoints_are_rejected() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3])).unwrap();
    controller.checkpoint().unwrap();
    let path = work.device().join("checkpoint.v2");

    let good = fs::read(&path).unwrap();
    let mut flipped = good.clone();
    let crc_byte = flipped.len() - 8;
    flipped[crc_byte] ^= 0x01;
    fs::write(&path, flipped).unwrap();
    assert!(matches!(
        Controller::open(work.device()),
        Err(Error::Corrupt(_))
    ));

    fs::write(&path, &good[..good.len() - 12]).unwrap();
    assert!(matches!(
        Controller::open(work.device()),
        Err(Error::Corrupt(_))
    ));
    fs::write(&path, good).unwrap();
    assert!(Controller::open(work.device()).is_ok());
}
