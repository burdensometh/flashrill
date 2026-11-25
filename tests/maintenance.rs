mod common;

use common::{data, options, read, stale_block, Workspace};
use flashrill::journal::{BadReason, Health};
use flashrill::reclaim::PlanKind;
use flashrill::{Controller, Error};

#[test]
fn reserve_is_not_host_space_but_can_complete_a_live_page_collection() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 3;
    config.geometry.logical_sectors = 8;
    let controller = Controller::format(work.device(), config).unwrap();
    controller
        .write(0, &data(&[1, 2, 3, 4, 5, 6, 7, 8]))
        .unwrap();
    assert_eq!(controller.statistics().unwrap().inventory.host_pages, 0);
    assert!(matches!(
        controller.write(0, &data(&[9])),
        Err(Error::NoSpace { .. })
    ));
    controller.trim(0, 2).unwrap();
    let preview = controller.plan_write(0, 2).unwrap();
    assert_eq!(
        preview.status,
        flashrill::controller::AdmissionStatus::AfterForegroundGc
    );
    assert_eq!(preview.estimated_after_step, Some(2));
    let plan = controller.plan_gc().unwrap().unwrap();
    assert_eq!(plan.live_pages, 2);
    let receipt = controller
        .write(0, &data(&[9, 10]))
        .unwrap()
        .foreground_gc
        .unwrap();
    assert_eq!(receipt.kind, PlanKind::GarbageCollect);
    assert_eq!(
        receipt.moves.iter().map(|m| m.lba).collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert!(receipt
        .moves
        .iter()
        .all(|item| item.previous.block != item.current.block));
    assert!(receipt.completed_lsn > receipt.publication_lsn);
    assert_eq!(read(&controller, 0, 8), data(&[9, 10, 3, 4, 5, 6, 7, 8]));
    let cap = controller.statistics().unwrap();
    assert_eq!(cap.moved_pages, 2);
    assert_eq!(cap.erased_blocks, 1);
    assert_eq!(cap.inventory.host_pages, 0);
}

#[test]
fn static_leveling_moves_cold_live_pages_to_better_worn_slots() {
    let work = Workspace::new();
    let controller = work.format();
    stale_block(&controller);
    assert_eq!(controller.collect_step().unwrap().unwrap().source, 0);
    let before = controller.map(0, 4).unwrap();
    let candidate = controller.plan_wear().unwrap().unwrap();
    assert_eq!(candidate.block, 1);
    let result = controller.level_step().unwrap().unwrap();
    assert_eq!(result.kind, PlanKind::Wear);
    assert!(result
        .moves
        .iter()
        .all(|m| m.current.block == 0 && m.current.epoch == 1));
    let after = controller.map(0, 4).unwrap();
    assert!(before
        .iter()
        .zip(after)
        .all(|(old, new)| old.logical_version == new.logical_version
            && old.program_id != new.program_id));
    assert_eq!(read(&controller, 0, 4), data(&[21, 22, 23, 24]));
    assert_eq!(
        controller.statistics().unwrap().program_origins,
        [8, 0, 4, 0]
    );
}

#[test]
fn factory_operator_and_endurance_retirement_have_distinct_records() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.erase_limit = 1;
    config.factory_bad.insert(9);
    let controller = Controller::format(work.device(), config).unwrap();
    stale_block(&controller);
    let collected = controller.collect_step().unwrap().unwrap();
    assert_eq!(collected.source, 0);
    assert_eq!(
        collected.source_health,
        Health::Retired(BadReason::Endurance)
    );
    let operator = controller.retire_block(1).unwrap().unwrap();
    assert_eq!(operator.moves.len(), 4);
    assert_eq!(operator.source_health, Health::Retired(BadReason::Operator));
    assert!(controller.retire_block(1).unwrap().is_none());
    controller.checkpoint().unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    let report = reopened.statistics().unwrap();
    assert_eq!(report.wear.retired, 3);
    assert_eq!(
        report.inventory.blocks[0].state.bad_lsn,
        Some(collected.completed_lsn)
    );
    assert_eq!(
        report.inventory.blocks[1].state.bad_lsn,
        Some(operator.completed_lsn)
    );
    assert_eq!(
        report.inventory.blocks[9].state.health,
        Health::Retired(BadReason::Factory)
    );
    assert_eq!(report.inventory.blocks[9].state.bad_lsn, Some(0));
    assert_eq!(read(&reopened, 0, 4), data(&[21, 22, 23, 24]));
}

#[test]
fn retirement_without_room_keeps_active_map_and_health() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 3;
    config.geometry.logical_sectors = 8;
    let controller = Controller::format(work.device(), config).unwrap();
    controller
        .write(0, &data(&[1, 2, 3, 4, 5, 6, 7, 8]))
        .unwrap();
    let old = controller.map(0, 8).unwrap();
    assert!(matches!(
        controller.retire_block(0),
        Err(Error::NoSpace { .. })
    ));
    assert_eq!(controller.map(0, 8).unwrap(), old);
    assert_eq!(
        controller.statistics().unwrap().inventory.blocks[0]
            .state
            .health,
        Health::Ready
    );
}
