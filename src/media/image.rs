use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil::{self, Draft};
use crate::{
    Boundary, Checkpoint, Error, Geometry, Layout, MediaTransfer, PageAddress, Result, TransferKind,
};

use super::activity::{Activity, IoActivity};
use super::layout::{LAYOUT_FILE, LAYOUT_NEXT};
use super::page::{PageTag, FOOT, FOOT_BYTES, OOB_BYTES};

const MAGIC: &[u8; 8] = b"FRIMAGE1";
const IMAGE_HEADER: usize = 128;

pub struct Image {
    pub identity: [u8; 16],
    /// The uniform geometry stored in the immutable v1 image header.
    pub geometry: Geometry,
    /// The effective layout: identical to `geometry` until an expansion.
    pub layout: Layout,
    pending: Option<Layout>,
    file: File,
    path: PathBuf,
    length: u64,
    activity: Activity,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Slot {
    Erased,
    Programmed(PageTag),
    Torn,
}

impl Image {
    pub(crate) fn create(path: &Path, geometry: Geometry, identity: [u8; 16]) -> Result<()> {
        geometry.validate()?;
        let layout = Layout::from_geometry(geometry, &Default::default())?;
        let mut file = fsutil::write_new(path)?;
        let mut header = Encode::default();
        header.bytes(MAGIC);
        header.bytes(&identity);
        geometry.encode(&mut header);
        header.0.resize(IMAGE_HEADER - 4, 0);
        let crc = crc32c(&header.0);
        header.u32(crc);
        file.write_all(&header.0)
            .map_err(|e| Error::io("write image header", path, e))?;
        write_erased(&file, path, IMAGE_HEADER as u64, layout.image_bytes())?;
        file.sync_all()
            .map_err(|e| Error::io("sync initial image", path, e))
    }

    pub fn open(path: impl AsRef<Path>, writable: bool) -> Result<Self> {
        let path = path.as_ref();
        let file = OpenOptions::new()
            .read(true)
            .write(writable)
            .open(path)
            .map_err(|e| Error::io("open image", path, e))?;
        let length = file
            .metadata()
            .map_err(|e| Error::io("inspect image length", path, e))?
            .len();
        if length < IMAGE_HEADER as u64 {
            return Err(Error::Corrupt("short image header".into()));
        }
        let mut header = [0; IMAGE_HEADER];
        file.read_exact_at(&mut header, 0)
            .map_err(|e| Error::io("read image header", path, e))?;
        let mut input = Decode::new(&header, "image header");
        if input.bytes(8)? != MAGIC {
            return Err(input.invalid("unrecognized media version"));
        }
        let identity = input.bytes(16)?.try_into().unwrap();
        let geometry = Geometry::decode(&mut input)?;
        if crc32c(&header[..IMAGE_HEADER - 4])
            != u32::from_le_bytes(header[IMAGE_HEADER - 4..].try_into().unwrap())
        {
            return Err(input.invalid("header CRC32C mismatch"));
        }
        let directory = fsutil::parent(path);
        let layout = Layout::load(&directory.join(LAYOUT_FILE), identity, geometry)?;
        let pending = Layout::load_optional(&directory.join(LAYOUT_NEXT), identity, geometry)?;
        let committed = layout.image_bytes();
        let ceiling = match &pending {
            Some(next) => {
                if !layout.is_prefix_of(next) || next.logical_sectors < layout.logical_sectors {
                    return Err(Error::Corrupt(
                        "pending layout is not an expansion of the committed layout".into(),
                    ));
                }
                next.image_bytes()
            }
            None => committed,
        };
        if length < committed || length > ceiling {
            return Err(Error::Corrupt(format!(
                "media length {length} outside layout bounds [{committed},{ceiling}]"
            )));
        }
        Ok(Self {
            identity,
            geometry,
            layout,
            pending,
            file,
            path: path.to_owned(),
            length,
            activity: Activity::default(),
        })
    }

    pub(crate) fn layout_path(&self) -> PathBuf {
        fsutil::parent(&self.path).join(LAYOUT_FILE)
    }

    fn next_path(&self) -> PathBuf {
        fsutil::parent(&self.path).join(LAYOUT_NEXT)
    }

    /// Finishes an expansion whose draft layout was durably installed before
    /// a process or power interruption. Safe to repeat.
    pub(crate) fn resume_expansion(&mut self, fault: &dyn Checkpoint) -> Result<()> {
        let Some(next) = self.pending.take() else {
            return Ok(());
        };
        let target = next.image_bytes();
        self.publish_draft(&next)?;
        fault.hit(
            Boundary::BeforeImageExtend,
            &format!("image_bytes={target}"),
        )?;
        write_erased(&self.file, &self.path, self.length, target)?;
        self.file
            .sync_data()
            .map_err(|e| Error::io("sync expanded image", &self.path, e))?;
        self.length = target;
        fault.hit(Boundary::AfterImageExtend, &format!("image_bytes={target}"))?;
        self.install_layout(&next, fault)?;
        Ok(())
    }

    /// Expands the media to a target layout. New blocks are appended as erased
    /// slots; existing bytes are never rewritten.
    pub(crate) fn expand(&mut self, target: Layout, fault: &dyn Checkpoint) -> Result<()> {
        if !self.layout.is_prefix_of(&target) {
            return Err(Error::Invalid(
                "target layout is not an expansion of the current layout".into(),
            ));
        }
        self.pending = Some(target);
        self.resume_expansion(fault)
    }

    fn publish_draft(&self, layout: &Layout) -> Result<()> {
        let mut draft = Draft::new(&self.next_path())?;
        draft.write(&layout.encode(self.identity)?)?;
        draft.sync()?;
        draft.publish(&self.next_path())
    }

    fn install_layout(&mut self, layout: &Layout, fault: &dyn Checkpoint) -> Result<()> {
        let detail = format!("blocks={}", layout.blocks);
        fault.hit(Boundary::BeforeLayoutInstall, &detail)?;
        std::fs::rename(self.next_path(), self.layout_path())
            .map_err(|e| Error::io("install layout", &self.layout_path(), e))?;
        fsutil::sync_dir(fsutil::parent(&self.path))?;
        self.layout = layout.clone();
        fault.hit(Boundary::AfterLayoutInstall, &detail)
    }

    pub fn slot_offset(&self, ppa: PageAddress) -> Result<u64> {
        if !self.layout.supports(ppa) {
            return Err(Error::Invalid(format!(
                "out of range physical address {ppa}"
            )));
        }
        let relative =
            self.layout.block_offset(ppa.block)? + u64::from(ppa.page) * self.layout.slot_bytes();
        Ok(IMAGE_HEADER as u64 + relative)
    }

    pub fn payload_offset(&self, ppa: PageAddress) -> Result<u64> {
        Ok(self.slot_offset(ppa)? + OOB_BYTES as u64)
    }

    pub fn activity(&self) -> IoActivity {
        self.activity.snapshot()
    }

    fn read_at(&self, mut data: &mut [u8], mut offset: u64) -> Result<()> {
        while !data.is_empty() {
            let result = self.file.read_at(data, offset);
            self.activity.read(result.as_ref().copied().unwrap_or(0));
            match result {
                Ok(0) => {
                    return Err(Error::io(
                        "read media",
                        &self.path,
                        io::ErrorKind::UnexpectedEof.into(),
                    ))
                }
                Ok(read) => {
                    data = &mut data[read..];
                    offset += read as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(Error::io("read media", &self.path, error)),
            }
        }
        Ok(())
    }

    fn write_at(&self, mut data: &[u8], mut offset: u64) -> Result<()> {
        while !data.is_empty() {
            let result = self.file.write_at(data, offset);
            self.activity.write(result.as_ref().copied().unwrap_or(0));
            match result {
                Ok(0) => {
                    return Err(Error::io(
                        "write media",
                        &self.path,
                        io::ErrorKind::WriteZero.into(),
                    ))
                }
                Ok(written) => {
                    data = &data[written..];
                    offset += written as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(Error::io("write media", &self.path, error)),
            }
        }
        Ok(())
    }

    fn transfer(
        &self,
        kind: TransferKind,
        operation_id: u64,
        data: &[u8],
        offset: u64,
        fault: &dyn Checkpoint,
    ) -> Result<()> {
        let current = MediaTransfer {
            kind,
            operation_id,
            offset,
            bytes: data.len(),
        };
        let size = fault.physical_write_limit(current)?;
        let prefix = data.get(..size).ok_or_else(|| {
            Error::Invalid("fault backend returned an invalid write length".into())
        })?;
        self.write_at(prefix, offset)?;
        if size < data.len() {
            return Err(Error::Fault(format!(
                "short {kind:?} for operation {operation_id}: wrote {size}/{} bytes",
                data.len()
            )));
        }
        Ok(())
    }

    pub fn sync(&self) -> Result<()> {
        self.activity.sync();
        self.file
            .sync_data()
            .map_err(|e| Error::io("sync media", &self.path, e))
    }

    pub fn slot(&self, ppa: PageAddress) -> Result<Slot> {
        let mut bytes = vec![0; self.layout.slot_bytes() as usize];
        self.read_at(&mut bytes, self.slot_offset(ppa)?)?;
        Ok(classify(&bytes))
    }

    pub fn scan_block(&self, block: u32) -> Result<Vec<Slot>> {
        let pages = self
            .layout
            .pages(block)
            .ok_or_else(|| Error::Invalid(format!("unknown block {block}")))?;
        let page_bytes = self.layout.slot_bytes() as usize;
        let start = self.slot_offset(PageAddress {
            block,
            page: 0,
            epoch: 0,
        })?;
        let per_chunk = (256 * 1024 / page_bytes).max(1);
        let mut result = Vec::with_capacity(pages as usize);
        let mut buffer = vec![0; page_bytes * per_chunk];
        while result.len() < pages as usize {
            let count = per_chunk.min(pages as usize - result.len());
            let slice = &mut buffer[..count * page_bytes];
            self.read_at(slice, start + (result.len() * page_bytes) as u64)?;
            result.extend(slice.chunks_exact(page_bytes).map(classify));
        }
        Ok(result)
    }

    pub fn read_page(
        &self,
        ppa: PageAddress,
        lba: u64,
        version: u64,
    ) -> Result<(PageTag, Vec<u8>)> {
        let mut slot = vec![0; self.layout.slot_bytes() as usize];
        self.read_at(&mut slot, self.slot_offset(ppa)?)?;
        let tag = PageTag::read(&slot).map_err(|e| Error::BadPage {
            lba,
            ppa,
            detail: e.to_string(),
        })?;
        if tag.lba != lba || tag.logical_version != version || tag.erase_epoch != ppa.epoch {
            return Err(Error::BadPage {
                lba,
                ppa,
                detail: "page tag disagrees with current mapping".into(),
            });
        }
        Ok((tag, slot[OOB_BYTES..slot.len() - FOOT_BYTES].to_vec()))
    }

    pub(crate) fn program(
        &self,
        ppa: PageAddress,
        tag: PageTag,
        data: &[u8],
        fault: &dyn Checkpoint,
    ) -> Result<()> {
        if data.len() != self.layout.sector_bytes as usize
            || tag.erase_epoch != ppa.epoch
            || tag.payload_crc != crc32c(data)
        {
            return Err(Error::Invalid("page payload and tag disagree".into()));
        }
        if self.slot(ppa)? != Slot::Erased {
            return Err(Error::Corrupt(format!(
                "cannot program consumed slot {ppa}"
            )));
        }
        let offset = self.slot_offset(ppa)?;
        let detail = format!("program={} ppa={ppa}", tag.program_id);
        self.transfer(
            TransferKind::PageHeader,
            tag.program_id,
            &tag.header(),
            offset,
            fault,
        )?;
        fault.hit(Boundary::ProgramHeader, &detail)?;
        self.transfer(
            TransferKind::PagePayload,
            tag.program_id,
            data,
            offset + OOB_BYTES as u64,
            fault,
        )?;
        self.transfer(
            TransferKind::PageFooter,
            tag.program_id,
            FOOT,
            offset + (OOB_BYTES + data.len()) as u64,
            fault,
        )?;
        fault.hit(Boundary::BeforePageSync, &detail)?;
        self.sync()?;
        fault.hit(Boundary::AfterPageSync, &detail)
    }

    pub(crate) fn erase(&self, block: u32, id: u64, fault: &dyn Checkpoint) -> Result<()> {
        let start = self.slot_offset(PageAddress {
            block,
            page: 0,
            epoch: 0,
        })?;
        // Each block is erased at its own extent. The next block may have a
        // different page count and must never be touched.
        let length = self.layout.block_bytes(block)? as usize;
        let split = length.div_ceil(2);
        let blank = vec![0xff; split.min(256 * 1024)];
        let detail = format!("erase={id} block={block}");
        for (index, (from, to)) in [(0, split), (split, length)].into_iter().enumerate() {
            let mut offset = from;
            while offset < to {
                let count = (to - offset).min(blank.len());
                self.transfer(
                    TransferKind::EraseChunk,
                    id,
                    &blank[..count],
                    start + offset as u64,
                    fault,
                )?;
                offset += count;
            }
            if index == 0 {
                fault.hit(Boundary::DuringErase, &detail)?;
            }
        }
        self.sync()?;
        fault.hit(Boundary::AfterEraseSync, &detail)
    }
}

fn write_erased(file: &File, path: &Path, mut offset: u64, end: u64) -> Result<()> {
    let blank = vec![0xff; 256 * 1024];
    while offset < end {
        let count = (end - offset).min(blank.len() as u64);
        file.write_all_at(&blank[..count as usize], offset)
            .map_err(|e| Error::io("initialize erased slots", path, e))?;
        offset += count;
    }
    Ok(())
}

fn classify(bytes: &[u8]) -> Slot {
    if bytes.iter().all(|byte| *byte == 0xff) {
        return Slot::Erased;
    }
    PageTag::read(bytes).map_or(Slot::Torn, Slot::Programmed)
}
