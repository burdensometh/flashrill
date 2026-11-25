use crate::binary::{crc32c, Decode, Encode};
use crate::{Error, Result};

pub(super) const OOB_BYTES: usize = 48;
pub(super) const FOOT_BYTES: usize = 8;
const MAGIC: &[u8; 8] = b"FRPAGE1\0";
pub(super) const FOOT: &[u8; 8] = b"FRDONE1\0";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageTag {
    pub lba: u64,
    pub logical_version: u64,
    pub erase_epoch: u64,
    pub program_id: u64,
    pub payload_crc: u32,
}

impl PageTag {
    pub fn new(
        lba: u64,
        logical_version: u64,
        erase_epoch: u64,
        program_id: u64,
        data: &[u8],
    ) -> Self {
        Self {
            lba,
            logical_version,
            erase_epoch,
            program_id,
            payload_crc: crc32c(data),
        }
    }

    pub(super) fn header(self) -> Vec<u8> {
        let mut out = Encode::default();
        out.bytes(MAGIC);
        out.u64(self.lba);
        out.u64(self.logical_version);
        out.u64(self.erase_epoch);
        out.u64(self.program_id);
        out.u32(self.payload_crc);
        let crc = crc32c(&out.0);
        out.u32(crc);
        out.0
    }

    pub(super) fn read(slot: &[u8]) -> Result<Self> {
        let header = &slot[..OOB_BYTES];
        let payload = &slot[OOB_BYTES..slot.len() - FOOT_BYTES];
        let footer = &slot[slot.len() - FOOT_BYTES..];
        if footer != FOOT {
            return Err(Error::Corrupt("missing page completion footer".into()));
        }
        let mut input = Decode::new(header, "page header");
        if input.bytes(8)? != MAGIC {
            return Err(input.invalid("invalid magic"));
        }
        let page = Self {
            lba: input.u64()?,
            logical_version: input.u64()?,
            erase_epoch: input.u64()?,
            program_id: input.u64()?,
            payload_crc: input.u32()?,
        };
        if input.u32()? != crc32c(&header[..OOB_BYTES - 4]) {
            return Err(input.invalid("invalid header CRC32C"));
        }
        if page.program_id == 0 || page.logical_version == 0 || page.payload_crc != crc32c(payload)
        {
            return Err(Error::Corrupt(
                "invalid page identity or payload CRC32C".into(),
            ));
        }
        Ok(page)
    }
}
