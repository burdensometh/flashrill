# Native v1 images

The samples are generated with the same ordinary writer used for a new
device. Each directory has the file-backed media, journal, checkpoint and
coordination lock. Copy a directory before exercising writable recovery.

| Sample | State before writable recovery |
|---|---|
| `clean` | One ordinary sector and one all-FF sector |
| `trimmed` | Written range with a discarded middle sector |
| `worn` | Two completed block erases, static wear relocation, factory bad block |
| `orphan` | Complete physical replacement page with no logical map publication |
| `pending-erase` | Fully erased block with only its journal intent persisted |

These samples predate `layout.v2`. Opening them uses the uniform geometry in
the image header. Running `expand` on a copy appends new blocks and writes
`layout.v2`; the original samples remain descriptor-free and keep their
observable state.

Create fresh samples with `bash scripts/make-v1-samples.sh NEW_DIRECTORY`.
Device identities are random. `bash scripts/check-v1-samples.sh samples/v1
NEW_DIRECTORY` independently compares maps, read bytes, metrics, physical
audit and trace before and after recovery, with the generated identity
disregarded. The binary members themselves are bound by the source file
manifest in the verification evidence.
