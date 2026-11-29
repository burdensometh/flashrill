mod common;

use common::{data, read, Workspace};
use flashrill::controller::AdmissionStatus;
use flashrill::reclaim::MaintenanceBudget;
use flashrill::{Controller, Error, FormatOptions, Geometry};

use std::collections::BTreeSet;
use std::io::Cursor;

fn multistep_options() -> FormatOptions {
    FormatOptions {
        geometry: Geometry {
            blocks: 6,
            pages_per_block: 4,
            sector_bytes: 512,
            logical_sectors: 20,
            reserve_pages: 4,
            erase_limit: 100,
            wear_gap: 1,
        },
        factory_bad: BTreeSet::new(),
    }
}

/// Builds three net-+1 GC victims: blocks 0, 1, 2 each hold three live pages
/// and one stale page. Every reclaim step moves three pages and returns one
/// net host page, so a large host write needs several chained steps.
fn three_victims(controller: &Controller) {
    // Fill blocks 0..=2 with lba 0..12.
    controller.write(0, &data(&[1; 12])).unwrap();
    // Overwrite one sector per block to create a stale slot in each. These
    // land in block 3, leaving blocks 0/1/2 at three live + one stale.
    for lba in [0u64, 4, 8] {
        controller.write(lba, &data(&[9])).unwrap();
    }
}

#[test]
fn zero_budget_still_uses_existing_erased_pages_without_maintenance() {
    let work = Workspace::new();
    let controller = work.format();
    let before = controller.statistics().unwrap();
    let receipt = controller
        .write_within(0, &data(&[1, 2]), MaintenanceBudget::foreground_off())
        .unwrap();
    assert!(receipt.foreground_maintenance.is_empty());
    assert_eq!(receipt.foreground_gc, None);
    let after = controller.statistics().unwrap();
    assert_eq!(after.erased_blocks, before.erased_blocks);
    assert_eq!(after.moved_pages, before.moved_pages);
    assert_eq!(read(&controller, 0, 2), data(&[1, 2]));
}

#[test]
fn zero_budget_rejects_when_reclamation_is_required_and_publishes_nothing() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), multistep_options()).unwrap();
    three_victims(&controller);

    let host_before = controller.statistics().unwrap().host_bytes;
    let map_before = controller.map(0, 12).unwrap();
    let lsn_before = controller.inspect_prefix().unwrap().last_lsn;

    let result = controller.write_within(12, &data(&[7; 8]), MaintenanceBudget::foreground_off());
    assert!(matches!(result, Err(Error::NoSpace { .. })));

    // No host mapping, no host bytes and no journal event may be published.
    assert_eq!(controller.statistics().unwrap().host_bytes, host_before);
    assert_eq!(controller.map(0, 12).unwrap(), map_before);
    assert_eq!(controller.inspect_prefix().unwrap().last_lsn, lsn_before);
    // The untouched logical range still reads as holes.
    assert_eq!(read(&controller, 12, 8), vec![0u8; 8 * 512]);
    // No maintenance ran under a zero budget.
    assert_eq!(controller.statistics().unwrap().erased_blocks, 0);
}

#[test]
fn erase_cap_bounds_actual_steps_and_a_rejected_write_commits_no_host_span() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), multistep_options()).unwrap();
    three_victims(&controller);

    let host_before = controller.statistics().unwrap().host_bytes;

    // One erase frees only one net host page, still short of the eight-page
    // request. The step itself is durable, but no host span may publish.
    let limited =
        controller.write_within(12, &data(&[7; 8]), MaintenanceBudget::new(usize::MAX, 1));
    assert!(matches!(limited, Err(Error::NoSpace { .. })));

    let stats = controller.statistics().unwrap();
    assert_eq!(stats.erased_blocks, 1);
    assert_eq!(stats.moved_pages, 3);
    assert_eq!(stats.host_bytes, host_before);
    // Confirmed erase capacity is now part of the allocatable pool.
    assert!(stats.inventory.host_pages >= 6);
}

#[test]
fn move_cap_blocks_a_step_whose_live_count_exceeds_the_remaining_budget() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), multistep_options()).unwrap();
    three_victims(&controller);

    // Each victim moves three pages; a two-page cap forbids even the first.
    let result = controller.write_within(12, &data(&[7; 8]), MaintenanceBudget::new(2, usize::MAX));
    assert!(matches!(result, Err(Error::NoSpace { .. })));
    let stats = controller.statistics().unwrap();
    assert_eq!(stats.erased_blocks, 0);
    assert_eq!(stats.moved_pages, 0);
}

#[test]
fn sufficient_budget_chains_steps_and_the_receipt_reports_real_work() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), multistep_options()).unwrap();
    three_victims(&controller);

    let receipt = controller
        .write_within(12, &data(&[7; 8]), MaintenanceBudget::new(9, 3))
        .unwrap();
    // Three net-+1 victims are reclaimed to gather eight host pages.
    assert_eq!(receipt.foreground_maintenance.erased_blocks, 3);
    assert_eq!(receipt.foreground_maintenance.moved_pages, 9);
    assert_eq!(receipt.foreground_maintenance.reports.len(), 3);
    assert_eq!(receipt.foreground_gc.unwrap().source, 0);
    assert_eq!(read(&controller, 12, 8), data(&[7; 8]));

    let stats = controller.statistics().unwrap();
    assert_eq!(stats.erased_blocks, 3);
    assert_eq!(stats.moved_pages, 9);
}

#[test]
fn after_a_budgeted_failure_explicit_maintenance_allows_retrying_the_same_write() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), multistep_options()).unwrap();
    three_victims(&controller);

    let payload = data(&[7; 8]);
    let first = controller.write_within(12, &payload, MaintenanceBudget::new(usize::MAX, 1));
    assert!(matches!(first, Err(Error::NoSpace { .. })));

    // Two remaining net-+1 victims finish the reclamation explicitly.
    assert!(controller.collect_step().unwrap().is_some());
    assert!(controller.collect_step().unwrap().is_some());

    // A zero-budget retry now succeeds purely from already-erased pages.
    let retry = controller
        .write_within(12, &payload, MaintenanceBudget::foreground_off())
        .unwrap();
    assert!(retry.foreground_maintenance.is_empty());
    assert_eq!(read(&controller, 12, 8), payload);
}

#[test]
fn admission_plan_matches_budgeted_execution_step_for_step() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), multistep_options()).unwrap();
    three_victims(&controller);

    let plan = controller
        .plan_write_within(12, 8, MaintenanceBudget::new(9, 3))
        .unwrap();
    assert_eq!(plan.status, AdmissionStatus::AfterForegroundGc);
    assert_eq!(plan.budget_use.steps, 3);
    assert_eq!(plan.budget_use.moved_pages, 9);
    assert_eq!(plan.budget_use.erased_blocks, 3);
    assert_eq!(plan.maintenance.len(), 3);
    assert!(plan.projected_available >= 8);
    assert!(!plan.budget_limited);

    let blocked = controller
        .plan_write_within(12, 8, MaintenanceBudget::new(usize::MAX, 1))
        .unwrap();
    assert_eq!(blocked.status, AdmissionStatus::BudgetExhausted);
    assert!(blocked.budget_limited);
    assert_eq!(blocked.budget_use.erased_blocks, 1);
    assert!(blocked.projected_available < 8);

    let off = controller
        .plan_write_within(12, 8, MaintenanceBudget::foreground_off())
        .unwrap();
    assert_eq!(off.status, AdmissionStatus::BudgetExhausted);
    assert_eq!(off.budget_use.steps, 0);
}

#[test]
fn budget_constructors_express_their_documented_caps() {
    assert!(MaintenanceBudget::foreground_off().is_zero());
    assert!(!MaintenanceBudget::legacy_single_step().is_zero());
    assert!(!MaintenanceBudget::unlimited().is_zero());
    assert_eq!(
        MaintenanceBudget::foreground_off(),
        MaintenanceBudget::new(0, 0)
    );
    assert_eq!(MaintenanceBudget::default(), MaintenanceBudget::unlimited());
    assert_eq!(MaintenanceBudget::legacy_single_step().max_erased_blocks, 1);
}

#[test]
fn streaming_write_enforces_the_same_budget_and_can_chain_steps() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), multistep_options()).unwrap();
    three_victims(&controller);
    let payload = data(&[5; 8]);

    // The streaming spool path honors a zero budget and publishes nothing.
    let blocked = controller.write_from_within(
        12,
        8,
        &mut Cursor::new(&payload),
        MaintenanceBudget::foreground_off(),
    );
    assert!(matches!(blocked, Err(Error::NoSpace { .. })));
    assert_eq!(controller.statistics().unwrap().erased_blocks, 0);

    // A sufficient budget chains the same steps through the streaming path.
    let receipt = controller
        .write_from_within(
            12,
            8,
            &mut Cursor::new(&payload),
            MaintenanceBudget::new(9, 3),
        )
        .unwrap();
    assert_eq!(receipt.foreground_maintenance.erased_blocks, 3);
    assert_eq!(receipt.foreground_maintenance.moved_pages, 9);
    assert_eq!(read(&controller, 12, 8), payload);
}

#[test]
fn a_short_stream_is_rejected_before_any_budgeted_maintenance_runs() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), multistep_options()).unwrap();
    three_victims(&controller);
    let lsn_before = controller.inspect_prefix().unwrap().last_lsn;

    // Declare eight sectors but supply only seven; the spool check must fail
    // before the writable session performs maintenance or programs anything.
    let short = data(&[1; 7]);
    let result = controller.write_from_within(
        12,
        8,
        &mut Cursor::new(&short),
        MaintenanceBudget::new(9, 3),
    );
    assert!(matches!(result, Err(Error::Invalid(_))));
    assert_eq!(controller.inspect_prefix().unwrap().last_lsn, lsn_before);
    assert_eq!(controller.statistics().unwrap().erased_blocks, 0);
}
