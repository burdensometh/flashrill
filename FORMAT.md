# FlashRill v1 disk format

A device directory has `image.bin`, `journal.v1`, a checkpoint file
(`checkpoint.v1` on a fresh device, `checkpoint.v2` after the first
explicit checkpoint) and `device.lock`. Locking is advisory among
FlashRill processes. The files of an open device belong to that device.
Run experiments on offline copies. All integers are unsigned and
little-endian. A checksum means CRC32C. Binary examples under
`samples/v1` use the real writer and reader.

## Image

The image starts with a 128-byte header. Bytes 0–7 are `FRIMAGE1`, followed
by a 16-byte device identity, fixed geometry and zero padding to byte 124.
The final four bytes checksum the first 124 bytes. Geometry contains
`blocks:u32, pages_per_block:u32, sector_bytes:u32, logical_sectors:u64,
reserve_pages:u32, erase_limit:u64, wear_gap:u64` in this order.

A slot occupies `48 + sector_bytes + 8` bytes. Slot `(block,page)` has a
byte offset of `128 + (block * pages_per_block + page) * slot_bytes`.
An erased slot is entirely `0xff`. The programmed form is a 48-byte header
followed by a sector and the eight-byte `FRDONE1\0` footer. The header
contains `FRPAGE1\0`, `lba:u64`, `logical_version:u64`, `erase_epoch:u64`,
`program_id:u64`, payload CRC32C and CRC32C of the preceding header bytes.
Using a slot again requires a full block erase at the next epoch. Torn
nonempty slots remain consumed until erase.

## Journal

The 36-byte file header has `FRLOG1\0\0`, the device identity,
`base_lsn:u64` and the file-header CRC32C. Frames are sequential from
`base_lsn + 1`. Each contains:

- Four bytes `FRJ1`, `body_bytes:u32`, `lsn:u64`, `body_crc:u32` and
  `header_crc:u32`. The body checksum covers the encoded LSN and the
  body. The header checksum covers the preceding 20 bytes of the frame.
- The event body starts with a one-byte kind, followed by the payload
  below. A page address is `block:u32, page:u32, epoch:u64`. A mapping
  receipt is `lba:u64`, address, `logical_version:u64, program_id:u64`.
- A 12-byte footer contains `FRJE` and the same LSN.

| Kind | Payload in order |
|---|---|
| 1 ProgramIntent | Incoming mapping receipt, prior-address presence byte, optional prior address, payload CRC32C, origin byte |
| 2 ProgramDone | `program_id:u64` |
| 3 Abandon | `program_id:u64, torn:u8` |
| 4 MapCommit | `count:u32` followed by that many `program_id:u64` |
| 5 Trim | `start_lba:u64, sectors:u64, removed:u32` |
| 6 EraseIntent | `block:u32, old_epoch:u64` |
| 7 EraseDone | `erase_id:u64` |
| 8 Retire | `block:u32` |
| 9 EraseRetry | `erase_id:u64` |

Origins 0–3 are host, GC, wear and operator retirement. The initial
program and erase IDs are the LSN of the corresponding intent. A host
program establishes a new logical version equal to its program ID. A
relocation preserves its prior logical version. MapCommit consumes complete
programs with matching predecessors and publishes their incoming receipts.
All verified frames up to the checkpoint are covered by that checkpoint,
even if still present in the journal after interruption. A short final
frame is ignored by read-only open and discarded by writable recovery.
A full invalid header, CRC, footer or a broken sequence is an error.

## Checkpoint

A checkpoint file has an eight-byte magic, the device identity,
`body_bytes:u32`, body and a CRC32C over all the preceding bytes. The body
stores the confirmed `lsn:u64`, block table `count:u32` and one row per
block in physical order. Each row holds `erase_count:u64`, health tag and
`bad_lsn:u64`. Health tags 0–3 are ready, factory bad, operator retired and
endurance retired. Each row's epoch equals its completed erase count.
Factory entries have bad LSN zero. A ready row has no bad record.

After the block table comes the mapping section and eleven 64-bit
counters: committed host bytes, four program-origin page counts,
published move pages, completed orphan pages, torn abandoned programs,
trimmed pages, completed erases, and erase retry requests. Pending
operations are resolved before taking a checkpoint.

### v1 checkpoint (`checkpoint.v1`, magic `FRCKPT1\0`)

The mapping section is `map_count:u32` followed by that many mapping
receipts in LBA order, one receipt per mapped sector. A receipt is
`lba:u64`, page address (`block:u32, page:u32, epoch:u64`),
`logical_version:u64` and `program_id:u64`. New devices are still
formatted with a v1 checkpoint, and the v1 reader remains fully
supported: such a device keeps reading and writing with no migration
until an explicit checkpoint is taken.

### v2 checkpoint (`checkpoint.v2`, magic `FRCKPT2\0`)

The mapping section is `run_count:u32` followed by run records, each
describing a contiguous logical extent whose sectors occupy consecutive
pages of one physical block. A run never spans two blocks. Records are
ordered by LBA and are mutually disjoint. Two tags are defined:

- Tag 1, single sector: one complete mapping receipt, identical to a v1
  receipt (40 bytes). Used for isolated sectors.
- Tag 2, run: `start_lba:u64`, `length:u32`, `first_block:u32`,
  `first_page:u32`, `epoch:u64`, `first_program_id:u64`,
  `program_step:u32` and a one-byte version mode. Sector *i* maps to
  page `first_page + i` of `first_block` at `epoch`, with program id
  `first_program_id + i * program_step` (`program_step` is never zero).
  Version mode 0 derives each logical version from its program id, the
  invariant of a host write. Mode 1 instead stores `length` explicit
  `logical_version:u64` values, preserving arbitrary prior versions
  after relocation.

A middle overwrite or TRIM splits a run in place; the untouched sides
keep their original physical receipts and per-sector versions. Adjacent
runs that again form one logical, physical and program-id progression
are re-merged on commit. Reopen decodes runs directly: a point read or
reclaim-block selection resolves the one run it needs rather than
expanding the whole extent into per-sector records.

### Upgrade and crash behavior

At the first explicit checkpoint of a v1 device, the writer syncs a
`checkpoint.v2` draft, renames it into place, removes the old
`checkpoint.v1` and syncs the directory; the journal is then replaced as
below. If only `checkpoint.v1` exists it is loaded; once `checkpoint.v2`
exists it wins and all later checkpoints use v2. A crash before the v2
rename leaves the v1 checkpoint authoritative and no v2 file; a crash
afterward leaves the valid v2 checkpoint (the stale v1 copy, if its
removal was interrupted, is ignored while v2 is present) and its covered
journal prefix. Recovery verifies frame continuity and applies only the
suffix.
