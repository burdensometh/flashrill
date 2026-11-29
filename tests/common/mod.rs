#![allow(dead_code)]
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use flashrill::{Boundary, Checkpoint, Controller, Error, FormatOptions, Geometry, Result};

static SERIAL: AtomicUsize = AtomicUsize::new(0);

pub struct Workspace(PathBuf);

impl Workspace {
    pub fn new() -> Self {
        loop {
            let id = SERIAL.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("flashrill-test-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn device(&self) -> PathBuf {
        self.0.join("device")
    }

    pub fn format(&self) -> Controller {
        Controller::format(self.device(), options()).unwrap()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn options() -> FormatOptions {
    FormatOptions {
        geometry: Geometry {
            blocks: 10,
            pages_per_block: 4,
            sector_bytes: 512,
            logical_sectors: 28,
            reserve_pages: 4,
            erase_limit: 100,
            wear_gap: 1,
        },
        factory_bad: BTreeSet::new(),
        account_ranges: Vec::new(),
    }
}

pub fn data(colors: &[u8]) -> Vec<u8> {
    colors.iter().flat_map(|&color| [color; 512]).collect()
}

pub fn read(controller: &Controller, start: u64, count: u64) -> Vec<u8> {
    let mut received = Vec::new();
    controller.read(start, count, &mut received).unwrap();
    received
}

pub fn stale_block(controller: &Controller) {
    controller.write(0, &data(&[11, 12, 13, 14])).unwrap();
    controller.write(0, &data(&[21, 22, 23, 24])).unwrap();
}

pub struct FailAt(pub Boundary, pub &'static str);

impl Checkpoint for FailAt {
    fn hit(&self, point: Boundary, detail: &str) -> Result<()> {
        if point == self.0 && detail.contains(self.1) {
            return Err(Error::Fault(format!("test boundary {}", point.name())));
        }
        Ok(())
    }
}
