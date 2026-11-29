mod common;

use common::{data, read, Workspace};
use flashrill::telemetry::{LogicalRange, RangeCounters};
use flashrill::{Boundary, Controller, Error, FormatOptions};

fn ranges() -> Vec<LogicalRange> {
    vec![
        LogicalRange::new(0, 12).unwrap(),
        LogicalRange::new(12, 28).unwrap(),
    ]
}

fn ranged_options() -> FormatOptions {
    let mut options = common::options();
    options.account_ranges = ranges();
    options
}

fn bucket<'a>(controller: &'a Controller, label: &str) -> RangeCounters {
    let report = controller.statistics().unwrap();
    report
        .ranges
        .iter()
        .find(|item| match (&item.range, label) {
            (Some(range), "0:12") | (Some(range), "0:8") => range.start == 0,
            (Some(range), "12:28") => range.start == 12 && range.end == 28,
            (Some(range), "8:16") => range.start == 8 && range.end == 16,
            (None, "unknown") => true,
            _ => false,
        })
        .unwrap_or_else(|| panic!("missing partition {label}"))
        .counters
}

#[test]
fn host_writes_split_actual_sectors_across_declared_ranges() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), ranged_options()).unwrap();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.write(20, &data(&[5, 6, 7, 8])).unwrap();
    // A request straddling the range boundary is charged per sector.
    controller.write(10, &data(&[9; 4])).unwrap();

    let first = bucket(&controller, "0:12");
    let second = bucket(&controller, "12:28");
    assert_eq!(first.host_bytes, 6 * 512);
    assert_eq!(first.programmed_bytes, 6 * 512);
    assert_eq!(first.write_amplification(), Some(1.0));
    assert_eq!(second.host_bytes, 6 * 512);
    assert_eq!(second.programmed_bytes, 6 * 512);
    assert_eq!(bucket(&controller, "unknown"), RangeCounters::default());

    let report = controller.statistics().unwrap();
    let totals = report
        .ranges
        .iter()
        .fold(RangeCounters::default(), |mut acc, item| {
            acc.add(item.counters).unwrap();
            acc
        });
    assert_eq!(totals.host_bytes, report.host_bytes);
    assert_eq!(totals.programmed_bytes, report.programmed_bytes);
}

#[test]
fn relocation_physical_writes_are_charged_to_the_live_page_range() {
    let work = Workspace::new();
    let mut config = common::options();
    config.geometry.blocks = 6;
    config.geometry.logical_sectors = 16;
    config.account_ranges = vec![
        LogicalRange::new(0, 8).unwrap(),
        LogicalRange::new(8, 16).unwrap(),
    ];
    let controller = Controller::format(work.device(), config).unwrap();
    controller.write(0, &data(&[1; 8])).unwrap();
    controller.write(8, &data(&[2; 4])).unwrap();
    // Overwrite the start of block 0 and trim one sector so its remaining
    // live page must be relocated when the block is collected.
    controller.write(0, &data(&[3; 2])).unwrap();
    controller.trim(1, 1).unwrap();
    let report = controller.collect_step().unwrap().unwrap();
    assert_eq!(report.moves.len(), 1);
    assert_eq!(report.moves[0].lba, 0);

    let owner = bucket(&controller, "0:8");
    let other = bucket(&controller, "8:16");
    assert_eq!(owner.moved_bytes, 512);
    assert_eq!(owner.programmed_bytes, owner.host_bytes + 512);
    assert!(owner.write_amplification().unwrap() > 1.0);
    assert_eq!(other.moved_bytes, 0);

    let stats = controller.statistics().unwrap();
    let totals = stats
        .ranges
        .iter()
        .fold(RangeCounters::default(), |mut acc, item| {
            acc.add(item.counters).unwrap();
            acc
        });
    assert_eq!(totals.moved_bytes, stats.moved_pages * 512);
    assert_eq!(totals.programmed_bytes, stats.programmed_bytes);
}

#[test]
fn completed_orphan_pages_enter_only_the_numerator_of_their_range() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), ranged_options()).unwrap();
    controller.write(0, &data(&[1, 2])).unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(common::FailAt(Boundary::AfterPageSync, "program="));
    assert!(matches!(
        failing.write(0, &data(&[7, 8])),
        Err(Error::Fault(_))
    ));
    let reopened = Controller::open(work.device()).unwrap();
    reopened.recover().unwrap();

    let first = bucket(&reopened, "0:12");
    // One sector was fully programmed but never published: numerator only.
    assert_eq!(first.orphan_bytes, 512);
    assert_eq!(first.host_bytes, 2 * 512);
    assert_eq!(first.programmed_bytes, 3 * 512);
    assert_eq!(reopened.statistics().unwrap().completed_orphans, 1);
    assert_eq!(read(&reopened, 0, 2), data(&[1, 2]));
}

#[test]
fn torn_programs_charge_nothing_to_any_range() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), ranged_options()).unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(common::FailAt(Boundary::ProgramHeader, "program="));
    assert!(matches!(
        failing.write(2, &data(&[255])),
        Err(Error::Fault(_))
    ));
    controller.recover().unwrap();
    for item in &controller.statistics().unwrap().ranges {
        assert_eq!(item.counters, RangeCounters::default());
    }
    assert_eq!(controller.statistics().unwrap().abandoned_torn, 1);
}

#[test]
fn pre_attach_history_becomes_the_unknown_partition_and_stays_frozen() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.write(20, &data(&[5, 6, 7, 8])).unwrap();
    assert!(controller.statistics().unwrap().ranges.is_empty());

    controller.attach_ranges(ranges()).unwrap();
    let unknown = bucket(&controller, "unknown");
    assert_eq!(unknown.host_bytes, 8 * 512);
    assert_eq!(unknown.programmed_bytes, 8 * 512);
    assert_eq!(bucket(&controller, "0:12"), RangeCounters::default());

    // New traffic is attributed; the unknown partition never changes again.
    controller.write(0, &data(&[9])).unwrap();
    assert_eq!(bucket(&controller, "unknown"), unknown);
    assert_eq!(bucket(&controller, "0:12").host_bytes, 512);

    // Re-attaching is rejected rather than double counting.
    assert!(matches!(
        controller.attach_ranges(ranges()),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn ranges_survive_reopen_and_checkpoint_with_conserved_totals() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), ranged_options()).unwrap();
    controller.write(0, &data(&[1; 4])).unwrap();
    controller.write(20, &data(&[2; 4])).unwrap();
    controller.checkpoint().unwrap();
    let before = controller.statistics().unwrap();

    let reopened = Controller::open(work.device()).unwrap();
    let after = reopened.statistics().unwrap();
    assert_eq!(before.ranges, after.ranges);
    assert_eq!(before.host_bytes, after.host_bytes);

    // More activity after reopen still conserves against device totals.
    reopened.write(8, &data(&[3; 4])).unwrap();
    reopened.checkpoint().unwrap();
    let again = Controller::open(work.device()).unwrap();
    let report = again.statistics().unwrap();
    let totals = report
        .ranges
        .iter()
        .fold(RangeCounters::default(), |mut acc, item| {
            acc.add(item.counters).unwrap();
            acc
        });
    assert_eq!(totals.host_bytes, report.host_bytes);
    assert_eq!(totals.programmed_bytes, report.programmed_bytes);
    assert_eq!(totals.orphan_bytes, report.completed_orphans * 512);
    assert_eq!(totals.moved_bytes, report.moved_pages * 512);
}

#[test]
fn range_definitions_are_validated_for_order_overlap_and_bounds() {
    let work = Workspace::new();
    let controller = work.format();
    // An inverted interval is rejected at construction.
    assert!(LogicalRange::new(4, 2).is_err());
    let overlapping = vec![
        LogicalRange::new(0, 12).unwrap(),
        LogicalRange::new(10, 20).unwrap(),
    ];
    assert!(matches!(
        controller.attach_ranges(overlapping),
        Err(Error::Invalid(_))
    ));
    let out_of_bounds = vec![LogicalRange::new(20, 29).unwrap()];
    assert!(matches!(
        controller.attach_ranges(out_of_bounds),
        Err(Error::Invalid(_))
    ));
    // A failed attach leaves no ledger behind.
    assert!(controller.statistics().unwrap().ranges.is_empty());
}

#[test]
fn writes_outside_declared_ranges_go_to_unknown_but_still_conserve() {
    let work = Workspace::new();
    let mut config = common::options();
    // Only the first twelve sectors belong to a declared range.
    config.account_ranges = vec![LogicalRange::new(0, 12).unwrap()];
    let controller = Controller::format(work.device(), config).unwrap();
    controller.write(0, &data(&[1; 4])).unwrap();
    controller.write(20, &data(&[2; 4])).unwrap();
    assert_eq!(bucket(&controller, "0:12").host_bytes, 4 * 512);
    assert_eq!(bucket(&controller, "unknown").host_bytes, 4 * 512);
    let report = controller.statistics().unwrap();
    let total: u64 = report.ranges.iter().map(|r| r.counters.host_bytes).sum();
    assert_eq!(total, report.host_bytes);
}

#[test]
fn orphan_recovery_then_checkpoint_keeps_a_conserved_ledger() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), ranged_options()).unwrap();
    controller.write(0, &data(&[1, 2])).unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(common::FailAt(Boundary::AfterPageSync, "program="));
    assert!(matches!(
        failing.write(0, &data(&[7, 8])),
        Err(Error::Fault(_))
    ));
    // Reopen, reconcile, then checkpoint and reopen again: every transition
    // must keep the partitions summing to the device totals.
    let reopened = Controller::open(work.device()).unwrap();
    reopened.recover().unwrap();
    assert_conservation(&reopened);
    reopened.checkpoint().unwrap();
    let again = Controller::open(work.device()).unwrap();
    assert_conservation(&again);
    let first = bucket(&again, "0:12");
    assert_eq!(first.orphan_bytes, 512);
    assert_eq!(first.host_bytes, 2 * 512);
}

fn assert_conservation(controller: &Controller) {
    let report = controller.statistics().unwrap();
    let totals = report
        .ranges
        .iter()
        .fold(RangeCounters::default(), |mut acc, item| {
            acc.add(item.counters).unwrap();
            acc
        });
    assert_eq!(totals.host_bytes, report.host_bytes);
    assert_eq!(totals.programmed_bytes, report.programmed_bytes);
    assert_eq!(totals.moved_bytes, report.moved_pages * 512);
    assert_eq!(totals.orphan_bytes, report.completed_orphans * 512);
}

#[test]
fn parse_ranges_accepts_comma_and_semicolon_separated_intervals() {
    use flashrill::telemetry::parse_ranges;
    let parsed = parse_ranges("0:12, 12:28;24:28").unwrap();
    assert_eq!(
        parsed,
        vec![
            LogicalRange::new(0, 12).unwrap(),
            LogicalRange::new(12, 28).unwrap(),
            LogicalRange::new(24, 28).unwrap(),
        ]
    );
    assert!(parse_ranges("12").is_err());
    assert!(parse_ranges("").is_err());
}

#[test]
fn stale_sidecar_after_crash_is_caught_up_from_the_journal() {
    use std::fs;
    let work = Workspace::new();
    let device = work.device();
    let controller = Controller::format(&device, ranged_options()).unwrap();
    controller.write(0, &data(&[1; 4])).unwrap();
    controller.checkpoint().unwrap();
    // Files at LSN A: keep the sidecar snapshot. The journal is compacted to A.
    let sidecar_a = work.path().join("ranges-a.v1");
    fs::copy(device.join("ranges.v1"), &sidecar_a).unwrap();

    // New attributed traffic lands in journal frames after base A.
    controller.write(20, &data(&[2; 4])).unwrap();
    let healthy = controller.statistics().unwrap();

    // Emulate a crash in the checkpoint window: the new checkpoint at LSN B is
    // durable and the journal still carries frames (A, B], but ranges.v1 was
    // never replaced and remains the LSN-A snapshot.
    let journal_b = work.path().join("journal-b.v1");
    fs::copy(device.join("journal.v1"), &journal_b).unwrap();
    controller.checkpoint().unwrap();
    let checkpoint_b = work.path().join("checkpoint-b.v1");
    fs::copy(device.join("checkpoint.v1"), &checkpoint_b).unwrap();

    // Rebuild the on-disk crash layout from the captured artifacts.
    fs::copy(&checkpoint_b, device.join("checkpoint.v1")).unwrap();
    fs::copy(&journal_b, device.join("journal.v1")).unwrap();
    fs::copy(&sidecar_a, device.join("ranges.v1")).unwrap();

    let recovered = Controller::open(&device).unwrap();
    let report = recovered.statistics().unwrap();
    assert_eq!(report.ranges, healthy.ranges);
    assert_eq!(bucket(&recovered, "12:28").host_bytes, 4 * 512);
    assert_eq!(bucket(&recovered, "0:12").host_bytes, 4 * 512);
    assert_eq!(bucket(&recovered, "unknown"), RangeCounters::default());
    assert_conservation(&recovered);

    // A subsequent checkpoint rewrites an up-to-date sidecar that reopens
    // identically even after the journal is compacted again.
    recovered.checkpoint().unwrap();
    let reopened = Controller::open(&device).unwrap();
    assert_eq!(reopened.statistics().unwrap().ranges, report.ranges);
}
