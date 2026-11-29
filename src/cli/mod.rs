mod args;
mod report;

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use flashrill::{Controller, Error, FileGates, FormatOptions, Result};

use self::args::Arguments;

const HELP: &str = "FlashRill v1
Usage: flashrill [--root DIR] [--gates DIR] [--gate-timeout-ms N] COMMAND

  format CONFIG                Format a new device directory
  read START COUNT OUTPUT      Read sectors to a file or - for stdout
  write START INPUT [COUNT]    Program sectors from a file or - for stdin
  write-conditional PLAN INPUT Program targets atomically if their versions match
  write-plan START COUNT       Estimate host capacity without reserving pages
  trim START COUNT             Discard a logical span
  map [START COUNT]            Show addresses and versions of mapped sectors
  verify                       Verify all live mapped page identities and bytes
  audit                        Compare mapped and unmapped slots to durable receipts
  stats [--blocks]             Show capacity, wear, bad blocks and amplification
  inspect                      Show durable journal and checkpoint positions
  trace [COUNT]                Print the last events in the current journal
  recover [--plan]             Reconcile incomplete physical work or show actions
  checkpoint                   Save state and compact the journal
  gc-plan [--explain]           Show the next candidate and optional per-block reasons
  gc [STEPS]                   Relocate and erase up to STEPS victims
  wear-plan [--explain]         Show a static wear-leveling candidate
  wear                         Perform one static wear-leveling step
  retire BLOCK                 Drain and retire a block
  workload TRACE               Run and independently check a fresh-device trace
  help | version
";

pub fn run(args: impl Iterator<Item = OsString>) -> Result<u8> {
    let mut args = Arguments::new(args.collect());
    let global = Global::from_args(&mut args)?;
    let command = args.maybe_word()?.unwrap_or_else(|| "help".into());
    let mut out = BufWriter::new(io::stdout().lock());
    let code = dispatch(&global, &command, &mut args, &mut out);
    // Flush a delivered streaming prefix even when a later page fails.
    let flush = out
        .flush()
        .map_err(|e| io_error("flush standard output", Path::new("-"), e));
    match (code, flush) {
        (Err(error), _) | (Ok(_), Err(error)) => Err(error),
        (Ok(code), Ok(())) => Ok(code),
    }
}

fn dispatch(
    global: &Global,
    command: &str,
    args: &mut Arguments,
    out: &mut dyn Write,
) -> Result<u8> {
    match command {
        "help" | "--help" | "-h" => {
            args.end()?;
            report::line(out, format_args!("{HELP}"))?;
            return Ok(0);
        }
        "version" | "--version" => {
            args.end()?;
            report::line(out, format_args!("flashrill {}", env!("CARGO_PKG_VERSION")))?;
            return Ok(0);
        }
        "format" => {
            let path = args.path("configuration")?;
            args.end()?;
            let controller = Controller::format(&global.root, FormatOptions::read(path)?)?;
            return report::journal(out, &controller.inspect_prefix()?).map(|()| 0);
        }
        _ => {}
    }
    let controller = global.open()?;
    match command {
        "read" => {
            let start = args.number("start LBA")?;
            let length = args.number("sector count")?;
            let path = args.path("output")?;
            args.end()?;
            if path == Path::new("-") {
                let mut stream = out;
                controller.read(start, length, &mut stream)?;
            } else {
                let receipt = controller.read_file(start, length, &path)?;
                report::line(
                    out,
                    format_args!(
                        "read_lsn={} start={} sectors={} mapped={} bytes={} media_reads={} media_bytes={}",
                        receipt.lsn, receipt.start, receipt.sectors, receipt.mapped, receipt.bytes,
                        receipt.physical.read_calls, receipt.physical.read_bytes,
                    ),
                )?;
            }
        }
        "write" => {
            let start = args.number("start LBA")?;
            let path = args.path("input")?;
            let count = args.maybe_number("sector count")?;
            args.end()?;
            let geometry = controller.geometry()?;
            let sectors = geometry
                .logical_sectors
                .min(flashrill::mapping::MAX_BATCH_SECTORS as u64);
            let length = sectors * u64::from(geometry.sector_bytes);
            let receipt = match count {
                Some(count) => {
                    let mut stream = input_stream(&path)?;
                    controller.write_from(start, count, &mut stream)?
                }
                None => {
                    let bytes = read_input(&path, length.min(64 * 1024 * 1024))?;
                    controller.write(start, &bytes)?
                }
            };
            report::line(
                out,
                format_args!(
                    "write_lsn={} start={start} sectors={}",
                    receipt.lsn,
                    receipt.entries.len()
                ),
            )?;
            if let Some(maintenance) = receipt.foreground_gc {
                report::maintenance(out, &maintenance)?;
            }
            report::mapping(out, &receipt.entries)?;
        }
        "trim" => {
            let start = args.number("start LBA")?;
            let count = args.number("sector count")?;
            args.end()?;
            let receipt = controller.trim(start, count)?;
            report::line(
                out,
                format_args!(
                    "trim_lsn={} start={} sectors={} removed={}",
                    receipt.lsn, receipt.start, receipt.sectors, receipt.removed
                ),
            )?;
        }
        "write-conditional" => {
            let plan_path = args.path("conditional plan")?;
            let input = args.path("input")?;
            args.end()?;
            let plan = read_conditional_plan(&plan_path)?;
            let receipt = if input == Path::new("-") {
                let mut stream = input_stream(&input)?;
                controller.write_conditional_from(&plan, &mut stream)?
            } else {
                let bytes = read_input(&input, 64 * 1024 * 1024)?;
                controller.write_conditional(&plan, &bytes)?
            };
            report::line(
                out,
                format_args!(
                    "write_lsn={} targets={}",
                    receipt.lsn,
                    receipt.entries.len()
                ),
            )?;
            if let Some(maintenance) = receipt.foreground_gc {
                report::maintenance(out, &maintenance)?;
            }
            report::mapping(out, &receipt.entries)?;
        }
        "write-plan" => {
            let start = args.number("start LBA")?;
            let count = args.number("sector count")?;
            args.end()?;
            report::admission(out, &controller.plan_write(start, count)?)?;
        }
        "map" => {
            let span = match args.maybe_number("start LBA")? {
                Some(start) => (start, args.number("sector count")?),
                None => (0, controller.geometry()?.logical_sectors),
            };
            args.end()?;
            report::mapping(out, &controller.map(span.0, span.1)?)?;
        }
        "verify" => {
            args.end()?;
            let result = controller.verify()?;
            report::line(
                out,
                format_args!(
                    "lsn={} mapped={} valid={} damaged={}",
                    result.lsn,
                    result.mapped,
                    result.valid,
                    result.damaged.len()
                ),
            )?;
            for failure in &result.damaged {
                report::line(out, format_args!("damage={failure:?}"))?;
            }
            if !result.damaged.is_empty() {
                return Ok(5);
            }
        }
        "stats" => {
            let blocks = match args.maybe_word()?.as_deref() {
                None => false,
                Some("--blocks") => true,
                Some(other) => {
                    return Err(Error::Invalid(format!("unknown stats option {other:?}")))
                }
            };
            args.end()?;
            report::stats(out, &controller.statistics()?, blocks)?;
        }
        "inspect" => {
            args.end()?;
            report::journal(out, &controller.inspect_prefix()?)?;
        }
        "recover" => {
            match args.maybe_word()?.as_deref() {
                None => report::journal(out, &controller.recover()?)?,
                Some("--plan") => {
                    args.end()?;
                    report::recovery(out, &controller.recovery_plan()?)?;
                }
                Some(other) => {
                    return Err(Error::Invalid(format!("unknown recovery option {other:?}")))
                }
            };
        }
        "trace" => {
            let count = args.maybe_number("event count")?.unwrap_or(20);
            args.end()?;
            for entry in controller.trace_receipts(count)? {
                report::line(
                    out,
                    format_args!(
                        "lsn={} byte={} event={} {}",
                        entry.lsn, entry.offset, entry.event, entry.detail
                    ),
                )?;
            }
        }
        "checkpoint" => {
            args.end()?;
            report::line(
                out,
                format_args!("checkpoint_lsn={}", controller.checkpoint()?),
            )?;
        }
        "gc-plan" | "wear-plan" => {
            let explain = match args.maybe_word()?.as_deref() {
                None => false,
                Some("--explain") => true,
                Some(other) => {
                    return Err(Error::Invalid(format!("unknown planning option {other:?}")))
                }
            };
            args.end()?;
            let gc = command == "gc-plan";
            if explain {
                use flashrill::reclaim::PlanKind;
                let kind = if gc {
                    PlanKind::GarbageCollect
                } else {
                    PlanKind::Wear
                };
                report::analysis(out, &controller.analyze_maintenance(kind)?)?;
            } else {
                let plan = if gc {
                    controller.plan_gc()?
                } else {
                    controller.plan_wear()?
                };
                report::plan(out, plan.as_ref())?;
            }
        }
        "gc" => {
            let count: usize = args.maybe_number("step count")?.unwrap_or(1);
            args.end()?;
            if count > 10_000 {
                return Err(Error::Invalid("gc step count must not exceed 10000".into()));
            }
            let mut completed = 0;
            while completed < count {
                let Some(item) = controller.collect_step()? else {
                    break;
                };
                report::maintenance(out, &item)?;
                completed += 1;
            }
            report::line(out, format_args!("gc_steps={completed}"))?;
        }
        "wear" | "retire" => {
            let block = if command == "retire" {
                Some(args.number("block")?)
            } else {
                None
            };
            args.end()?;
            let result = match block {
                Some(block) => controller.retire_block(block)?,
                None => controller.level_step()?,
            };
            match result {
                Some(item) => report::maintenance(out, &item)?,
                None => report::line(out, format_args!("result=no-step"))?,
            }
        }
        "audit" => {
            args.end()?;
            let audit = controller.audit()?;
            report::audit(out, &audit)?;
            if !audit.problems.is_empty() {
                return Ok(5);
            }
        }
        "workload" => {
            let trace = args.path("workload trace")?;
            args.end()?;
            let workload = flashrill::telemetry::Workload::read(trace)?;
            report::workload(out, &workload.run(&controller)?)?;
        }
        _ => {
            return Err(Error::Invalid(format!(
                "unknown command {command:?}; see help"
            )))
        }
    }
    Ok(0)
}

struct Global {
    root: PathBuf,
    gates: Option<PathBuf>,
    timeout: Duration,
}

impl Global {
    fn from_args(args: &mut Arguments) -> Result<Self> {
        let mut root = None;
        let mut gates = None;
        let mut timeout = None;
        while let Some(opt) = args.peek_word() {
            match opt {
                "--root" if root.is_none() => {
                    args.skip();
                    root = Some(args.path("device root")?);
                }
                "--gates" if gates.is_none() => {
                    args.skip();
                    gates = Some(args.path("gate directory")?);
                }
                "--gate-timeout-ms" if timeout.is_none() => {
                    args.skip();
                    timeout = Some(args.number("gate timeout")?);
                }
                "--root" | "--gates" | "--gate-timeout-ms" => {
                    return Err(Error::Invalid(format!("repeated global option {opt}")));
                }
                _ => break,
            }
        }
        if timeout.is_some() && gates.is_none() {
            return Err(Error::Invalid("gate timeout requires --gates".into()));
        }
        let root = root
            .or_else(|| std::env::var_os("FLASHRILL_ROOT").map(PathBuf::from))
            .unwrap_or_else(|| "var/flashrill".into());
        Ok(Self {
            root,
            gates,
            timeout: Duration::from_millis(timeout.unwrap_or(30_000)),
        })
    }

    fn open(&self) -> Result<Controller> {
        let controller = Controller::open(&self.root)?;
        Ok(match &self.gates {
            Some(dir) => controller.with_checkpoints(FileGates::new(dir, self.timeout)),
            None => controller,
        })
    }
}

fn input_stream(path: &Path) -> Result<Box<dyn Read>> {
    if path == Path::new("-") {
        Ok(Box::new(io::stdin().lock()))
    } else {
        Ok(Box::new(
            File::open(path).map_err(|e| io_error("open input", path, e))?,
        ))
    }
}

fn read_input(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let stream = input_stream(path)?;
    let mut bytes = Vec::new();
    stream
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io_error("read input", path, e))?;
    if bytes.len() as u64 > limit {
        return Err(Error::Invalid(format!(
            "input exceeds command byte limit {limit}"
        )));
    }
    Ok(bytes)
}

/// Reads a conditional plan: one `LBA VERSION` pair per line, where VERSION
/// is a logical version from `map` or `unmapped` to require a hole. Empty
/// lines and `#` comments are ignored.
fn read_conditional_plan(path: &Path) -> Result<Vec<flashrill::controller::ConditionalTarget>> {
    let raw = std::fs::read(path).map_err(|e| io_error("read conditional plan", path, e))?;
    let text = String::from_utf8(raw)
        .map_err(|_| Error::Invalid("conditional plan must be UTF-8 text".into()))?;
    let mut plan = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split_whitespace();
        let lba: u64 = fields
            .next()
            .unwrap_or_default()
            .parse()
            .map_err(|_| Error::Invalid(format!("plan line {}: invalid LBA", index + 1)))?;
        let version = match fields.next() {
            Some("unmapped") => None,
            Some(raw) => Some(raw.parse::<u64>().map_err(|_| {
                Error::Invalid(format!("plan line {}: invalid version {raw:?}", index + 1))
            })?),
            None => {
                return Err(Error::Invalid(format!(
                    "plan line {}: missing version or \"unmapped\"",
                    index + 1
                )))
            }
        };
        if fields.next().is_some() {
            return Err(Error::Invalid(format!(
                "plan line {}: unexpected extra field",
                index + 1
            )));
        }
        plan.push(flashrill::controller::ConditionalTarget { lba, version });
    }
    Ok(plan)
}

pub(super) fn io_error(operation: &'static str, file: &Path, source: std::io::Error) -> Error {
    Error::Io {
        operation,
        file: file.to_owned(),
        source,
    }
}
