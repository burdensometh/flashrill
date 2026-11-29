mod common;

use common::{data, read, Workspace};
use flashrill::controller::ConditionalTarget;
use flashrill::{Controller, Error};

/// Writes four sectors so block 0 holds the first pages and observe versions.
fn seed(controller: &Controller) -> Vec<ConditionalTarget> {
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let (_, plan) = controller.scan_conditional(&[0, 2]).unwrap();
    assert!(plan.iter().all(|target| target.version.is_some()));
    plan
}

#[test]
fn non_adjacent_targets_publish_together_in_one_commit() {
    let work = Workspace::new();
    let controller = work.format();
    let plan = seed(&controller);
    let receipt = controller
        .write_conditional(&plan, &data(&[81, 83]))
        .unwrap();
    assert_eq!(receipt.entries.len(), 2);
    assert_eq!(receipt.entries[0].lba, 0);
    assert_eq!(receipt.entries[1].lba, 2);
    // Both targets share the one publication LSN returned by the batch.
    assert!(receipt
        .entries
        .iter()
        .all(|entry| entry.program_id <= receipt.lsn));
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[81, 2, 83, 4]));
    // Sector 1 and 3 were untouched and keep their values and versions.
    let before = controller.scan_conditional(&[1, 3]).unwrap().1;
    let after = reopened.scan_conditional(&[1, 3]).unwrap().1;
    assert_eq!(before, after);
}

#[test]
fn overwritten_target_rejects_the_whole_batch_and_keeps_untouched_targets() {
    let work = Workspace::new();
    let controller = work.format();
    let plan = seed(&controller);
    let clean = controller.inspect_prefix().unwrap();
    controller.write(2, &data(&[99])).unwrap();
    let before = controller.map(0, 4).unwrap();
    let error = controller
        .write_conditional(&plan, &data(&[81, 83]))
        .unwrap_err();
    match error {
        Error::Conflict { conflicts } => {
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0].lba, 2);
            assert_eq!(conflicts[0].expected, plan[1].version);
            assert_eq!(conflicts[0].actual, Some(before[2].logical_version));
        }
        other => panic!("unexpected error {other:?}"),
    }
    // Nothing programmed: the checkpoint only advanced by the overwrite's
    // one program intent, one done record and one commit.
    assert_eq!(
        controller.inspect_prefix().unwrap().last_lsn,
        clean.last_lsn + 3
    );
    assert_eq!(controller.map(0, 4).unwrap(), before);
    assert_eq!(read(&controller, 0, 4), data(&[1, 2, 99, 4]));
}

#[test]
fn trimmed_target_is_reported_as_unmapped_conflict() {
    let work = Workspace::new();
    let controller = work.format();
    let plan = seed(&controller);
    controller.trim(2, 1).unwrap();
    let error = controller
        .write_conditional(&plan, &data(&[81, 83]))
        .unwrap_err();
    let Error::Conflict { conflicts } = error else {
        panic!("expected conflict");
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].lba, 2);
    assert_eq!(conflicts[0].expected, plan[1].version);
    assert_eq!(conflicts[0].actual, None);
    assert_eq!(read(&controller, 0, 4), data(&[1, 2, 0, 4]));
}

#[test]
fn unmapped_target_requires_a_hole() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(5, &data(&[7])).unwrap();
    let plan = [
        ConditionalTarget::unmapped(4),
        ConditionalTarget::mapped(5, {
            controller.scan_conditional(&[5]).unwrap().1[0]
                .version
                .unwrap()
        }),
    ];
    controller
        .write_conditional(&plan, &data(&[44, 55]))
        .unwrap();
    assert_eq!(read(&controller, 4, 2), data(&[44, 55]));
    // Now that it is mapped, an unmapped precondition conflicts.
    let stale = [ConditionalTarget::unmapped(4)];
    assert!(matches!(
        controller.write_conditional(&stale, &data(&[1])),
        Err(Error::Conflict { .. })
    ));
}

#[test]
fn physical_relocation_preserves_versions_and_still_matches() {
    let work = Workspace::new();
    let controller = work.format();
    let plan = seed(&controller);
    // GC moves live pages out of block 0 and erases it; versions are stable.
    controller.trim(0, 2).unwrap();
    let step = controller.collect_step().unwrap().unwrap();
    assert_eq!(step.source, 0);
    assert!(step.moves.iter().all(|item| item.lba == 2 || item.lba == 3));
    let moved = controller.map(0, 4).unwrap();
    assert!(moved.iter().all(|entry| entry.address.block != 0));
    assert_eq!(moved[0].logical_version, plan[1].version.unwrap());
    // Only LBA 2 was relocated and is still present; LBA 0 was trimmed.
    let plan = [ConditionalTarget::mapped(2, plan[1].version.unwrap())];
    controller.write_conditional(&plan, &data(&[123])).unwrap();
    assert_eq!(read(&controller, 0, 4), data(&[0, 0, 123, 4]));
}

#[test]
fn block_erase_behind_trim_is_detected() {
    let work = Workspace::new();
    let controller = work.format();
    // Fill a whole block so a later trim makes the block wholly stale.
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let plan = [ConditionalTarget::mapped(1, {
        controller.scan_conditional(&[1]).unwrap().1[0]
            .version
            .unwrap()
    })];
    controller.trim(0, 4).unwrap();
    controller.collect_step().unwrap().unwrap();
    let error = controller
        .write_conditional(&plan, &data(&[9]))
        .unwrap_err();
    assert!(matches!(error, Error::Conflict { ref conflicts } if conflicts[0].actual.is_none()));
    assert_eq!(read(&controller, 0, 4), data(&[0; 4]));
}

#[test]
fn atomic_batch_is_invisible_until_a_single_commit_survives_reopen() {
    let work = Workspace::new();
    let controller = work.format();
    let plan = seed(&controller);
    // Fail the checkout at the logical commit: physical pages exist but must
    // not be readable until recovery removes them.
    let failing = controller.clone().with_checkpoints(common::FailAt(
        Boundary::BeforeLogicalCommit,
        "origin=host count=2",
    ));
    assert!(matches!(
        failing.write_conditional(&plan, &data(&[9, 8])),
        Err(Error::Fault(_))
    ));
    assert_eq!(read(&controller, 0, 4), data(&[1, 2, 3, 4]));
    // Recover abandons the two orphan pages; the old map is intact.
    controller.recover().unwrap();
    assert_eq!(read(&controller, 0, 4), data(&[1, 2, 3, 4]));
    assert_eq!(controller.statistics().unwrap().pending_programs, 0);
    // A retry now publishes both targets together.
    controller.write_conditional(&plan, &data(&[9, 8])).unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[9, 2, 8, 4]));
}

#[test]
fn check_conditional_reports_conflicts_without_side_effects() {
    let work = Workspace::new();
    let controller = work.format();
    let plan = seed(&controller);
    controller.check_conditional(&plan).unwrap();
    let clean = controller.inspect_prefix().unwrap();
    controller.write(0, &data(&[5])).unwrap();
    assert!(matches!(
        controller.check_conditional(&plan),
        Err(Error::Conflict { .. })
    ));
    // The check never wrote anything; the overwrite above is all that changed.
    let current = controller.inspect_prefix().unwrap();
    assert_eq!(current.last_lsn, clean.last_lsn + 3);
}

#[test]
fn second_handle_observing_a_change_wins_the_conditional_check() {
    let work = Workspace::new();
    let first = work.format();
    let plan = seed(&first);
    let second = Controller::open(work.device()).unwrap();
    // A separate handle overwrites one target after the plan was scanned.
    second.write(0, &data(&[50])).unwrap();
    let error = first
        .write_conditional(&plan, &data(&[81, 83]))
        .unwrap_err();
    assert!(matches!(error, Error::Conflict { ref conflicts }
        if conflicts.len() == 1 && conflicts[0].lba == 0));
    assert_eq!(read(&second, 0, 4), data(&[50, 2, 3, 4]));
}

#[test]
fn cli_conditional_command_publishes_and_reports_conflicts() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let version = controller.scan_conditional(&[0]).unwrap().1[0]
        .version
        .unwrap();
    let plan = work.path().join("plan");
    std::fs::write(&plan, format!("# lba version\n0 {version}\n")).unwrap();
    let payload = work.path().join("payload");
    std::fs::write(&payload, data(&[90])).unwrap();
    let bin = env!("CARGO_BIN_EXE_flashrill");
    let output = std::process::Command::new(bin)
        .arg("--root")
        .arg(work.device())
        .arg("write-conditional")
        .arg(&plan)
        .arg(&payload)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(read(&controller, 0, 4), data(&[90, 2, 3, 4]));

    // Reusing the now-stale plan is rejected with exit code 7.
    let stale = std::process::Command::new(bin)
        .arg("--root")
        .arg(work.device())
        .arg("write-conditional")
        .arg(&plan)
        .arg(&payload)
        .output()
        .unwrap();
    assert_eq!(stale.status.code(), Some(7));
    assert!(String::from_utf8_lossy(&stale.stderr).contains("LBA 0"));
    assert_eq!(read(&controller, 0, 4), data(&[90, 2, 3, 4]));
}

#[test]
fn empty_and_invalid_plans_are_rejected_without_writing() {
    let work = Workspace::new();
    let controller = work.format();
    let clean = controller.inspect_prefix().unwrap();
    assert!(controller
        .write_conditional(&[], &[])
        .unwrap()
        .entries
        .is_empty());
    assert_eq!(controller.inspect_prefix().unwrap(), clean);
    assert!(matches!(
        controller.write_conditional(&[ConditionalTarget::mapped(28, 1)], &data(&[1])),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        controller.write_conditional(
            &[
                ConditionalTarget::mapped(0, 1),
                ConditionalTarget::mapped(0, 2)
            ],
            &data(&[1, 2])
        ),
        Err(Error::Invalid(_))
    ));
    // Payload length must match the number of targets.
    assert!(matches!(
        controller.write_conditional(&[ConditionalTarget::mapped(0, 1)], &data(&[1, 2])),
        Err(Error::Invalid(_))
    ));
}

use flashrill::Boundary;
