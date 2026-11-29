# FlashRill

FlashRill is a file-backed flash translation layer for Linux. It serves
logical block addresses (LBAs), programs out of place into physical
pages, and reclaims space by moving live pages and erasing whole blocks.
The Rust library and the command line use the same persistent format.

## Run a local device

Requires Rust 1.89 or newer, Bash for the examples, and a Linux filesystem
with file locking, atomic rename and file and directory synchronization.
Cargo uses only the standard library.

```bash
cargo build --locked --offline
fr=target/debug/flashrill
mkdir -p var
"$fr" --root var/device format config/demo.conf
dd if=/dev/zero bs=512 count=3 status=none | "$fr" --root var/device write 0 - 3
"$fr" --root var/device trim 1 1
"$fr" --root var/device read 0 3 - | sha256sum
"$fr" --root var/device stats --blocks
"$fr" --root var/device gc-plan --explain
"$fr" --root var/device checkpoint
"$fr" --root var/device recover
```

`format` creates a new directory in an existing parent. `config/demo.conf`
uses 512-byte sectors and includes a factory bad block. `config/default.conf`
uses 4 KiB sectors. `FLASHRILL_ROOT` supplies an alternative default to
`var/flashrill`. Options `--root`, `--gates` and `--gate-timeout-ms` go before
the command.

## Host I/O and lifecycle

- Write an integral number of sectors beginning at an LBA. Omitting the
  optional count lets the CLI infer it from up to 64 MiB of input. Supply
  the count to stream an exact-length request through bounded memory and
  transient local staging. Every supplied sector is programmed at a new
  physical location. A single durable mapping record publishes the entire
  range. The receipt contains its LSN and each new address and version.
- A read pins the current committed mapping under the device's shared
  lock. Requests specify a start and count, so the end is exclusive.
  Unmapped sectors read as zeros. A stored all-zero or all-FF sector is
  an ordinary mapped sector. A named output is atomically installed on
  success and must live outside the device directory. A streaming output
  can have a prefix if a later mapped page is damaged.
  Library callers can use `pin_read` to reuse the same shared view across
  ranges, then drop it to allow a writer. Read receipts record physical I/O.
- TRIM discards mappings in a logical range and reports how many it
  removed. Repeating a discard only changes newly present mappings.
  Freed mappings make pages stale; capacity becomes programmable again
  after a whole-block erase. Zero-length reads, writes and TRIM within
  the logical extent, including at its endpoint, leave the mapping alone.
- The allocator protects at least a block of erased pages for relocation.
  On space pressure a host write can try one productive GC step. If the
  remaining budget cannot accommodate the full range, it rejects the write.
  `write-plan` explains available and protected pages for an identified
  journal prefix. It acquires no reservation.
  Run `gc` to request more maintenance. A successful step reports how
  many pages it actually moved, which block it erased and the net space.
- Static leveling selects a sealed live block with sufficiently low wear,
  preferring older live data, and moves it into healthy higher-wear
  space. The vacated block becomes available for active writes. Use
  `wear-plan` and `wear` to inspect and apply one step. `retire N` drains an
  operator-selected block before permanently disallowing allocations.
  The ledger distinguishes operator, factory and endurance retirement.
- `inspect` and `recover --plan` show the verified log prefix and unresolved
  physical actions without changing files. `recover` or the next writable
  operation reconciles unfinished writes and erases. `verify` checks each
  live mapping against the media. `audit` also examines physically stopped,
  stale or abandoned slots. `trace` shows receipts in the current journal
  segment, and `checkpoint` persists a validated state before compacting it.

## Incremental replication

A replica that has already confirmed a watermark (a committed journal LSN)
only needs the logical changes after it. `replication-cursor` prints the
device identity, the latest committed watermark and the oldest LSN whose
history is still provable from the retained journal.

`replicate SINCE [END]` builds one self-describing, fully merged logical
delta for the half-open range `(SINCE, END]`; omitting `END` uses the cursor
watermark. The result is bound to the device identity and the chosen end
watermark and contains at most one entry per logical sector:

- only host mapping publications and TRIM discards are logical changes.
  GC, static wear-leveling and operator-retirement relocations preserve the
  logical version and are physical moves, so they never appear in a delta;
- repeated overwrites or discards of one sector collapse to its state at the
  end watermark (the final payload, or a delete). Updates carry the sector
  payload, its mapping address, logical version and a CRC32C;
- the end watermark must be a committed publication or discard, and a
  read-only open never reconciles work in flight, so uncommitted programs
  cannot leak into the transfer;
- when `SINCE` is older than the retained journal base (the checkpoint
  compaction point), the command fails with exit code 7 and a
  `ReplicationGap` message instead of presenting a partial log as a complete
  delta. The replica must then be rebuilt with a full transfer.

Ordinary command success exits 0. File I/O errors exit 1, invalid inputs 2,
corrupt durable metadata 3, insufficient space 4, bad data pages 5,
injected faults 6 and an unprovable incremental replication start 7.
`verify` and `audit` exit 5 after reporting damage. Source
and destination addresses are shown as `block:page@erase_epoch`. Media
bytes and metadata are simulated NAND behavior on one filesystem, with
no claim about physical-device power-loss or ECC behavior.

## Accounting and verification

The write-amplification numerator counts completed physical page payload
bytes. The denominator counts committed host write bytes. Completed orphan
pages contribute only to the numerator. Origin counts separately identify
host, GC, static leveling and operator retirement. Torn attempts and erase
retry requests are tracked separately. Reports include the numerator and
denominator and return `none` for the ratio before any host write. Wear
buckets describe all blocks, with a separate view of still writable blocks.

```bash
cargo test --locked --offline
bash scripts/demo.sh
bash scripts/faults.sh
bash scripts/workloads.sh
cargo bench --locked --offline --bench hotspots
```

The demo verifies independent expected bytes, TRIM, GC, static leveling
and exact amplification. The fault script exercises a real process crash
after a page header, an aborted mapping publication, a pending physical
erase and a checkpoint with the old log still present. The benchmark prints
p50 and p95 durations with workload sizes for sparse reads, GC selection,
checkpoint-plus-tail reopen and wear accounting.

`workload TRACE` runs a deterministic sequence against a freshly formatted
device reserved for the run. It checks every read and the final touched
extent against an independent logical model, then compares the physical
program, trim and erase totals with the operation receipts. Use
`config/sparse.trace` and `config/churn.trace` as examples. A trace supports
`write START COUNT SEED`, `read START COUNT`, `trim START COUNT`, `gc`,
`wear`, `retire BLOCK`, `checkpoint` and `reopen`.

Create `BOUNDARY.arm` in a gate directory. When a command with `--gates`
reaches it, the file is claimed and a new `BOUNDARY.PID.N.ready` appears with
context. Add a matching `.resume` or `.fail` file. Only one operation consumes
an arm. Gate timeout defaults to 30 seconds. Rust code can inject a
`Checkpoint` and optionally limit a specific physical write to a prefix.

| Boundary | Position |
|---|---|
| `program-header` | Header written, before page payload |
| `before-page-sync` / `after-page-sync` | Full page written, around physical synchronization |
| `before-logical-commit` / `after-logical-commit` | Around the durable host or relocation mapping commit |
| `before-journal-sync` | Complete event frame written, before file sync |
| `before-source-erase` | Relocated mapping is durable, before an erase intent |
| `during-erase` / `after-erase-sync` | Mid-erase, or after physical sync before completion record |
| `before-checkpoint-install` / `after-checkpoint-install` | Synced replacement around installation, before compacting the covered prefix |

See [FORMAT.md](FORMAT.md) and [samples](samples/README.md) for persistent
contracts and actual v1 devices. Main responsibilities are in `src/media`,
`src/mapping`, `src/journal`, `src/allocator`, `src/reclaim`,
`src/controller` and `src/telemetry`.
