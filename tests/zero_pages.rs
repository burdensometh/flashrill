mod common;

use std::fs;

use common::{data, read, Workspace};
use flashrill::media::{Image, Slot};
use flashrill::Controller;

fn workspace() -> Workspace {
    Workspace::new()
}

#[test]
fn zero_sector_stays_mapped_but_skips_the_payload_write() {
    let work = workspace();
    let controller = work.format();
    // Two ordinary sectors around one all-zero sector and one all-FF sector.
    let receipt = controller.write(1, &data(&[7, 0, 255])).unwrap();
    assert_eq!(receipt.entries.len(), 3);

    let stats = controller.statistics().unwrap();
    assert_eq!(stats.host_bytes, 3 * 512);
    // Logical cost: every acknowledged sector was published as a page.
    assert_eq!(stats.programmed_bytes, 3 * 512);
    assert_eq!(stats.program_origins, [3, 0, 0, 0]);
    // Payload cost: only the ordinary and the all-FF sectors were written.
    assert_eq!(stats.elided_pages, 1);
    assert_eq!(stats.payload_bytes, 2 * 512);
    assert_eq!(stats.write_amplification(), Some(2.0 / 3.0));

    // The zero sector is mapped and occupies a live slot.
    let map = controller.map(2, 1).unwrap();
    assert_eq!(map.len(), 1);
    assert_eq!(map[0].lba, 2);
    let image = Image::open(work.device().join("image.bin"), false).unwrap();
    match image.slot(map[0].address).unwrap() {
        Slot::Programmed(tag) => {
            assert!(tag.zero, "zero payload must be marked on the page header")
        }
        other => panic!("expected a programmed slot, got {other:?}"),
    }
    // The physical payload bytes of the zero page remain erased.
    let bytes = fs::read(work.device().join("image.bin")).unwrap();
    let start = image.payload_offset(map[0].address).unwrap() as usize;
    assert!(bytes[start..start + 512].iter().all(|byte| *byte == 0xff));
    // The all-FF sector is an ordinary page and does write its payload.
    let ff = controller.map(3, 1).unwrap();
    let ff_start = image.payload_offset(ff[0].address).unwrap() as usize;
    assert!(bytes[ff_start..ff_start + 512]
        .iter()
        .all(|byte| *byte == 0xff));
    match image.slot(ff[0].address).unwrap() {
        Slot::Programmed(tag) => assert!(!tag.zero),
        other => panic!("expected a programmed slot, got {other:?}"),
    }

    // Sparse read mixes an ordinary page, a zero page and unmapped holes.
    assert_eq!(read(&controller, 0, 5), data(&[0, 7, 0, 255, 0]));
    assert_eq!(controller.verify().unwrap().damaged.len(), 0);
    assert_eq!(controller.audit().unwrap().problems.len(), 0);
}

#[test]
fn trim_is_what_removes_a_zero_mapping() {
    let work = workspace();
    let controller = work.format();
    controller.write(4, &data(&[1, 0, 2])).unwrap();
    assert_eq!(controller.map(5, 1).unwrap().len(), 1);
    // Overwriting the zero sector with another zero keeps it mapped with a
    // fresh logical version.
    let before = controller.map(5, 1).unwrap();
    let after = controller.write(5, &data(&[0])).unwrap();
    assert_ne!(before[0].logical_version, after.entries[0].logical_version);
    assert_eq!(controller.map(5, 1).unwrap().len(), 1);
    assert_eq!(controller.statistics().unwrap().elided_pages, 2);

    let trimmed = controller.trim(5, 1).unwrap();
    assert_eq!(trimmed.removed, 1);
    assert!(controller.map(5, 1).unwrap().is_empty());
    // After TRIM the span is a hole, still reading as zeros.
    assert_eq!(read(&controller, 4, 3), data(&[1, 0, 2]));
}

#[test]
fn relocation_keeps_the_zero_value_and_logical_version() {
    let work = workspace();
    let controller = work.format();
    // Fill block 0, then overwrite the two odd sectors so block 0 keeps a live
    // zero page (LBA 0) and a live ordinary page (LBA 1) plus two stale slots.
    controller.write(0, &data(&[0, 11, 0, 12])).unwrap();
    controller.write(2, &data(&[21, 22])).unwrap();
    let before = controller.map(0, 4).unwrap();
    let elided_before = controller.statistics().unwrap().elided_pages;
    assert_eq!(elided_before, 2);

    let report = controller.collect_step().unwrap().unwrap();
    assert_eq!(report.source, 0);
    assert_eq!(report.moves.len(), 2);
    // The moved zero page is re-elided at its destination.
    let stats = controller.statistics().unwrap();
    assert_eq!(stats.elided_pages, elided_before + 1);

    let after = controller.map(0, 4).unwrap();
    // Only the two pages that lived in the collected block moved.
    let moved = before
        .iter()
        .zip(after.iter())
        .filter(|(old, new)| old.address != new.address)
        .count();
    assert_eq!(moved, 2);
    for (old, new) in before.iter().zip(after.iter()) {
        assert_eq!(old.lba, new.lba);
        assert_eq!(old.logical_version, new.logical_version);
    }
    // Zero sectors stay zero and the ordinary sectors keep their bytes.
    assert_eq!(read(&controller, 0, 4), data(&[0, 11, 21, 22]));
    let image = Image::open(work.device().join("image.bin"), false).unwrap();
    for entry in after {
        match image.slot(entry.address).unwrap() {
            Slot::Programmed(tag) => assert_eq!(tag.zero, entry.lba == 0),
            other => panic!("expected a programmed slot, got {other:?}"),
        }
    }
}

#[test]
fn both_costs_survive_reopen_with_and_without_a_checkpoint() {
    let work = workspace();
    let controller = work.format();
    controller.write(0, &data(&[0, 0, 9, 0])).unwrap();
    let recorded = controller.statistics().unwrap();
    assert_eq!(recorded.host_bytes, 4 * 512);
    assert_eq!(recorded.elided_pages, 3);
    assert_eq!(recorded.payload_bytes, 512);

    // Journal replay after dropping the handle reproduces the same costs.
    drop(controller);
    let reopened = Controller::open(work.device()).unwrap();
    let replayed = reopened.statistics().unwrap();
    assert_eq!(replayed.host_bytes, recorded.host_bytes);
    assert_eq!(replayed.programmed_bytes, recorded.programmed_bytes);
    assert_eq!(replayed.elided_pages, recorded.elided_pages);
    assert_eq!(replayed.payload_bytes, recorded.payload_bytes);

    // A compacted checkpoint preserves the elided counter too.
    reopened.checkpoint().unwrap();
    let compacted = Controller::open(work.device()).unwrap();
    let report = compacted.statistics().unwrap();
    assert_eq!(report.elided_pages, 3);
    assert_eq!(report.payload_bytes, 512);
    assert_eq!(report.programmed_bytes, 4 * 512);
    assert_eq!(read(&compacted, 0, 4), data(&[0, 0, 9, 0]));
    assert_eq!(compacted.verify().unwrap().valid, 4);
}

#[test]
fn v1_ordinary_pages_and_new_zero_pages_read_together() {
    let work = workspace();
    // Reuse the shipped v1 clean image (an ordinary 0x11 sector and one all-FF
    // sector) and add a fresh zero sector next to it.
    let origin = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/v1/clean");
    let dir = work.path().join("mixed");
    fs::create_dir(&dir).unwrap();
    for name in ["image.bin", "journal.v1", "checkpoint.v1", "device.lock"] {
        fs::copy(origin.join(name), dir.join(name)).unwrap();
    }
    let controller = Controller::open(&dir).unwrap();
    // LBA 0 is the old ordinary page, LBA 1 the old all-FF page, LBA 2 is a hole.
    controller.write(2, &data(&[0])).unwrap();
    // LBA 3 becomes a new zero page.
    let stats = controller.statistics().unwrap();
    assert_eq!(stats.elided_pages, 1);
    assert_eq!(read(&controller, 0, 4), data(&[17, 255, 0, 0]));
    let map = controller.map(0, 4).unwrap();
    assert_eq!(map.len(), 3);
    // The pre-existing pages keep their original logical versions (1 and 3).
    assert_eq!(map[0].logical_version, 1);
    assert_eq!(map[1].logical_version, 3);
    assert!(map[2].program_id > map[1].program_id);
}

#[test]
fn pre_extension_v1_checkpoint_loads_with_zero_elision() {
    // The shipped samples were produced before the elided counter existed;
    // their checkpoint body has only the eleven v1 counters. It must still
    // load and report zero elided pages.
    let work = workspace();
    let dir = work.path().join("legacy");
    fs::create_dir(&dir).unwrap();
    let origin = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/v1/trimmed");
    for name in ["image.bin", "journal.v1", "checkpoint.v1", "device.lock"] {
        fs::copy(origin.join(name), dir.join(name)).unwrap();
    }
    let controller = Controller::open(&dir).unwrap();
    let report = controller.statistics().unwrap();
    assert_eq!(report.elided_pages, 0);
    assert_eq!(report.payload_bytes, report.programmed_bytes);
    assert_eq!(read(&controller, 0, 4), data(&[34, 0, 34, 0]));
}

#[test]
fn zero_page_torn_before_payload_sync_is_recovered_as_an_orphan() {
    // A zero page still writes a header and a footer. Interrupt after the
    // header is durable but before the footer: recovery must classify it from
    // the physical tag rather than expecting a payload transfer.
    use common::FailAt;
    use flashrill::{Boundary, Error};
    let work = workspace();
    let controller = work.format();
    let stopped = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::ProgramHeader, "program="));
    assert!(matches!(
        stopped.write(4, &data(&[0])),
        Err(Error::Fault(_))
    ));
    let view = Controller::open(work.device()).unwrap();
    assert_eq!(view.statistics().unwrap().pending_programs, 1);
    view.recover().unwrap();
    let report = view.statistics().unwrap();
    assert_eq!(report.abandoned_torn, 1);
    // The torn slot consumed no acknowledged page and programmed no payload.
    assert_eq!(report.elided_pages, 0);
    assert_eq!(report.payload_bytes, 0);
    assert_eq!(read(&view, 4, 1), data(&[0]));
}

#[test]
fn synced_zero_page_without_publication_is_an_elided_orphan() {
    use common::FailAt;
    use flashrill::{Boundary, Error};
    let work = workspace();
    let controller = work.format();
    controller.write(0, &data(&[3])).unwrap();
    let stopped = controller
        .clone()
        .with_checkpoints(FailAt(Boundary::AfterPageSync, "program="));
    assert!(matches!(
        stopped.write(5, &data(&[0])),
        Err(Error::Fault(_))
    ));
    let view = Controller::open(work.device()).unwrap();
    assert_eq!(read(&view, 5, 1), data(&[0]));
    view.recover().unwrap();
    let report = view.statistics().unwrap();
    // The completed zero program counts as a page but elides its payload.
    assert_eq!(report.completed_orphans, 1);
    assert_eq!(report.program_origins[0], 2);
    assert_eq!(report.elided_pages, 1);
    assert_eq!(report.payload_bytes, 512);
    assert_eq!(read(&view, 5, 1), data(&[0]));
}
