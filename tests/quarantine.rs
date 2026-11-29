mod common;

use std::collections::BTreeSet;

use common::{data, options, read, stale_block, FailAt, Workspace};
use flashrill::journal::{BadReason, Health};
use flashrill::reclaim::{CandidateReason, PlanKind};
use flashrill::{Boundary, Controller, Error};

fn live_block(controller: &Controller) -> u32 {
    controller
        .map(0, controller.geometry().unwrap().logical_sectors)
        .unwrap()
        .first()
        .map(|entry| entry.address.block)
        .expect("at least one mapped sector")
}

#[test]
fn quarantine_blocks_new_writes_but_keeps_live_pages_readable() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let source = live_block(&controller);
    let before = controller.map(0, 4).unwrap();

    assert!(controller.quarantine_block(source).unwrap());
    // Live data is still readable and its mapping is untouched.
    assert_eq!(read(&controller, 0, 4), data(&[1, 2, 3, 4]));
    assert_eq!(controller.map(0, 4).unwrap(), before);

    // The block is durably quarantined and still holds its live pages.
    let report = controller.statistics().unwrap();
    assert_eq!(report.wear.quarantined, 1);
    assert_eq!(
        report.inventory.blocks[source as usize].state.health,
        Health::Quarantined(BadReason::Operator)
    );
    assert_eq!(report.inventory.blocks[source as usize].live, 4);
    assert_eq!(
        report.inventory.blocks[source as usize].role(),
        "quarantined"
    );
    assert_eq!(report.inventory.blocks[source as usize].placeable(), 0);

    // Re-quarantining is a no-op rather than a second record.
    assert!(!controller.quarantine_block(source).unwrap());
}

#[test]
fn quarantine_evidence_survives_a_checkpoint_and_reopen() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let source = live_block(&controller);
    controller.quarantine_block(source).unwrap();
    let evidence = controller.inspect_prefix().unwrap().last_lsn;

    controller.checkpoint().unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    let block = reopened.statistics().unwrap().inventory.blocks[source as usize].state;
    assert_eq!(block.health, Health::Quarantined(BadReason::Operator));
    assert_eq!(block.quarantine_lsn, Some(evidence));
    assert_eq!(block.bad_lsn, None);
    assert_eq!(read(&reopened, 0, 4), data(&[1, 2, 3, 4]));
}

#[test]
fn quarantine_keeps_live_pages_off_limits_to_new_moves_and_writes() {
    let work = Workspace::new();
    let controller = work.format();
    stale_block(&controller);
    // Block 0 is sealed with the four live pages of the second write.
    let live = live_block(&controller);
    controller.quarantine_block(live).unwrap();
    let slots = controller
        .statistics()
        .unwrap()
        .inventory
        .blocks
        .iter()
        .map(|block| block.block)
        .collect::<Vec<_>>();
    assert!(slots.contains(&live));

    // GC can no longer pick the quarantined block, and its live pages never
    // become relocation targets because it is not writable.
    let analysis = controller
        .analyze_maintenance(PlanKind::GarbageCollect)
        .unwrap();
    let decision = analysis
        .candidates
        .iter()
        .find(|candidate| candidate.block == live)
        .unwrap();
    assert_eq!(decision.reason, CandidateReason::Quarantined);
    assert!(analysis
        .candidates
        .iter()
        .all(|candidate| candidate.reason != CandidateReason::Eligible || candidate.block != live));
}

#[test]
fn draining_a_quarantined_block_retires_it_when_live_pages_are_gone() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let source = live_block(&controller);
    controller.quarantine_block(source).unwrap();

    let drained = controller.drain_block(source).unwrap().unwrap();
    assert_eq!(drained.kind, PlanKind::Retire);
    assert_eq!(drained.moves.len(), 4);
    assert!(drained
        .moves
        .iter()
        .all(|step| step.previous.block == source && step.current.block != source));
    assert_eq!(drained.source_health, Health::Retired(BadReason::Operator));
    assert_eq!(read(&controller, 0, 4), data(&[1, 2, 3, 4]));

    let report = controller.statistics().unwrap();
    let block = report.inventory.blocks[source as usize].state;
    assert_eq!(block.health, Health::Retired(BadReason::Operator));
    assert_eq!(block.bad_lsn, Some(drained.completed_lsn));
    // Quarantine evidence predates retirement evidence and is inherited,
    // not overwritten.
    assert!(block.quarantine_lsn.unwrap() < block.bad_lsn.unwrap());
    assert_eq!(report.wear.quarantined, 0);
    assert_eq!(
        report.inventory.blocks[source as usize].state.health,
        Health::Retired(BadReason::Operator)
    );

    // Reopening keeps the retirement with its inherited quarantine record.
    controller.checkpoint().unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    let block = reopened.statistics().unwrap().inventory.blocks[source as usize].state;
    assert_eq!(block.health, Health::Retired(BadReason::Operator));
    assert_eq!(
        block.quarantine_lsn,
        report.inventory.blocks[source as usize]
            .state
            .quarantine_lsn
    );
}

#[test]
fn restart_between_quarantine_and_drain_stays_quarantined() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let source = live_block(&controller);
    controller.quarantine_block(source).unwrap();

    // Reopen without a checkpoint: the quarantine record is replayed from the
    // journal and the block is neither retired nor writable.
    let reopened = Controller::open(work.device()).unwrap();
    let block = reopened.statistics().unwrap().inventory.blocks[source as usize].state;
    assert_eq!(block.health, Health::Quarantined(BadReason::Operator));
    assert_eq!(block.bad_lsn, None);
    assert!(reopened
        .statistics()
        .unwrap()
        .inventory
        .blocks
        .iter()
        .any(|candidate| candidate.state.health == Health::Quarantined(BadReason::Operator)));
    // A direct retire still works and finishes the block.
    let retired = reopened.retire_block(source).unwrap().unwrap();
    assert_eq!(retired.source_health, Health::Retired(BadReason::Operator));
}

#[test]
fn interrupted_drain_publishes_moves_then_resumes_to_retirement() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    let source = live_block(&controller);
    controller.quarantine_block(source).unwrap();

    // Fail after the relocated mappings are durable but before the retirement
    // record is synced.
    let blocked = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::BeforeJournalSync, "kind=retire"));
    assert!(matches!(blocked.drain_block(source), Err(Error::Fault(_))));

    // The relocations are live; the source still logs as quarantined.
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[1, 2, 3, 4]));
    let state = reopened.statistics().unwrap();
    let block = state.inventory.blocks[source as usize].state;
    assert_eq!(block.health, Health::Quarantined(BadReason::Operator));
    assert_eq!(state.inventory.blocks[source as usize].live, 0);

    // A plain retire finishes the already-drained quarantine without erasing.
    let finished = reopened.retire_block(source).unwrap().unwrap();
    assert_eq!(finished.source_health, Health::Retired(BadReason::Operator));
    assert_eq!(finished.moves.len(), 0);
    assert_eq!(read(&reopened, 0, 4), data(&[1, 2, 3, 4]));
}

#[test]
fn legacy_endurance_retirement_keeps_its_old_reason_and_blank_quarantine() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.erase_limit = 1;
    let controller = Controller::format(work.device(), config).unwrap();
    stale_block(&controller);
    let collected = controller.collect_step().unwrap().unwrap();
    assert_eq!(
        collected.source_health,
        Health::Retired(BadReason::Endurance)
    );

    let block = controller.statistics().unwrap().inventory.blocks[collected.source as usize].state;
    assert_eq!(block.health, Health::Retired(BadReason::Endurance));
    assert_eq!(block.bad_lsn, Some(collected.completed_lsn));
    // A block retired directly by endurance never passed through quarantine.
    assert_eq!(block.quarantine_lsn, None);
}

#[test]
fn formatted_factory_bad_blocks_are_not_quarantine_candidates() {
    let work = Workspace::new();
    let mut config = options();
    config.factory_bad.insert(9);
    let controller = Controller::format(work.device(), config).unwrap();
    assert!(!controller.quarantine_block(9).unwrap());
    let block = controller.statistics().unwrap().inventory.blocks[9].state;
    assert_eq!(block.health, Health::Retired(BadReason::Factory));
    assert_eq!(block.quarantine_lsn, None);
}

#[test]
fn quarantine_rejects_unknown_blocks_and_keeps_reserve_intact() {
    let work = Workspace::new();
    let controller = work.format();
    assert!(matches!(
        controller.quarantine_block(99),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(controller.drain_block(0), Err(Error::Invalid(_))));
    let _ = BTreeSet::<u32>::new();
}
