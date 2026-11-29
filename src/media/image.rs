use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::binary::{crc32c, Decode, Encode};
use crate::fsutil;
use crate::{
    Boundary, Checkpoint, Error, Geometry, MediaTransfer, PageAddress, Result, TransferKind,
};

use super::activity::{Activity, IoActivity};
use super::page::{PageTag, FOOT, FOOT_BYTES, OOB_BYTES};

const MAGIC: &[u8; 8] = b"FRIMAGE1";
const IMAGE_HEADER: usize = 128;

/// Upper bound on the bytes pulled by a single coalesced media read.
/// Bounding each transfer keeps the staging buffer bounded regardless of
/// how many mapped pages a logical span contains.
pub(crate) const MAX_READ_BATCH_BYTES: usize = 1024 * 1024;

pub struct Image {
    pub identity: [u8; 16],
    pub geometry: Geometry,
    file: File,
    path: PathBuf,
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
        let blank = vec![0xff; 256 * 1024];
        let mut remaining = slot_bytes(geometry) * geometry.slot_count();
        while remaining > 0 {
            let count = remaining.min(blank.len());
            file.write_all(&blank[..count])
                .map_err(|e| Error::io("initialize erased slots", path, e))?;
            remaining -= count;
        }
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
        let expected = IMAGE_HEADER as u64 + (slot_bytes(geometry) * geometry.slot_count()) as u64;
        if length != expected {
            return Err(Error::Corrupt(format!(
                "media length {length} differs from geometry ({expected})"
            )));
        }
        Ok(Self {
            identity,
            geometry,
            file,
            path: path.to_owned(),
            activity: Activity::default(),
        })
    }

    pub fn slot_offset(&self, ppa: PageAddress) -> Result<u64> {
        if !self.geometry.supports(ppa) {
            return Err(Error::Invalid(format!(
                "out of range physical address {ppa}"
            )));
        }
        let index =
            u64::from(ppa.block) * u64::from(self.geometry.pages_per_block) + u64::from(ppa.page);
        Ok(IMAGE_HEADER as u64 + index * slot_bytes(self.geometry) as u64)
    }

    pub fn payload_offset(&self, ppa: PageAddress) -> Result<u64> {
        Ok(self.slot_offset(ppa)? + OOB_BYTES as u64)
    }

    pub(crate) fn slot_bytes(&self) -> usize {
        slot_bytes(self.geometry)
    }

    /// Largest number of consecutive slots that fit inside one bounded
    /// coalesced transfer. Always at least one slot per geometry limits.
    pub(crate) fn max_slots_per_read(&self) -> usize {
        (MAX_READ_BATCH_BYTES / self.slot_bytes()).max(1)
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
        let mut bytes = vec![0; slot_bytes(self.geometry)];
        self.read_at(&mut bytes, self.slot_offset(ppa)?)?;
        Ok(classify(&bytes))
    }

    pub fn scan_block(&self, block: u32) -> Result<Vec<Slot>> {
        let page_bytes = slot_bytes(self.geometry);
        let start = self.slot_offset(PageAddress {
            block,
            page: 0,
            epoch: 0,
        })?;
        let per_chunk = (256 * 1024 / page_bytes).max(1);
        let mut result = Vec::with_capacity(self.geometry.pages_per_block as usize);
        let mut buffer = vec![0; page_bytes * per_chunk];
        while result.len() < self.geometry.pages_per_block as usize {
            let count = per_chunk.min(self.geometry.pages_per_block as usize - result.len());
            let slice = &mut buffer[..count * page_bytes];
            self.read_at(slice, start + (result.len() * page_bytes) as u64)?;
            result.extend(slice.chunks_exact(page_bytes).map(classify));
        }
        Ok(result)
    }

    /// Reads `count` physically consecutive slots starting at `first` into
    /// `buffer`, which must hold exactly `count * slot_bytes` bytes. The
    /// pages share one bounded media transfer instead of one transfer each;
    /// only pages inside the same block are considered consecutive.
    pub(crate) fn read_slots(
        &self,
        first: PageAddress,
        count: usize,
        buffer: &mut [u8],
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        if !self.geometry.supports(first)
            || first.page as usize + count > self.geometry.pages_per_block as usize
        {
            return Err(Error::Invalid(format!(
                "coalesced read of {count} slots runs out of block {first}"
            )));
        }
        let slot_bytes = self.slot_bytes();
        if buffer.len() != count * slot_bytes {
            return Err(Error::Invalid(
                "coalesced read buffer does not match the slot span".into(),
            ));
        }
        self.read_at(buffer, self.slot_offset(first)?)
    }

    /// Authenticates one raw slot against the mapping identity it must serve.
    /// Each mapped page keeps its own independent check even when the bytes
    /// arrived through a coalesced transfer.
    pub(crate) fn check_slot(
        &self,
        slot: &[u8],
        ppa: PageAddress,
        lba: u64,
        version: u64,
    ) -> Result<(PageTag, Vec<u8>)> {
        let tag = PageTag::read(slot).map_err(|e| Error::BadPage {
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

    pub fn read_page(
        &self,
        ppa: PageAddress,
        lba: u64,
        version: u64,
    ) -> Result<(PageTag, Vec<u8>)> {
        let mut slot = vec![0; slot_bytes(self.geometry)];
        self.read_at(&mut slot, self.slot_offset(ppa)?)?;
        self.check_slot(&slot, ppa, lba, version)
    }

    pub(crate) fn program(
        &self,
        ppa: PageAddress,
        tag: PageTag,
        data: &[u8],
        fault: &dyn Checkpoint,
    ) -> Result<()> {
        if data.len() != self.geometry.sector_bytes as usize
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
        let length = slot_bytes(self.geometry) * self.geometry.pages_per_block as usize;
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

pub(crate) fn slot_bytes(geometry: Geometry) -> usize {
    OOB_BYTES + geometry.sector_bytes as usize + FOOT_BYTES
}

fn classify(bytes: &[u8]) -> Slot {
    if bytes.iter().all(|byte| *byte == 0xff) {
        return Slot::Erased;
    }
    PageTag::read(bytes).map_or(Slot::Torn, Slot::Programmed)
}
