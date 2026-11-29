use std::fmt;
use std::io::Write;
use std::path::Path;

use flashrill::controller::{AuditReport, PendingRecovery, WritePlan};
use flashrill::journal::JournalInfo;
use flashrill::mapping::MapEntry;
use flashrill::reclaim::{MaintenanceAnalysis, MaintenancePlan, MaintenanceReport};
use flashrill::telemetry::{DeviceReport, WorkloadReport};
use flashrill::Result;

pub(super) fn line(out: &mut dyn Write, value: fmt::Arguments<'_>) -> Result<()> {
    writeln!(out, "{value}").map_err(|e| super::io_error("write report", Path::new("-"), e))
}

pub(super) fn journal(out: &mut dyn Write, info: &JournalInfo) -> Result<()> {
    line(
        out,
        format_args!(
            "checkpoint_lsn={} journal_base_lsn={} last_lsn={} valid_bytes={} tail_bytes={}",
            info.checkpoint_lsn,
            info.journal_base_lsn,
            info.last_lsn,
            info.valid_bytes,
            info.tail_bytes
        ),
    )
}

pub(super) fn mapping(out: &mut dyn Write, entries: &[MapEntry]) -> Result<()> {
    for entry in entries {
        line(
            out,
            format_args!(
                "lba={} ppa={} version={} program={} class={}",
                entry.lba, entry.address, entry.logical_version, entry.program_id, entry.class
            ),
        )?;
    }
    Ok(())
}

pub(super) fn maintenance(out: &mut dyn Write, item: &MaintenanceReport) -> Result<()> {
    line(out, format_args!(
        "kind={} source={} moves={} publication_lsn={} completed_lsn={} wear={} health={} available_delta={}",
        item.kind.name(), item.source, item.moves.len(), item.publication_lsn, item.completed_lsn,
        item.source_erase_count, item.source_health, item.available_change,
    ))?;
    for step in &item.moves {
        line(
            out,
            format_args!(
                "moved_lba={} from={} to={} version={} class={}",
                step.lba, step.previous, step.current, step.version, step.class
            ),
        )?;
    }
    Ok(())
}

pub(super) fn plan(out: &mut dyn Write, item: Option<&MaintenancePlan>) -> Result<()> {
    let Some(item) = item else {
        return line(out, format_args!("candidate=none"));
    };
    line(
        out,
        format_args!(
            "kind={} candidate={} live={} destination_pages={} available_delta={} retires={}",
            item.kind.name(),
            item.block,
            item.live_pages,
            item.destination_pages,
            item.expected_available_change,
            item.erase_retires_source,
        ),
    )
}

pub(super) fn stats(out: &mut dyn Write, item: &DeviceReport, blocks: bool) -> Result<()> {
    let g = item.geometry;
    let inventory = &item.inventory;
    line(
        out,
        format_args!(
            "device={} version=1 blocks={} pages_per_block={} sector_bytes={} logical_sectors={}",
            item.identity, g.blocks, g.pages_per_block, g.sector_bytes, g.logical_sectors
        ),
    )?;
    journal(out, &item.journal)?;
    line(out, format_args!(
        "live={} stale={} torn={} reserve={} ready={} host_available={} scanned={} retired={} erasing={} pending_programs={} held_erased={} floating={} scan_reads={} scan_bytes={}",
        inventory.live, inventory.stale, inventory.torn, inventory.reserve_pages, inventory.ready_pages,
        inventory.host_pages, inventory.scanned_slots, item.wear.retired, item.wear.erasing, item.pending_programs,
        inventory.held_erased, inventory.floating_pages, inventory.scan_io.read_calls, inventory.scan_io.read_bytes,
    ))?;
    for class in [flashrill::DataClass::Hot, flashrill::DataClass::Cold] {
        let pool = &inventory.pools[class as usize];
        line(out, format_args!(
            "pool={} blocks={} live={} stale={} torn={} placeable={} target_pages={} host_quota={}",
            class, pool.assigned_blocks, pool.live_pages, pool.stale_pages, pool.torn_pages,
            pool.placeable_pages, pool.target_pages,
            pool.placeable_pages.saturating_add(inventory.floating_pages).saturating_sub(inventory.reserve_pages),
        ))?;
    }
    line(
        out,
        format_args!(
            "live_hot={} live_cold={}",
            item.live_hot_pages, item.live_cold_pages
        ),
    )?;
    let amplification = item
        .write_amplification()
        .map_or_else(|| "none".into(), |value| format!("{value:.6}"));
    line(out, format_args!(
        "host_bytes={} programmed_bytes={} amplification={} programs_host={} programs_gc={} programs_wear={} programs_retire={}",
        item.host_bytes, item.programmed_bytes, amplification, item.program_origins[0], item.program_origins[1],
        item.program_origins[2], item.program_origins[3],
    ))?;
    line(
        out,
        format_args!(
            "moved={} completed_orphans={} abandoned_torn={} trimmed={} erases={} erase_retries={}",
            item.moved_pages,
            item.completed_orphans,
            item.abandoned_torn,
            item.trim_pages,
            item.erased_blocks,
            item.erase_retries,
        ),
    )?;
    let buckets = |values: &std::collections::BTreeMap<u64, usize>| {
        values
            .iter()
            .map(|(wear, count)| format!("{wear}:{count}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    line(
        out,
        format_args!(
            "wear_all={} wear_writable={}",
            buckets(&item.wear.all),
            buckets(&item.wear.writable)
        ),
    )?;
    if blocks {
        for block in &inventory.blocks {
            let class = block
                .class
                .map_or_else(|| "-".into(), |class| class.name().to_owned());
            line(out, format_args!(
                "block={} epoch={} erase_count={} state={} retired_lsn={:?} class={} live={} stale={} torn={} erased={} placeable={} role={} pending={}",
                block.block, block.state.epoch, block.state.erase_count, block.state.health, block.state.bad_lsn,
                class, block.live, block.stale, block.torn, block.erased, block.placeable(), block.role(), block.pending,
            ))?;
        }
    }
    Ok(())
}

pub(super) fn audit(out: &mut dyn Write, item: &AuditReport) -> Result<()> {
    line(out, format_args!(
        "audit_lsn={} active={} verified={} known_pending={} dirty={} torn={} erased={} discrepancy_count={}",
        item.lsn, item.active, item.verified, item.known_pending, item.dirty, item.torn, item.erased, item.problems.len(),
    ))?;
    for note in &item.problems {
        line(out, format_args!("audit_issue={note}"))?;
    }
    Ok(())
}

pub(super) fn recovery(out: &mut dyn Write, pending: &[PendingRecovery]) -> Result<()> {
    line(out, format_args!("pending_recovery={}", pending.len()))?;
    for item in pending {
        let address = item
            .address
            .map_or_else(|| "-".into(), |ppa| ppa.to_string());
        line(
            out,
            format_args!(
                "action={} id={} block={} ppa={address}",
                item.action, item.id, item.block
            ),
        )?;
    }
    Ok(())
}

pub(super) fn analysis(out: &mut dyn Write, result: &MaintenanceAnalysis) -> Result<()> {
    line(
        out,
        format_args!("analysis={} lsn={}", result.kind.name(), result.last_lsn),
    )?;
    plan(out, result.selected.as_ref())?;
    for item in &result.candidates {
        line(out, format_args!(
            "block={} reason={} live={} stale={} placeable={} wear={} target_min_wear={} target_available={:?} net_pages={:?} version_bound={:?}",
            item.block, item.reason.name(), item.live, item.stale, item.placeable, item.wear,
            item.required_destination_wear, item.available_destination_pages, item.net_pages, item.latest_version_bound,
        ))?;
    }
    Ok(())
}

pub(super) fn admission(out: &mut dyn Write, item: &WritePlan) -> Result<()> {
    line(out, format_args!(
        "admission={} lsn={} requested={} overwrites={} erased={} reserve={} host_available={} after_foreground_gc={:?}",
        item.status, item.lsn, item.requested_sectors, item.mapped_in_range, item.erased_pages,
        item.protected_pages, item.immediately_available, item.estimated_after_step,
    ))?;
    for pool in &item.pools {
        line(
            out,
            format_args!(
                "pool={} blocks={} live={} stale={} placeable={} target_pages={} host_quota={}",
                pool.class,
                pool.assigned_blocks,
                pool.live_pages,
                pool.stale_pages,
                pool.placeable_pages,
                pool.target_pages,
                pool.host_quota,
            ),
        )?;
    }
    if let Some(candidate) = &item.candidate {
        plan(out, Some(candidate))?;
    }
    Ok(())
}

pub(super) fn workload(out: &mut dyn Write, item: &WorkloadReport) -> Result<()> {
    for step in &item.steps {
        let check = step
            .verified_crc32c
            .map_or_else(|| "-".into(), |value| format!("{value:08x}"));
        line(out, format_args!(
            "trace_line={} action={} lsn={} elapsed_ns={} logical_bytes={} crc32c={} media_reads={} media_bytes={}",
            step.source_line, step.action, step.lsn, step.elapsed_ns, step.logical_bytes, check,
            step.media_reads, step.media_bytes,
        ))?;
        if let Some(work) = &step.maintenance {
            maintenance(out, work)?;
        }
    }
    for (name, timing) in &item.timings {
        line(
            out,
            format_args!(
                "operation={name} samples={} p50_ns={} p95_ns={}",
                timing.samples, timing.median_ns, timing.p95_ns
            ),
        )?;
    }
    line(out, format_args!(
        "workload_verified_sectors={} crc32c={:08x} host_bytes={} programmed_bytes={} trim_pages={} erases={} moved={}",
        item.checked_sectors, item.final_crc32c, item.host_bytes, item.programmed_bytes,
        item.trim_pages, item.erased_blocks, item.moved_pages,
    ))
}
