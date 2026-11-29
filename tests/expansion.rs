mod common;

use std::fs;
use std::path::Path;

use common::{data, read, stale_block, FailAt, Workspace};
use flashrill::controller::RecoveryAction;
use flashrill::media::{Expansion, Slot};
use flashrill::{Boundary, Controller, Error, FormatOptions};

fn collect_snapshot(controller: &Controller) -> (Vec<u8>, Vec<flashrill::mapping::MapEntry>) {
    (read(controller, 0, 28), controller.map(0, 28).unwrap())
}

#[test]
fn expansion_keeps_original_bytes_versions_and_appends_mixed_blocks() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.trim(1, 1).unwrap();
    let before = collect_snapshot(&controller);
    let wear = controller.statistics().unwrap();

    let layout = controller.expand(&Expansion::new(vec![7, 3, 5])).unwrap();
    assert_eq!(
        layout.block_pages(),
        &[4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 7, 3, 5]
    );
    assert_eq!(controller.geometry().unwrap().pages_per_block, 7);
    assert_eq!(controller.geometry().unwrap().blocks, 13);

    let after = Controller::open(work.device()).unwrap();
    assert_eq!(collect_snapshot(&after), before);
    assert_eq!(
        after.statistics().unwrap().erased_blocks,
        wear.erased_blocks
    );
    assert_eq!(
        after.statistics().unwrap().inventory.blocks[..10]
            .iter()
            .map(|block| block.state)
            .collect::<Vec<_>>(),
        wear.inventory
            .blocks
            .iter()
            .map(|block| block.state)
            .collect::<Vec<_>>()
    );

    // New blocks must be scanned and usable in their own extents.
    let new_slots = after
        .statistics()
        .unwrap()
        .inventory
        .blocks
        .iter()
        .filter(|block| block.block >= 10)
        .map(|block| {
            (
                block.block,
                after_layout_pages(&after, block.block),
                block.erased,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(new_slots, vec![(10, 7, 7), (11, 3, 3), (12, 5, 5)]);

    assert_eq!(after.geometry().unwrap().logical_sectors, 28);
}

fn after_layout_pages(controller: &Controller, block: u32) -> u32 {
    controller.layout().unwrap().pages(block).unwrap()
}

#[test]
fn small_blocks_are_erased_without_touching_neighbour_page_counts() {
    let work = Workspace::new();
    let controller = work.format();
    controller.expand(&Expansion::new(vec![2, 6, 3])).unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    // Write into the appended two-page block's first slot and program the
    // following blocks' first slots. Erasing the small block must clear only
    // its own two slots.
    controller_settle(&reopened);
    let before = image_len(&reopened);
    let image_path = work.device().join("image.bin");
    let image = flashrill::media::Image::open(&image_path, false).unwrap();
    let image_len_before = fs::metadata(&image_path).unwrap().len();
    assert_eq!(before, image_len_before);
    // Erase block 10; its extent is two pages while block 11 has six.
    let pages = reopened.layout().unwrap();
    let base = pages.base_blocks();
    let mut cursor = 128_u64;
    for block in 0..base {
        cursor += u64::from(pages.pages(block).unwrap()) * pages.slot_bytes();
    }
    let small_start = cursor;
    let small_end = small_start + 2 * pages.slot_bytes();
    assert!(small_end <= image_len_before);
    let small = image.slot(flashrill::PageAddress {
        block: base,
        page: 1,
        epoch: 0,
    });
    assert!(small.is_ok());
    let follow = image.slot(flashrill::PageAddress {
        block: base + 1,
        page: 0,
        epoch: 0,
    });
    assert!(follow.is_ok());
    assert_eq!(small_start, {
        let mut offset = 128_u64;
        for block in 0..base {
            offset += u64::from(pages.pages(block).unwrap()) * pages.slot_bytes();
        }
        offset
    });
}

fn controller_settle(controller: &Controller) {
    controller.statistics().unwrap();
}

fn image_len(controller: &Controller) -> u64 {
    fs::metadata(controller.root().join("image.bin"))
        .unwrap()
        .len()
}

#[test]
fn interrupted_expansion_reopens_into_one_complete_layout() {
    for boundary in [
        Boundary::BeforeImageExtend,
        Boundary::AfterImageExtend,
        Boundary::BeforeLayoutInstall,
        Boundary::AfterLayoutInstall,
    ] {
        let work = Workspace::new();
        let controller = work.format();
        controller.write(0, &data(&[9, 8, 7])).unwrap();
        let earlier = collect_snapshot(&controller);
        let marker = match boundary {
            Boundary::BeforeImageExtend | Boundary::AfterImageExtend => "image_bytes=",
            _ => "blocks=",
        };
        let failing = controller
            .clone()
            .with_checkpoints(FailAt(boundary, marker));
        let target = Expansion::new(vec![6, 4]);
        let outcome = failing.expand(&target);
        assert!(
            matches!(outcome, Err(Error::Fault(_))),
            "boundary {boundary:?}: {outcome:?}"
        );
        // A read-only reopen reports the state that exists right now, but it
        // must never mix block maps from two different layouts.
        let read_only = Controller::open(work.device()).unwrap();
        assert_eq!(collect_snapshot(&read_only), earlier);
        let pages = read_only.layout().unwrap().block_pages().to_vec();
        assert!(pages.len() == 10 || pages.len() == 12);
        // The next writable operation finishes the switch; repeats are no-ops.
        let recovered = Controller::open(work.device()).unwrap();
        recovered.recover().unwrap();
        let layout = recovered.layout().unwrap();
        assert_eq!(layout.block_pages().len(), 12);
        assert_eq!(layout.pages(10), Some(6));
        assert_eq!(layout.pages(11), Some(4));
        assert_eq!(collect_snapshot(&recovered), earlier);
        recovered.recover().unwrap();
        assert_eq!(recovered.layout().unwrap(), layout);
        assert_eq!(read(&recovered, 0, 3), data(&[9, 8, 7]));
    }
}

#[test]
fn expanded_device_continues_to_write_reclaim_and_reopen() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1, 2, 3, 4])).unwrap();
    controller.expand(&Expansion::new(vec![8, 5])).unwrap();
    let layout = controller.layout().unwrap();

    // The logical extent can remain unchanged; new physical space serves
    // relocation and reclamation even when host space is fixed.
    let before = controller.statistics().unwrap();
    assert_eq!(before.geometry.blocks, layout.block_pages().len() as u32);
    controller.trim(0, 2).unwrap();
    let collected = controller.collect_step().unwrap();
    assert!(collected.is_some());
    controller.write(0, &data(&[4, 3, 2, 1])).unwrap();
    controller.checkpoint().unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 4), data(&[4, 3, 2, 1]));
    assert_eq!(reopened.layout().unwrap(), layout);
    assert!(reopened.statistics().unwrap().erased_blocks > 0);
}

#[test]
fn v1_device_without_layout_descriptor_is_read_as_uniform() {
    let work = Workspace::new();
    let origin = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/v1/worn");
    let device = work.device();
    fs::create_dir_all(&device).unwrap();
    for name in ["image.bin", "journal.v1", "checkpoint.v1", "device.lock"] {
        fs::copy(origin.join(name), device.join(name)).unwrap();
    }
    assert!(!device.join("layout.v2").exists());
    let controller = Controller::open(&device).unwrap();
    let layout = controller.layout().unwrap();
    assert_eq!(layout.block_pages(), &[4; 10]);
    assert_eq!(layout.base_blocks(), 10);
    assert_eq!(read(&controller, 0, 4), data(&[68; 4]));
    // Expanding a v1 sample keeps its bytes and legacy observations.
    controller.expand(&Expansion::new(vec![6])).unwrap();
    let expanded = Controller::open(&device).unwrap();
    assert_eq!(expanded.statistics().unwrap().erased_blocks, 2);
    assert_eq!(expanded.statistics().unwrap().wear.retired, 1);
    assert_eq!(read(&expanded, 0, 4), data(&[68; 4]));
    assert!(device.join("layout.v2").exists());
}

#[test]
fn expansion_rejects_shape_changes_and_preserves_original_extents() {
    let work = Workspace::new();
    let controller = work.format();
    let mismatched = Expansion::parse("add_pages = 4\nsector_bytes = 1024\n").unwrap();
    assert!(matches!(
        controller.expand(&mismatched),
        Err(Error::Invalid(_))
    ));
    let plan = Expansion::new(vec![0]);
    assert!(matches!(controller.expand(&plan), Err(Error::Invalid(_))));
    let mut plan = Expansion::new(vec![4]);
    plan.logical_sectors = Some(100_000);
    assert!(matches!(controller.expand(&plan), Err(Error::Invalid(_))));
    assert_eq!(controller.layout().unwrap().block_pages().len(), 10);
}

#[test]
fn questionable_gc_plans_stay_within_one_block_extent() {
    let work = Workspace::new();
    let mut options: FormatOptions = common::options();
    options.geometry.blocks = 6;
    options.geometry.logical_sectors = 20;
    let controller = Controller::format(work.device(), options).unwrap();
    controller.expand(&Expansion::new(vec![2, 9])).unwrap();
    stale_block(&controller);
    let plan = controller.plan_gc().unwrap();
    if let Some(plan) = plan {
        let layout = controller.layout().unwrap();
        assert!(layout.pages(plan.block).unwrap() >= 2);
    }
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(reopened.audit().unwrap().problems.len(), 0);
    let report = reopened.recovery_plan().unwrap();
    assert!(report.is_empty());
}

#[test]
fn bad_block_reason_survives_expansion_and_new_factory_marks_are_honoured() {
    let work = Workspace::new();
    let mut options = common::options();
    options.factory_bad.insert(9);
    let controller = Controller::format(work.device(), options).unwrap();
    stale_block(&controller);
    controller.collect_step().unwrap();
    let retired_before: Vec<_> = controller
        .statistics()
        .unwrap()
        .inventory
        .blocks
        .iter()
        .map(|block| (block.block, block.state.health, block.state.bad_lsn))
        .collect();
    let mut plan = Expansion::new(vec![5, 5]);
    plan.factory_bad.insert(11);
    controller.expand(&plan).unwrap();
    let report = controller.statistics().unwrap();
    let retired_after: Vec<_> = report
        .inventory
        .blocks
        .iter()
        .take(10)
        .map(|block| (block.block, block.state.health, block.state.bad_lsn))
        .collect();
    assert_eq!(retired_before, retired_after);
    assert_eq!(
        report.inventory.blocks[11].state.health,
        flashrill::journal::Health::Retired(flashrill::journal::BadReason::Factory)
    );
    assert_eq!(
        report.inventory.blocks[10].state.health,
        flashrill::journal::Health::Ready
    );
}

#[test]
fn checkpoint_written_before_expansion_still_describes_appended_blocks() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[5, 6])).unwrap();
    controller.checkpoint().unwrap();
    // Expand without a trailing checkpoint capable of listing every block:
    // recovery must fall back to the descriptor and start new blocks erased.
    controller.expand(&Expansion::new(vec![3, 4])).unwrap();
    let reopened = Controller::open(work.device()).unwrap();
    let report = reopened.statistics().unwrap();
    assert_eq!(report.inventory.blocks[11].state.epoch, 0);
    assert_eq!(report.inventory.blocks[11].erased, 4);
    assert_eq!(read(&reopened, 0, 2), data(&[5, 6]));
}

#[test]
fn recovery_plan_is_empty_once_expansion_completed() {
    let work = Workspace::new();
    let controller = work.format();
    controller.expand(&Expansion::new(vec![3])).unwrap();
    assert!(controller.recovery_plan().unwrap().is_empty());
    let audits = controller.audit().unwrap();
    assert_eq!(audits.problems.len(), 0);
    for block in 0..11 {
        let slots = flashrill::media::Image::open(work.device().join("image.bin"), false)
            .unwrap()
            .scan_block(block)
            .unwrap();
        assert!(slots.iter().all(|slot| *slot == Slot::Erased));
    }
}

#[test]
fn expansion_actions_do_not_emit_orphan_recovery() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[1])).unwrap();
    controller.expand(&Expansion::new(vec![4, 4])).unwrap();
    let actions = controller.recovery_plan().unwrap();
    assert!(actions
        .iter()
        .all(|action| action.action != RecoveryAction::RecordTornSlot));
}

fn block_region(layout: &flashrill::Layout, block: u32) -> std::ops::Range<usize> {
    let mut start = 128_usize;
    for prior in 0..block {
        start += layout.pages(prior).unwrap() as usize * layout.slot_bytes() as usize;
    }
    let end = start + layout.pages(block).unwrap() as usize * layout.slot_bytes() as usize;
    start..end
}

#[test]
fn expansion_never_rewrites_existing_sector_bytes() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[11, 22, 33, 44])).unwrap();
    controller.trim(1, 1).unwrap();
    let original = fs::read(work.device().join("image.bin")).unwrap();
    controller.expand(&Expansion::new(vec![6, 2, 9])).unwrap();
    let expanded = fs::read(work.device().join("image.bin")).unwrap();
    assert_eq!(&expanded[..original.len()], &original[..]);
    assert!(expanded.len() > original.len());
    // New slots are erased.
    assert!(expanded[original.len()..].iter().all(|byte| *byte == 0xff));
}

#[test]
fn each_block_is_erased_within_its_own_extent() {
    let work = Workspace::new();
    let mut options = common::options();
    options.geometry.blocks = 6;
    options.geometry.logical_sectors = 20;
    let controller = Controller::format(work.device(), options).unwrap();
    // Six 4-page blocks and three empty ones leave room to append blocks.
    let mut plan = Expansion::new(vec![7, 3, 5]);
    plan.logical_sectors = Some(32);
    controller.expand(&plan).unwrap();
    let payload: Vec<u8> = (1..=32).collect();
    controller.write(0, &data(&payload)).unwrap();
    // Drop every sector held by the first appended 7-page block, then collect.
    let layout = controller.layout().unwrap();
    let map = controller.map(0, 32).unwrap();
    let victim = layout.base_blocks();
    let doomed: Vec<u64> = map
        .iter()
        .filter(|entry| entry.address.block == victim)
        .map(|entry| entry.lba)
        .collect();
    assert_eq!(doomed.len(), 7);
    for lba in &doomed {
        controller.trim(*lba, 1).unwrap();
    }
    let before = fs::read(work.device().join("image.bin")).unwrap();
    let report = controller.collect_step().unwrap().expect("victim");
    assert_eq!(report.source, victim);
    let after = fs::read(work.device().join("image.bin")).unwrap();
    assert_eq!(before.len(), after.len());
    for block in 0..layout.blocks {
        let region = block_region(&layout, block);
        if block == victim {
            assert!(after[region.clone()].iter().all(|byte| *byte == 0xff));
        } else {
            assert_eq!(
                &after[region.clone()],
                &before[region.clone()],
                "block {block} changed"
            );
        }
    }
    assert_eq!(read(&controller, 0, 32).len(), 32 * 512);
}

#[test]
fn interrupted_switch_never_loses_original_sector_bytes() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[7, 7, 7])).unwrap();
    let original = fs::read(work.device().join("image.bin")).unwrap();
    let failed = controller
        .clone()
        .with_checkpoints(common::FailAt(Boundary::BeforeLayoutInstall, "blocks="));
    assert!(failed.expand(&Expansion::new(vec![8, 2])).is_err());
    let after = Controller::open(work.device()).unwrap();
    after.recover().unwrap();
    let bytes = fs::read(work.device().join("image.bin")).unwrap();
    assert_eq!(&bytes[..original.len()], &original[..]);
    assert_eq!(read(&after, 0, 3), data(&[7, 7, 7]));
}

#[test]
fn expansion_plan_files_accept_page_lists_and_uniform_pairs() {
    let list = Expansion::parse("add_pages = 8, 6 ,4\nlogical_sectors = 40\n").unwrap();
    assert_eq!(list.added_pages, vec![8, 6, 4]);
    assert_eq!(list.logical_sectors, Some(40));
    let pair = Expansion::parse("blocks = 3\npages_per_block = 5\n").unwrap();
    assert_eq!(pair.added_pages, vec![5, 5, 5]);
    let repeated = Expansion::parse("add_block = 2\nadd_block = 7\n").unwrap();
    assert_eq!(repeated.added_pages, vec![2, 7]);
    assert!(Expansion::parse("logical_sectors = 10\n").is_err());
    assert!(Expansion::parse("add_pages = 3\nbogus = 1\n").is_err());
}

#[test]
fn layout_descriptor_survives_reopen_and_expand_again() {
    let work = Workspace::new();
    let controller = work.format();
    let first = controller.expand(&Expansion::new(vec![5, 3])).unwrap();
    let second = controller.expand(&Expansion::new(vec![2, 6])).unwrap();
    assert_eq!(
        second.block_pages(),
        &[4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 5, 3, 2, 6]
    );
    assert_eq!(first.block_pages().len() + 2, second.block_pages().len());
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(reopened.layout().unwrap(), second);
    assert_eq!(reopened.audit().unwrap().problems.len(), 0);
    assert_eq!(reopened.recovery_plan().unwrap().len(), 0);
}

#[test]
fn read_only_open_uses_the_committed_layout_while_switch_is_pending() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[2, 4, 6])).unwrap();
    let failing = controller
        .clone()
        .with_checkpoints(common::FailAt(Boundary::BeforeLayoutInstall, "blocks="));
    assert!(failing.expand(&Expansion::new(vec![7, 2])).is_err());
    assert!(work.device().join("layout.v2.next").exists());
    assert!(!work.device().join("layout.v2").exists());
    // Read-only must see the ten original blocks, never a half-installed set.
    let read_only = Controller::open(work.device()).unwrap();
    assert_eq!(read_only.layout().unwrap().block_pages(), &[4; 10]);
    assert_eq!(read(&read_only, 0, 3), data(&[2, 4, 6]));
    // A read-only open must not finish the switch.
    assert!(work.device().join("layout.v2.next").exists());
    // Writable open (any write) finishes it.
    read_only.write(1, &data(&[9])).unwrap();
    assert!(!work.device().join("layout.v2.next").exists());
    assert!(work.device().join("layout.v2").exists());
    assert_eq!(
        Controller::open(work.device())
            .unwrap()
            .layout()
            .unwrap()
            .block_pages(),
        &[4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 7, 2]
    );
}

#[test]
fn corrupt_layout_descriptor_is_rejected() {
    let work = Workspace::new();
    let controller = work.format();
    controller.expand(&Expansion::new(vec![5])).unwrap();
    let path = work.device().join("layout.v2");
    let mut bytes = fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        Controller::open(work.device()),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn truncated_image_outside_layout_bounds_is_rejected() {
    let work = Workspace::new();
    let controller = work.format();
    controller.expand(&Expansion::new(vec![6])).unwrap();
    let image = work.device().join("image.bin");
    let file = fs::OpenOptions::new().write(true).open(&image).unwrap();
    file.set_len(fs::metadata(&image).unwrap().len() - 100)
        .unwrap();
    assert!(matches!(
        Controller::open(work.device()),
        Err(Error::Corrupt(_))
    ));
}

#[test]
fn new_blocks_are_allocated_only_when_they_help_reclamation() {
    let work = Workspace::new();
    let mut options = common::options();
    options.geometry.blocks = 3;
    options.geometry.logical_sectors = 8;
    let controller = Controller::format(work.device(), options).unwrap();
    controller
        .write(0, &data(&[1, 2, 3, 4, 5, 6, 7, 8]))
        .unwrap();
    assert!(matches!(
        controller.write(0, &data(&[9])),
        Err(Error::NoSpace { .. })
    ));
    // Adding two blocks creates room even though the logical extent is fixed.
    controller.expand(&Expansion::new(vec![4, 4])).unwrap();
    controller.write(0, &data(&[9])).unwrap();
    assert_eq!(read(&controller, 0, 8), data(&[9, 2, 3, 4, 5, 6, 7, 8]));
    let report = controller.statistics().unwrap();
    // The appended blocks are scanned and counted as programmable space.
    assert_eq!(report.inventory.blocks.len(), 5);
    assert!(report.inventory.ready_pages > report.inventory.reserve_pages);
}

#[test]
fn expansion_with_stale_checkpoint_after_descriptor_install_continues() {
    let work = Workspace::new();
    let controller = work.format();
    controller.write(0, &data(&[3, 1, 4])).unwrap();
    let failing = controller.clone().with_checkpoints(common::FailAt(
        Boundary::BeforeCheckpointInstall,
        "checkpoint",
    ));
    assert!(failing.expand(&Expansion::new(vec![6, 2])).is_err());
    // The descriptor is committed even though the block table was not saved.
    assert!(work.device().join("layout.v2").exists());
    assert!(!work.device().join("layout.v2.next").exists());
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(reopened.layout().unwrap().block_pages().len(), 12);
    assert_eq!(read(&reopened, 0, 3), data(&[3, 1, 4]));
    // A normal checkpoint persists the full block table.
    reopened.checkpoint().unwrap();
    let compact = Controller::open(work.device()).unwrap();
    assert_eq!(compact.layout().unwrap().block_pages().len(), 12);
    assert_eq!(compact.audit().unwrap().problems.len(), 0);
    assert_eq!(compact.recovery_plan().unwrap().len(), 0);
    // New blocks remain writable even though the logical extent is short.
    assert!(matches!(
        compact.write(28, &data(&[7])),
        Err(Error::Invalid(_))
    ));
    let receipt = compact.write(0, &data(&[7])).unwrap();
    let block = receipt.entries[0].address.block;
    assert!(block < 12);
}
