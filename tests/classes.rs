mod common;

use common::{data, options, read, Workspace};
use flashrill::mapping::DataClass;
use flashrill::reclaim::PlanKind;
use flashrill::{Controller, Error};

fn class_of(controller: &Controller, lba: u64) -> DataClass {
    let entries = controller.map(lba, 1).unwrap();
    assert_eq!(entries.len(), 1);
    entries[0].class
}

#[test]
fn writes_carry_a_class_and_overwrite_changes_it() {
    let work = Workspace::new();
    let controller = work.format();
    // Default writes are hot.
    controller.write(0, &data(&[1, 2])).unwrap();
    assert_eq!(class_of(&controller, 0), DataClass::Hot);
    assert_eq!(class_of(&controller, 1), DataClass::Hot);

    // An explicit cold overwrite republished both sectors as cold.
    controller
        .write_class(0, &data(&[3, 4]), DataClass::Cold)
        .unwrap();
    assert_eq!(class_of(&controller, 0), DataClass::Cold);
    assert_eq!(class_of(&controller, 1), DataClass::Cold);

    // Switching back to hot is also allowed.
    controller
        .write_class(1, &data(&[5]), DataClass::Hot)
        .unwrap();
    assert_eq!(class_of(&controller, 0), DataClass::Cold);
    assert_eq!(class_of(&controller, 1), DataClass::Hot);
}

#[test]
fn class_survives_reopen_checkpoint_and_relocation() {
    let work = Workspace::new();
    let controller = work.format();
    controller
        .write_class(0, &data(&[1, 2, 3, 4]), DataClass::Cold)
        .unwrap();
    controller.write(4, &data(&[5, 6, 7, 8])).unwrap();
    // Trim two cold sectors so the cold block becomes the GC victim. The two
    // surviving cold pages must be relocated with their class preserved.
    controller.trim(0, 2).unwrap();
    let report = controller.collect_step().unwrap().unwrap();
    assert_eq!(report.kind, PlanKind::GarbageCollect);
    assert_eq!(report.moves.len(), 2);
    assert!(report
        .moves
        .iter()
        .all(|move_receipt| move_receipt.class == DataClass::Cold));
    assert!(report
        .moves
        .iter()
        .all(|move_receipt| move_receipt.lba >= 2 && move_receipt.lba < 4));

    controller.checkpoint().unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    // The relocated survivors remain cold; the hot block was never moved.
    for lba in 2..4 {
        assert_eq!(class_of(&reopened, lba), DataClass::Cold);
    }
    for lba in 4..8 {
        assert_eq!(class_of(&reopened, lba), DataClass::Hot);
    }
    assert_eq!(read(&reopened, 0, 8), data(&[0, 0, 3, 4, 5, 6, 7, 8]));
}

#[test]
fn hot_and_cold_writes_settle_into_separate_blocks() {
    let work = Workspace::new();
    let controller = work.format();
    controller
        .write_class(0, &data(&[1, 2, 3, 4]), DataClass::Cold)
        .unwrap();
    controller.write(4, &data(&[5, 6, 7, 8])).unwrap();
    let cold_blocks: std::collections::BTreeSet<u32> = controller
        .map(0, 4)
        .unwrap()
        .iter()
        .map(|entry| entry.address.block)
        .collect();
    let hot_blocks: std::collections::BTreeSet<u32> = controller
        .map(4, 4)
        .unwrap()
        .iter()
        .map(|entry| entry.address.block)
        .collect();
    assert!(cold_blocks.is_disjoint(&hot_blocks));
    let stats = controller.statistics().unwrap();
    assert_eq!(stats.live_cold_pages, 4);
    assert_eq!(stats.live_hot_pages, 4);
    assert_eq!(
        stats.inventory.pools[DataClass::Cold as usize].live_pages,
        4
    );
    assert_eq!(stats.inventory.pools[DataClass::Hot as usize].live_pages, 4);
}

#[test]
fn classified_layout_skips_cold_pages_during_pressure_gc() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 6;
    config.geometry.pages_per_block = 8;
    config.geometry.reserve_pages = 8;
    config.geometry.logical_sectors = 24;
    let controller = Controller::format(work.device(), config).unwrap();

    // Eight cold long-lived sectors, then hot churn across the rest.
    let cold = data(&[7; 8]);
    controller.write_class(0, &cold, DataClass::Cold).unwrap();
    let mut round = vec![9u8; 16 * 512];
    for _ in 0..12 {
        for byte in round.chunks_mut(512) {
            byte[0] = byte[0].wrapping_add(1);
        }
        let mut placed = false;
        while !placed {
            match controller.write(8, &round) {
                Ok(_) => placed = true,
                Err(Error::NoSpace { .. }) => {
                    controller.collect_step().unwrap();
                }
                Err(other) => panic!("{other:?}"),
            }
        }
    }
    while controller.collect_step().unwrap().is_some() {}

    let stats = controller.statistics().unwrap();
    // Every cold page is still on its original cold blocks: zero cold moves.
    assert_eq!(stats.live_cold_pages, 8);
    let cold_moved = stats
        .inventory
        .blocks
        .iter()
        .filter(|block| block.class == Some(DataClass::Cold))
        .map(|block| block.state.erase_count)
        .sum::<u64>();
    assert_eq!(cold_moved, 0, "cold blocks were never reclaimed");
    assert_eq!(read(&controller, 0, 8), cold);
}

#[test]
fn same_capacity_mixed_load_moves_fewer_cold_pages_than_unclassified() {
    fn drive(cold: bool) -> (u64, Vec<u8>) {
        let work = Workspace::new();
        let mut config = options();
        config.geometry.blocks = 6;
        config.geometry.pages_per_block = 8;
        config.geometry.reserve_pages = 8;
        config.geometry.logical_sectors = 24;
        let controller = Controller::format(work.device(), config).unwrap();
        let write = |lba: u64, bytes: &[u8]| {
            if cold {
                controller.write_class(lba, bytes, DataClass::Cold)
            } else {
                controller.write(lba, bytes)
            }
        };
        write(0, &data(&[1; 4])).unwrap();
        controller.write(8, &data(&[2; 4])).unwrap();
        write(4, &data(&[3; 4])).unwrap();
        controller.write(12, &data(&[4; 4])).unwrap();
        controller.write(16, &data(&[5; 4])).unwrap();
        controller.write(20, &data(&[6; 4])).unwrap();
        for round in 0..12u8 {
            let payload = data(&[20 + round; 4]);
            for lba in [8, 12, 16, 20] {
                let mut placed = false;
                while !placed {
                    match controller.write(lba, &payload) {
                        Ok(_) => placed = true,
                        Err(Error::NoSpace { .. }) => {
                            controller.collect_step().unwrap();
                        }
                        Err(other) => panic!("{other:?}"),
                    }
                }
            }
        }
        while controller.collect_step().unwrap().is_some() {}
        let stats = controller.statistics().unwrap();
        let mut out = Vec::new();
        controller.read(0, 24, &mut out).unwrap();
        (stats.moved_pages, out)
    }

    let (baseline_moves, baseline_bytes) = drive(false);
    let (classified_moves, classified_bytes) = drive(true);
    assert!(
        classified_moves < baseline_moves,
        "classified moves ({classified_moves}) must beat baseline ({baseline_moves})"
    );
    assert_eq!(classified_bytes, baseline_bytes, "cold readback must match");
}

#[test]
fn write_plan_reports_per_pool_quota_and_target_space() {
    let work = Workspace::new();
    let controller = work.format();
    controller
        .write_class(0, &data(&[1, 2, 3, 4]), DataClass::Cold)
        .unwrap();
    let plan = controller.plan_write_class(8, 2, DataClass::Cold).unwrap();
    let cold = &plan.pools[DataClass::Cold as usize];
    let hot = &plan.pools[DataClass::Hot as usize];
    assert_eq!(cold.assigned_blocks, 1);
    assert_eq!(cold.target_pages, 4);
    assert_eq!(cold.live_pages, 4);
    assert_eq!(hot.assigned_blocks, 0);
    assert_eq!(hot.target_pages, 0);
    // Floating blocks back both quotas, so neither pool is stranded.
    assert_eq!(cold.host_quota, plan.immediately_available);
    assert_eq!(hot.host_quota, plan.immediately_available);
}

#[test]
fn gc_step_borrows_the_reserve_and_restores_it_afterward() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 3;
    config.geometry.logical_sectors = 8;
    let controller = Controller::format(work.device(), config).unwrap();
    controller
        .write(0, &data(&[1, 2, 3, 4, 5, 6, 7, 8]))
        .unwrap();
    let reserve = controller.statistics().unwrap().inventory.reserve_pages;
    controller.trim(0, 2).unwrap();
    // Host space is exhausted; only the protected reserve remains.
    assert_eq!(controller.statistics().unwrap().inventory.host_pages, 0);
    // A reclaim step may still complete by borrowing reserve pages.
    let report = controller.collect_step().unwrap().unwrap();
    assert_eq!(report.kind, PlanKind::GarbageCollect);
    // The erase that ends the step restores the protected pages.
    assert!(controller.statistics().unwrap().inventory.ready_pages >= reserve);
    assert_eq!(read(&controller, 0, 8), data(&[0, 0, 3, 4, 5, 6, 7, 8]));
}
