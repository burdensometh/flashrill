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

## Growing an existing device

All blocks of a v1 image have the same page count. `expand FILE` appends
erase blocks from a plan while keeping every original block in place. A plan
names new page counts per block, and optionally raises the logical extent and
reserve:

```bash
printf 'add_pages = 32, 16, 8\nlogical_sectors = 512\n' > /tmp/grow.conf
"$fr" --root var/device expand /tmp/grow.conf
"$fr" --root var/device layout
"$fr" --root var/device stats --blocks
```

`add_pages` takes one count per new block, so appended blocks may differ
from the original geometry and from each other. `add_block = N` adds a single
block, `blocks = N` with `pages_per_block = P` adds a uniform run, and
`factory_bad` names absolute new block numbers. `layout.v2` commits the
per-block extents. Writing, scanning and erasing use each block's own
boundary, so an erase never reaches into a neighbouring block.

An existing v1 directory without `layout.v2` opens through the original
uniform geometry and keeps its sector bytes, logical versions, bad reasons
and wear counts. Each successful `expand` appends its blocks; retrying an
interrupted call resumes the same switch. Expansion copies the original bytes untouched, extends the
image, and atomically installs the descriptor. If the switch is interrupted,
the next writable open (including `recover`) finishes the same layout; a
read-only open never mixes two layouts. After completion the device keeps
accepting host writes, reclamation and checkpoints.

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

Ordinary command success exits 0. File I/O errors exit 1, invalid inputs 2,
corrupt durable metadata 3, insufficient space 4, bad data pages 5 and
injected faults 6. `verify` and `audit` exit 5 after reporting damage. Source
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
| `before-image-extend` / `after-image-extend` | Around appending erased slots during an expansion |
| `before-layout-install` / `after-layout-install` | Around atomically replacing the layout descriptor |

See [FORMAT.md](FORMAT.md) and [samples](samples/README.md) for persistent
contracts and actual v1 devices. Main responsibilities are in `src/media`,
`src/mapping`, `src/journal`, `src/allocator`, `src/reclaim`,
`src/controller` and `src/telemetry`.
