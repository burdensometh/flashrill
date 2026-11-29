mod common;

use std::collections::BTreeSet;
use std::fs;
use std::io::{Seek, SeekFrom, Write};

use common::{data, Workspace};
use flashrill::media::Image;
use flashrill::{Controller, Error, FormatOptions, Geometry};
fn geometry(blocks: u32, pages_per_block: u32, logical: u64) -> FormatOptions {
    FormatOptions {
        geometry: Geometry {
            blocks,
            pages_per_block,
            sector_bytes: 512,
            logical_sectors: logical,
            reserve_pages: pages_per_block,
            erase_limit: 100,
            wear_gap: 1,
        },
        factory_bad: BTreeSet::new(),
    }
}

#[test]
fn physically_reversed_pages_still_emit_in_lba_order_with_zero_holes() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), geometry(8, 16, 96)).unwrap();
    // Program LBAs in reverse so physical slots run opposite to logical order.
    for lba in (0..16u64).rev() {
        let color = (lba as u8).wrapping_mul(7).wrapping_add(1);
        controller.write(lba, &data(&[color])).unwrap();
    }

    let full = controller.map(0, 16).unwrap();
    assert_eq!(full.len(), 16);
    // Physical order really is the reverse of logical order.
    let physical: Vec<u32> = full.iter().map(|entry| entry.address.page).collect();
    assert!(physical.windows(2).all(|pair| pair[0] > pair[1]));
    // All pages live in one physically consecutive block span, so even though
    // LBA order is reversed, the span is served by a single coalesced read.
    assert!(full
        .iter()
        .all(|entry| entry.address.block == full[0].address.block));

    let mut out = Vec::new();
    let receipt = controller.read(0, 16, &mut out).unwrap();
    let expected: Vec<u8> = (0..16u64)
        .flat_map(|lba| {
            let color = (lba as u8).wrapping_mul(7).wrapping_add(1);
            [color; 512]
        })
        .collect();
    assert_eq!(out, expected);
    assert_eq!(receipt.mapped, 16);
    assert_eq!(receipt.physical.read_calls, 1);
    assert_eq!(receipt.physical.read_bytes, 16 * 568);

    // Punch a physical hole in the middle of the block. The two remaining
    // physical runs are read separately, but the logical hole still emits
    // zeros and output remains in LBA order.
    controller.trim(7, 2).unwrap();
    let mut holed = Vec::new();
    let holed_receipt = controller.read(0, 16, &mut holed).unwrap();
    assert_eq!(holed_receipt.mapped, 14);
    assert_eq!(holed_receipt.physical.read_calls, 2);
    assert_eq!(holed_receipt.physical.read_bytes, 14 * 568);
    let mut expected_holed = Vec::new();
    for lba in 0..16u64 {
        if (7..9).contains(&lba) {
            expected_holed.extend_from_slice(&[0u8; 512]);
        } else {
            let color = (lba as u8).wrapping_mul(7).wrapping_add(1);
            expected_holed.extend_from_slice(&[color; 512]);
        }
    }
    assert_eq!(holed, expected_holed);
}

#[test]
fn long_contiguous_span_uses_at_least_a_quarter_of_the_per_page_read_calls() {
    let work = Workspace::new();
    let pages_per_block = 64u32;
    let controller =
        Controller::format(work.device(), geometry(12, pages_per_block, 512)).unwrap();
    // Two full blocks of mapped pages, programmed so each block is contiguous.
    for block in 0..2u64 {
        let start = block * u64::from(pages_per_block);
        let colors: Vec<u8> = (0..pages_per_block).map(|i| (i as u8) + 1).collect();
        controller.write(start, &data(&colors)).unwrap();
    }
    let total = 2 * pages_per_block;
    let mut out = Vec::new();
    let receipt = controller.read(0, u64::from(total), &mut out).unwrap();
    assert_eq!(receipt.mapped, total as usize);
    // Per-page reads would need `total` calls; coalescing must cut at least 75%.
    let per_page = u64::from(total);
    assert!(
        receipt.physical.read_calls * 4 <= per_page,
        "expected no more than {} calls, got {}",
        per_page / 4,
        receipt.physical.read_calls
    );
    // Each call stays bounded to the configured transfer ceiling.
    let max_per_call = (1024 * 1024 / 568).max(1) as u64;
    assert!(receipt.physical.read_calls >= per_page.div_ceil(max_per_call));
    assert_eq!(receipt.physical.read_bytes, per_page * 568);
}

#[test]
fn each_coalesced_page_is_authenticated_against_its_own_mapping_identity() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), geometry(8, 16, 96)).unwrap();
    for lba in 0..8u64 {
        let color = (lba as u8) + 11;
        controller.write(lba, &data(&[color])).unwrap();
    }
    let entries = controller.map(0, 8).unwrap();
    // Corrupt the header (identity) of a page in the middle of the span.
    let image_path = work.device().join("image.bin");
    let image = Image::open(&image_path, false).unwrap();
    let target = entries[5];
    let offset = image.slot_offset(target.address).unwrap();
    let mut media = fs::OpenOptions::new().write(true).open(&image_path).unwrap();
    media.seek(SeekFrom::Start(offset + 8)).unwrap();
    media.write_all(&0u64.to_le_bytes()).unwrap();
    media.sync_all().unwrap();

    let mut out = Vec::new();
    let result = controller.read(0, 8, &mut out);
    assert!(matches!(
        result,
        Err(Error::BadPage { lba, .. }) if lba == target.lba
    ));
    // Output written before the damaged page is retained; the bad page and
    // everything after it never reach the stream.
    assert_eq!(out.len(), 5 * 512);
}

#[test]
fn physical_gaps_split_batches_but_logical_holes_still_read_as_zero() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), geometry(8, 16, 96)).unwrap();
    // A contiguous programmed block, then a trim that frees a middle page and
    // breaks the physical run into two separate spans.
    let colors: Vec<u8> = (0..8).map(|i| i + 20).collect();
    controller.write(0, &data(&colors)).unwrap();
    let before = controller.map(0, 8).unwrap();
    assert!(before
        .iter()
        .all(|entry| entry.address.block == before[0].address.block));
    controller.trim(3, 2).unwrap();

    let entries = controller.map(0, 8).unwrap();
    assert_eq!(entries.len(), 6);

    let mut out = Vec::new();
    let receipt = controller.read(0, 8, &mut out).unwrap();
    assert_eq!(receipt.mapped, 6);
    // The freed physical slot splits the span into two coalesced transfers.
    assert_eq!(receipt.physical.read_calls, 2);
    assert_eq!(receipt.physical.read_bytes, 6 * 568);
    // Output stays in LBA order with the trimmed logical sectors zero-filled.
    let mut expected = vec![0u8; 8 * 512];
    for lba in 0..8u64 {
        if !(3..5).contains(&lba) {
            let color = (lba as u8) + 20;
            expected[lba as usize * 512..(lba as usize + 1) * 512]
                .copy_from_slice(&[color; 512]);
        }
    }
    assert_eq!(out, expected);
}

#[test]
fn long_span_is_split_into_bounded_transfers_without_losing_or_reordering_bytes() {
    let work = Workspace::new();
    let pages_per_block = 512u32;
    // 4 KiB sectors make each slot 4152 bytes, so the 1 MiB ceiling admits
    // only 252 slots per transfer even though the block holds 512.
    let opts = FormatOptions {
        geometry: Geometry {
            blocks: 12,
            pages_per_block,
            sector_bytes: 4096,
            logical_sectors: 4000,
            reserve_pages: pages_per_block,
            erase_limit: 100,
            wear_gap: 1,
        },
        factory_bad: BTreeSet::new(),
    };
    let controller = Controller::format(work.device(), opts).unwrap();
    let count = 512u64;
    let payload: Vec<u8> = (0..count)
        .flat_map(|lba| [(lba % 251) as u8; 4096])
        .collect();
    controller.write(0, &payload).unwrap();

    let mut out = Vec::new();
    let receipt = controller.read(0, count, &mut out).unwrap();
    assert_eq!(out, payload);
    assert_eq!(receipt.mapped, count as usize);
    // Three bounded transfers (252 + 252 + 8) replace 512 page reads; every
    // transfer stays at or below the single-batch byte ceiling.
    assert_eq!(receipt.physical.read_calls, 3);
    assert_eq!(receipt.physical.read_bytes, count * 4152);
}

#[test]
fn zero_length_and_fully_hole_spans_issue_no_media_reads() {
    let work = Workspace::new();
    let controller = Controller::format(work.device(), geometry(8, 16, 96)).unwrap();
    controller.write(0, &data(&[1])).unwrap();

    let mut sink = Vec::new();
    let empty = controller.read(4, 0, &mut sink).unwrap();
    assert_eq!(empty.physical.read_calls, 0);
    assert_eq!(empty.mapped, 0);

    let holes = controller.read(8, 8, &mut sink).unwrap();
    assert_eq!(holes.physical.read_calls, 0);
    assert_eq!(holes.mapped, 0);
    assert_eq!(sink.len(), 8 * 512);
    assert!(sink.iter().all(|&byte| byte == 0));
}
