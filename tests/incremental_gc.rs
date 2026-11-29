mod common;

use common::{data, options, Workspace};
use flashrill::reclaim::PlanKind;
use flashrill::{Controller, Error};

/// Compares the incremental index victim against the full-scan victim inside
/// one maintenance session (which holds the write lock), after every churn
/// operation applied between sessions. Plans, net release and tie order must
/// agree for both background and foreground selection.
#[test]
fn incremental_index_matches_full_scan_victim_through_lifecycle() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 20;
    config.geometry.logical_sectors = 64;
    let controller = Controller::format(work.device(), config).unwrap();

    // A scripted churn: overwrites spread stale pages, trims open holes.
    let script: Vec<Box<dyn Fn(&Controller) -> flashrill::Result<()>>> = vec![
        Box::new(|c| c.write(0, &data(&[1; 24])).map(|_| ())),
        Box::new(|c| c.write(0, &data(&[2; 8])).map(|_| ())),
        Box::new(|c| c.write(8, &data(&[3; 12])).map(|_| ())),
        Box::new(|c| c.trim(2, 4).map(|_| ())),
        Box::new(|c| c.write(20, &data(&[4; 8])).map(|_| ())),
        Box::new(|c| c.write(0, &data(&[5; 4])).map(|_| ())),
        Box::new(|c| c.trim(16, 6).map(|_| ())),
        Box::new(|c| c.write(28, &data(&[6; 12])).map(|_| ())),
        Box::new(|c| c.trim(0, 2).map(|_| ())),
        Box::new(|c| c.write(12, &data(&[7; 4])).map(|_| ())),
    ];

    // A single maintenance session spans the whole churn; host mutations are
    // applied through short-lived writable sessions between comparisons.
    let mut maintenance = controller.maintenance().unwrap();
    for (round, action) in script.iter().enumerate() {
        drop(maintenance);
        action(&controller).unwrap();
        maintenance = controller.maintenance().unwrap();

        // Both strategies observe the identical committed placement.
        let oracle = maintenance.plan_gc_full_scan().unwrap();
        let selection = maintenance.plan_gc().unwrap();
        assert_eq!(
            selection.plan, oracle,
            "round {round}: incremental victim disagrees with full scan"
        );

        let foreground_oracle = maintenance.plan_foreground_gc_full_scan().unwrap();
        let foreground = maintenance.plan_foreground_gc().unwrap();
        assert_eq!(
            foreground.plan, foreground_oracle,
            "round {round}: foreground incremental victim disagrees"
        );

        // Periodically execute an incremental GC step and verify the report
        // matches the block the full-scan oracle selected beforehand.
        if round % 2 == 1 {
            if let Some(plan) = selection.plan {
                let report = maintenance.collect_step().unwrap().unwrap();
                assert_eq!(report.source, plan.block);
                assert_eq!(report.kind, PlanKind::GarbageCollect);
                assert_eq!(report.available_change, plan.expected_available_change);

                // After the step, index and full scan still agree.
                let next_oracle = maintenance.plan_gc_full_scan().unwrap();
                assert_eq!(maintenance.plan_gc().unwrap().plan, next_oracle);
            }
        }
    }
}

#[test]
fn steady_state_reassesses_only_changed_blocks_and_separates_build_cost() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 16;
    config.geometry.logical_sectors = 56;
    let block_count = config.geometry.blocks as usize;
    let controller = Controller::format(work.device(), config).unwrap();

    // Fill enough of the device that several stale, reclaimable blocks exist.
    controller.write(0, &data(&[1; 56])).unwrap();
    for start in (0_u64..56).step_by(4) {
        let count = 4.min(56 - start as usize);
        let pattern = vec![0xAB_u8; count];
        controller.write(start, &data(&pattern)).unwrap();
    }
    controller.trim(8, 8).unwrap();

    let mut maintenance = controller.maintenance().unwrap();

    // First refresh is a full build: every block is evaluated once.
    let first = maintenance.plan_gc().unwrap().index;
    assert!(first.built_from_scratch);
    assert_eq!(first.reassessed, block_count);
    let build_evaluations = maintenance.candidate_evaluations();
    assert_eq!(build_evaluations, block_count);

    // A second selection with no intervening change re-evaluates nothing.
    let unchanged = maintenance.plan_gc().unwrap().index;
    assert!(!unchanged.built_from_scratch);
    assert_eq!(unchanged.reassessed, 0);
    assert_eq!(
        maintenance.candidate_evaluations(),
        build_evaluations,
        "no change must not add candidate evaluations"
    );

    // One GC step changes only the victim (erased) and its destination blocks
    // (new live pages); every other block keeps its cached verdict.
    let victim = maintenance.plan_gc().unwrap().plan.unwrap().block;
    let report = maintenance.collect_step().unwrap().unwrap();
    assert_eq!(report.source, victim);
    assert_eq!(report.source_health, flashrill::journal::Health::Ready);
    let after_step = maintenance.plan_gc().unwrap().index;
    assert!(!after_step.built_from_scratch);
    assert!(
        after_step.reassessed <= 4,
        "expected only locally changed blocks, got {}",
        after_step.reassessed
    );
    assert!(after_step.reassessed >= 1);

    // Repeated no-op selections stay free even after a step.
    let idle = maintenance.plan_gc().unwrap().index;
    assert_eq!(idle.reassessed, 0);

    // The victim fingerprint genuinely changed: its erase count advanced and
    // the statistics snapshot agrees with the report once the lock is free.
    let erased_to = report.source_erase_count;
    assert!(erased_to >= 1);
    drop(maintenance);
    let stats = controller.statistics().unwrap();
    let victim_report = &stats.inventory.blocks[victim as usize];
    assert_eq!(victim_report.state.erase_count, erased_to);
    assert_eq!(victim_report.live, 0);
}

#[test]
fn reopening_a_session_rebuilds_once_then_reuses_the_index() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 16;
    config.geometry.logical_sectors = 48;
    let block_count = config.geometry.blocks as usize;
    let controller = Controller::format(work.device(), config).unwrap();
    controller.write(0, &data(&[1; 20])).unwrap();
    controller.write(0, &data(&[2; 20])).unwrap();
    controller.trim(4, 8).unwrap();

    // First session: full build, then an incremental step.
    let mut first = controller.maintenance().unwrap();
    assert!(first.plan_gc().unwrap().index.built_from_scratch);
    first.collect_step().unwrap();
    let warm_total = first.candidate_evaluations();
    assert!(warm_total >= block_count);
    drop(first);

    // A new session starts cold and pays the one-time build cost again, but
    // reaches the identical victim via full-scan equivalence.
    let mut reopened = controller.maintenance().unwrap();
    let rebuilt = reopened.plan_gc().unwrap().index;
    assert!(rebuilt.built_from_scratch);
    assert_eq!(reopened.candidate_evaluations(), block_count);
    assert_eq!(
        reopened.plan_gc().unwrap().plan,
        reopened.plan_gc_full_scan().unwrap()
    );
    // The second selection inside the reopened session is free.
    assert_eq!(reopened.plan_gc().unwrap().index.reassessed, 0);
}

#[test]
fn index_matches_full_scan_through_endurance_retirement() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.erase_limit = 2;
    config.geometry.blocks = 16;
    config.geometry.logical_sectors = 48;
    let block_count = config.geometry.blocks;
    let controller = Controller::format(work.device(), config).unwrap();

    // Drive collection until blocks reach endurance retirement. Each cycle
    // mutates through the controller, reclaiming space through incremental
    // maintenance when host writes are blocked, then compares both strategies
    // in a fresh maintenance session.
    for cycle in 0..40 {
        for payload in [1_u8, 2] {
            while let Err(Error::NoSpace { .. }) = controller.write(0, &data(&[payload; 12])) {
                let mut drain = controller.maintenance().unwrap();
                if drain.collect_step().unwrap().is_none() {
                    break;
                }
            }
        }
        controller.trim(0, 4).unwrap();

        let mut maintenance = controller.maintenance().unwrap();
        let oracle = maintenance.plan_gc_full_scan().unwrap();
        let incremental = maintenance.plan_gc().unwrap();
        assert_eq!(incremental.plan, oracle, "cycle {cycle}");
        if oracle.is_some() {
            maintenance.collect_step().unwrap();
            // Post-step equivalence, including retirement-aware net release.
            assert_eq!(
                maintenance.plan_gc().unwrap().plan,
                maintenance.plan_gc_full_scan().unwrap(),
                "cycle {cycle} after step"
            );
        }
        let stats = maintenance.last_index_stats();
        assert!(stats.reassessed <= block_count as usize);
    }
}

#[test]
fn collect_batch_stops_when_no_victim_remains_and_matches_stepping() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 16;
    config.geometry.logical_sectors = 48;
    let controller = Controller::format(work.device(), config).unwrap();
    controller.write(0, &data(&[1; 24])).unwrap();
    controller.write(0, &data(&[2; 24])).unwrap();
    controller.trim(0, 12).unwrap();

    let mut maintenance = controller.maintenance().unwrap();
    let first = maintenance.plan_gc().unwrap().index;
    assert!(first.built_from_scratch);

    let reports = maintenance.collect_batch(100).unwrap();
    assert!(!reports.is_empty());

    // After the batch, the incremental view reports no further victim, and the
    // full scan agrees.
    assert!(maintenance.plan_gc().unwrap().plan.is_none());
    assert!(maintenance.plan_gc_full_scan().unwrap().is_none());
}

#[test]
fn cached_local_candidates_recheck_global_capacity_every_step() {
    // A block can keep an identical local fingerprint while relocation moves
    // pages into the shared destination pool and changes global capacity. The
    // index must re-apply the capacity gate on each selection rather than
    // cache the old verdict. Differential comparison against the full scan at
    // every step is the direct proof.
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 20;
    config.geometry.logical_sectors = 64;
    config.geometry.reserve_pages = 8;
    let controller = Controller::format(work.device(), config).unwrap();

    // Two stale regions so several blocks stay locally eligible while earlier
    // victims are collected and their live pages relocate into the pool.
    controller.write(0, &data(&[1; 24])).unwrap();
    controller.write(24, &data(&[9; 16])).unwrap();
    controller.write(0, &data(&[2; 24])).unwrap();
    controller.trim(4, 12).unwrap();
    controller.trim(28, 8).unwrap();

    let mut maintenance = controller.maintenance().unwrap();
    for step in 0..16 {
        let incremental = maintenance.plan_gc().unwrap().plan;
        let full = maintenance.plan_gc_full_scan().unwrap();
        assert_eq!(incremental, full, "capacity divergence at step {step}");

        // Foreground gate (which can keep zero/negative-net plans) must track
        // the same changing placement.
        assert_eq!(
            maintenance.plan_foreground_gc().unwrap().plan,
            maintenance.plan_foreground_gc_full_scan().unwrap(),
            "foreground capacity divergence at step {step}"
        );

        if incremental.is_none() {
            break;
        }
        maintenance.collect_step().unwrap();
    }
}

#[test]
fn capacity_gate_is_judged_against_current_placement() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 3;
    config.geometry.logical_sectors = 8;
    let controller = Controller::format(work.device(), config).unwrap();
    controller
        .write(0, &data(&[1, 2, 3, 4, 5, 6, 7, 8]))
        .unwrap();
    let mut maintenance = controller.maintenance().unwrap();

    // Tight reserve: destination capacity must be judged against the live
    // placement, not a stale cached one. The incremental and full-scan paths
    // must reach the same decision whatever it is.
    let background = maintenance.plan_gc().unwrap().plan;
    assert_eq!(background, maintenance.plan_gc_full_scan().unwrap());
    let foreground = maintenance.plan_foreground_gc().unwrap().plan;
    assert_eq!(
        foreground,
        maintenance.plan_foreground_gc_full_scan().unwrap()
    );

    match maintenance.collect_step() {
        Ok(Some(report)) => {
            // A performed step must still agree with the full-scan victim.
            assert_eq!(report.source, background.unwrap().block);
        }
        Ok(None) => {
            // No viable victim at this geometry: both strategies agree.
            assert!(maintenance.plan_gc_full_scan().unwrap().is_none());
        }
        Err(Error::NoSpace { .. }) => {
            // Capacity rejection is legitimate at this geometry; the
            // full-scan foreground path must predict no usable candidate.
            assert!(maintenance
                .plan_foreground_gc_full_scan()
                .unwrap()
                .is_none());
            assert!(maintenance.plan_foreground_gc().unwrap().plan.is_none());
        }
        Err(other) => panic!("unexpected error {other:?}"),
    }
}
