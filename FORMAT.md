# FlashRill v1 disk format

A device directory has `image.bin`, `journal.v1`, `checkpoint.v1` and
`device.lock`, plus an optional `free-index.v1`. Locking is advisory among
FlashRill processes. The files of an open device belong to that device. Run
experiments on offline copies. All integers are unsigned and little-endian.
A checksum means CRC32C. Binary examples under `samples/v1` use the real
writer and reader.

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

The file has eight-byte magic `FRCKPT1\0`, the device identity,
`body_bytes:u32`, body and a CRC32C over all the preceding bytes.
The body stores the confirmed `lsn:u64`, block table `count:u32` and
one row per block in physical order. Each row holds `erase_count:u64`,
health tag and `bad_lsn:u64`. Health tags 0–3 are ready, factory bad,
operator retired and endurance retired. Each row's epoch equals its
completed erase count. Factory entries have bad LSN zero. A ready row
has no bad record.

Next come `map_count:u32`, that many mapping receipts in LBA order and
eleven 64-bit counters: committed host bytes, four program-origin page
counts, published move pages, completed orphan pages, torn abandoned
programs, trimmed pages, completed erases, and erase retry requests.
Pending operations are resolved before taking a checkpoint.

The writer syncs the checkpoint draft, renames it over the previous
checkpoint, syncs the containing directory, then replaces the journal
with a new file based at the checkpoint LSN. A crash between the two
replacements leaves a newer valid checkpoint and its covered journal
prefix. Recovery verifies frame continuity and applies only the suffix.

## Free index

The optional `free-index.v1` sidecar lets a reopened device allocate free
pages without scanning the whole image. Its absence is ordinary: devices
whose checkpoint predates the feature simply scan every block. The file has
eight-byte magic `FRFREE1\0`, the device identity, a `body_bytes:u32`, body
and a CRC32C over all preceding bytes.

The body stores `checkpoint_lsn:u64`, `blocks:u32`, `pages_per_block:u32`,
one `epoch:u64` per block in physical order, then one slot-class byte per
physical slot in block/page order. Slot classes are 0 erased, 1 programmed
and 2 torn. The index is captured from a complete media scan only after all
programs and erases are reconciled, and is installed atomically next to the
checkpoint it describes.

On open, an index that is missing, fails its CRC or identity checks, matches
different geometry, or is newer than the checkpoint is discarded in favor of
a full scan. An older index is still usable block by block. A block is served
from the index only while its live erase epoch equals the captured epoch and
neither an unresolved program or erase nor a replayed post-checkpoint program
touched it; every other block is read from the media first, so an unconfirmed
page is never treated as free. Within one process, media reads are cached per
block and epoch; an erase invalidates the cached entry.
