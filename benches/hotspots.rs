use std::hint::black_box;
use std::io;
use std::path::PathBuf;
use std::time::Instant;

use flashrill::{Controller, FormatOptions, Geometry};

fn measure<T>(name: &str, rounds: usize, volume: usize, unit: &str, mut op: impl FnMut() -> T) {
    let mut times = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let clock = Instant::now();
        black_box(op());
        times.push(clock.elapsed().as_nanos());
    }
    times.sort_unstable();
    let rank = |p: usize| times[(times.len() * p).div_ceil(100) - 1];
    println!(
        "benchmark={name} samples={rounds} volume={volume} unit={unit} p50_ns={} p95_ns={}",
        rank(50),
        rank(95)
    );
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!("flashrill-bench-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let _clean = Workspace(root.clone());
    let geometry = Geometry {
        blocks: 128,
        pages_per_block: 16,
        sector_bytes: 512,
        logical_sectors: 1728,
        reserve_pages: 32,
        erase_limit: 3000,
        wear_gap: 8,
    };
    let controller = Controller::format(
        root.join("device"),
        FormatOptions {
            geometry,
            factory_bad: Default::default(),
        },
    )?;
    let sparse = vec![0x95; 32 * 512];
    controller.write(0, &sparse)?;
    controller.write(1100, &sparse)?;
    controller.checkpoint()?;
    let mut pinned = controller.pin_read()?;
    let reference = pinned.read(0, 1600, &mut io::sink())?;
    assert_eq!(reference.physical.read_calls, 64);
    assert_eq!(reference.physical.read_bytes, 64 * 568);
    println!(
        "sparse_read_media_calls={} sparse_read_media_bytes={} logical_bytes={}",
        reference.physical.read_calls, reference.physical.read_bytes, reference.bytes
    );
    measure("sparse-read", 80, 1600 * 512, "bytes", || {
        let report = pinned.read(0, 1600, &mut io::sink()).unwrap();
        assert_eq!(report.mapped, 64);
        assert_eq!(report.physical, reference.physical);
        report
    });
    drop(pinned);

    let loaded = vec![0x38; 1472 * 512];
    controller.write(96, &loaded)?;
    for start in [96, 160, 225, 350, 1100, 1360] {
        controller.write(start, &sparse)?;
    }
    controller.trim(250, 160)?;
    let oracle = controller.plan_gc()?.unwrap();
    measure(
        "near-full-victim-search",
        60,
        geometry.blocks as usize,
        "blocks",
        || {
            let plan = controller.plan_gc().unwrap().unwrap();
            assert_eq!(plan, oracle);
            plan
        },
    );

    // Incremental index: the first selection builds the index over every
    // block (measured separately); later selections on an unchanged device
    // re-evaluate zero candidates and must return the identical victim.
    measure(
        "incremental-victim-index-build",
        30,
        geometry.blocks as usize,
        "blocks",
        || {
            // A fresh session pays the one-time full build cost.
            let mut cold = controller.maintenance().unwrap();
            let selection = black_box(cold.plan_gc()).unwrap();
            assert_eq!(selection.plan.as_ref(), Some(&oracle));
            assert!(selection.index.built_from_scratch);
            assert_eq!(selection.index.reassessed, geometry.blocks as usize);
            selection
        },
    );
    let mut maintenance = controller.maintenance()?;
    let built = maintenance.plan_gc()?;
    assert_eq!(built.plan.as_ref(), Some(&oracle));
    assert!(built.index.built_from_scratch);
    measure(
        "incremental-victim-search-steady",
        60,
        built.index.reassessed,
        "reassessed-blocks",
        || {
            let selection = black_box(maintenance.plan_gc()).unwrap();
            assert_eq!(selection.plan.as_ref(), Some(&oracle));
            assert_eq!(selection.index.reassessed, 0);
            selection
        },
    );
    // The cached incremental victim always equals the full-scan oracle.
    assert_eq!(
        maintenance.plan_gc_full_scan()?,
        maintenance.plan_gc()?.plan
    );
    drop(maintenance);

    controller.checkpoint()?;
    controller.write(80, &[0x41; 512])?;
    controller.trim(100, 1)?;
    let prefix = controller.inspect_prefix()?;
    measure(
        "checkpoint-short-tail-reopen",
        80,
        4,
        "tail-records",
        || {
            let reopened = Controller::open(controller.root()).unwrap();
            let checkpoint = reopened.inspect_prefix().unwrap();
            assert_eq!(checkpoint, prefix);
            checkpoint
        },
    );
    let original = controller.statistics()?;
    println!(
        "inventory_slots={} inventory_media_calls={} inventory_media_bytes={}",
        original.inventory.scanned_slots,
        original.inventory.scan_io.read_calls,
        original.inventory.scan_io.read_bytes
    );
    measure(
        "wear-report",
        60,
        geometry.slot_count(),
        "scanned-slots",
        || {
            let report = controller.statistics().unwrap();
            assert_eq!(report.wear, original.wear);
            report.wear
        },
    );
    let mut data = Vec::new();
    controller.read(80, 1, &mut data)?;
    assert_eq!(data, vec![0x41; 512]);
    println!("benchmark_consistency=passed");
    Ok(())
}

struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
