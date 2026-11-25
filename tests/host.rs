mod common;

use std::fs;
use std::io::{Seek, SeekFrom, Write};

use common::{data, options, read, Workspace};
use flashrill::media::Image;
use flashrill::{Controller, Error};

#[test]
fn overwrite_and_trim_keep_holes_and_payload_bytes_distinct_from_page_state() {
    let work = Workspace::new();
    let controller = work.format();
    let first = controller.write(1, &data(&[0, 255, 3, 4, 5])).unwrap();
    assert_eq!(first.entries.len(), 5);
    assert_eq!(first.entries[3].address.block, 0);
    assert_eq!(first.entries[4].address.block, 1);
    let next = controller.write(3, &data(&[9, 8])).unwrap();
    assert_ne!(first.entries[2].address, next.entries[0].address);
    assert_ne!(
        first.entries[2].logical_version,
        next.entries[0].logical_version
    );
    assert_eq!(controller.trim(2, 2).unwrap().removed, 2);
    assert_eq!(controller.trim(3, 1).unwrap().removed, 0);
    let reopened = Controller::open(work.device()).unwrap();
    assert_eq!(read(&reopened, 0, 7), data(&[0, 0, 0, 0, 8, 5, 0]));
    assert_eq!(reopened.map(0, 7).unwrap().len(), 3);
    assert_eq!(reopened.audit().unwrap().verified, 3);
    let stats = reopened.statistics().unwrap();
    assert_eq!(stats.host_bytes, 7 * 512);
    assert_eq!(stats.programmed_bytes, 7 * 512);
    assert_eq!(stats.trim_pages, 2);
}

#[test]
fn geometry_and_range_failures_have_no_side_effect() {
    let work = Workspace::new();
    let controller = work.format();
    let start = controller.inspect_prefix().unwrap();
    assert!(
        matches!(controller.write(28,&[1]),Err(Error::Invalid(msg)) if msg.contains("multiple"))
    );
    assert!(
        matches!(controller.write(28,&data(&[1])),Err(Error::Invalid(msg)) if msg.contains("LBA span"))
    );
    assert!(
        matches!(controller.trim(u64::MAX,2),Err(Error::Invalid(msg)) if msg.contains("overflows"))
    );
    assert_eq!(controller.trim(28, 0).unwrap().removed, 0);
    assert_eq!(controller.write(28, &[]).unwrap().entries.len(), 0);
    assert!(read(&controller, 28, 0).is_empty());
    assert_eq!(controller.inspect_prefix().unwrap(), start);
    assert!(Controller::format(work.device(), options()).is_err());
}

#[test]
fn named_read_is_atomic_if_late_page_is_corrupted() {
    let work = Workspace::new();
    let controller = work.format();
    let w = controller.write(3, &data(&[1, 2])).unwrap();
    let image_path = work.device().join("image.bin");
    let image = Image::open(&image_path, false).unwrap();
    let offset = image.payload_offset(w.entries[1].address).unwrap();
    let mut media = fs::OpenOptions::new().write(true).open(image_path).unwrap();
    media.seek(SeekFrom::Start(offset)).unwrap();
    media.write_all(&[77]).unwrap();
    media.sync_all().unwrap();

    let output = work.path().join("output");
    fs::write(&output, b"sentinel").unwrap();
    assert!(matches!(
        controller.read_file(3, 2, &output),
        Err(Error::BadPage { lba: 4, .. })
    ));
    assert_eq!(fs::read(output).unwrap(), b"sentinel");
    let mut out = Vec::new();
    assert!(matches!(
        controller.read(3, 2, &mut out),
        Err(Error::BadPage { lba: 4, .. })
    ));
    assert_eq!(out, data(&[1]));
    assert_eq!(controller.verify().unwrap().damaged.len(), 1);
    assert_eq!(controller.audit().unwrap().problems.len(), 1);
}

#[test]
fn deterministic_overlap_sequences_match_an_independent_sector_array() {
    let work = Workspace::new();
    let mut config = options();
    config.geometry.blocks = 16;
    let controller = Controller::format(work.device(), config).unwrap();
    let mut oracle = [0; 28];
    let mut s = 0x157a_d002_u32;
    for round in 0..100 {
        s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let start = (s as usize % 26) & !1;
        let cells = &mut oracle[start..start + 2];
        if (s >> 16) % 3 == 0 {
            controller.trim(start as u64, 2).unwrap();
            cells.fill(0);
        } else {
            let next = [round as u8, !(round as u8)];
            controller.write(start as u64, &data(&next)).unwrap();
            cells.copy_from_slice(&next);
        }
        if round % 10 == 0 {
            controller.checkpoint().unwrap();
            let reopened = Controller::open(work.device()).unwrap();
            assert_eq!(read(&reopened, 0, 28), data(&oracle));
        }
    }
    assert_eq!(read(&controller, 0, 28), data(&oracle));
}
