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

#[test]
fn trace_write_accepts_optional_temperature_and_rejects_garbage() {
    use flashrill::DataClass;
    let hot = Workload::parse("write 0 2 7 hot\nwrite 2 1 9 cold").unwrap();
    assert!(format!("{hot:?}").contains("Hot"));
    let cold = Workload::parse("write 4 1 3 cold").unwrap();
    assert!(format!("{cold:?}").contains("Cold"));
    // Default (no token) stays hot so legacy traces keep their meaning.
    let legacy = Workload::parse("write 6 1 5").unwrap();
    assert!(format!("{legacy:?}").contains("Hot"));
    let bad = Workload::parse("write 0 1 1 warm");
    assert!(matches!(bad, Err(Error::Invalid(message)) if message.contains("line 1")));
    let _ = DataClass::Hot;
}

#[test]
fn classed_trace_preserves_temperatures_through_reopen_and_gc() {
    let work = Workspace::new();
    let controller = work.format();
    let trace = Workload::parse(
        "write 0 4 11 cold\nwrite 4 4 22 hot\nwrite 8 4 33 cold\ngc\ncheckpoint\nreopen\nread 0 12\n",
    )
    .unwrap();
    trace.run(&controller).unwrap();
    let mapped = controller.map(0, 12).unwrap();
    let classes: Vec<_> = mapped.iter().map(|entry| entry.class).collect();
    use flashrill::DataClass::{Cold, Hot};
    assert_eq!(
        classes,
        vec![Cold, Cold, Cold, Cold, Hot, Hot, Hot, Hot, Cold, Cold, Cold, Cold]
    );
}
