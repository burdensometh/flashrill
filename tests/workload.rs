mod common;

use common::Workspace;
use flashrill::telemetry::Workload;
use flashrill::Error;

#[test]
fn workload_checks_sector_data_and_accounting_after_reopen() {
    let work = Workspace::new();
    let controller = work.format();
    let commands = Workload::parse(
        "write 0 4 180\nwrite 0 4 28\ngc\nwear\ntrim 0 2\ncheckpoint\nreopen\nread 0 6\n",
    )
    .unwrap();
    let run = commands.run(&controller).unwrap();
    assert_eq!(run.checked_sectors, 6);
    assert_eq!(run.host_bytes, 4096);
    assert_eq!(run.programmed_bytes, 6144);
    assert_eq!(run.erased_blocks, 2);
    assert_eq!(run.moved_pages, 4);
    assert_eq!(run.trim_pages, 2);
    assert_eq!(run.timings["write"].samples, 2);
    assert_eq!(
        run.steps.last().unwrap().verified_crc32c,
        Some(run.final_crc32c)
    );
    assert!(matches!(commands.run(&controller), Err(Error::Invalid(_))));
}

#[test]
fn invalid_later_trace_stops_before_an_earlier_write() {
    let work = Workspace::new();
    let controller = work.format();
    assert!(Workload::parse("write 0 1 1\nwear surprise").is_err());
    let invalid = Workload::parse("write 0 1 27\nread 28 2").unwrap();
    assert!(
        matches!(invalid.run(&controller), Err(Error::Invalid(message)) if message.contains("line 2"))
    );
    assert_eq!(controller.inspect_prefix().unwrap().last_lsn, 0);
}
