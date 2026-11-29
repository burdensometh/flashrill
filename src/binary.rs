use crate::{Error, Result};

const CRC_POLY: u32 = 0x82f6_3b78;
const CRC_TABLE: [u32; 256] = make_crc_table();

const fn make_crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut number = 0;
    while number < 256 {
        let mut checksum = number as u32;
        let mut shift = 0;
        while shift < 8 {
            let bit = checksum & 1;
            checksum = (checksum >> 1) ^ (CRC_POLY * bit);
            shift += 1;
        }
        table[number] = checksum;
        number += 1;
    }
    table
}

pub(crate) struct Checksum(u32);

impl Default for Checksum {
    fn default() -> Self {
        Self(u32::MAX)
    }
}

impl Checksum {
    pub fn update(&mut self, data: &[u8]) {
        let mut value = self.0;
        for byte in data {
            value = CRC_TABLE[((value as u8) ^ byte) as usize] ^ (value >> 8);
        }
        self.0 = value;
    }

    pub fn update_zeros(&mut self, mut count: usize) {
        let mut value = self.0;
        while count > 0 {
            value = CRC_TABLE[value as u8 as usize] ^ (value >> 8);
            count -= 1;
        }
        self.0 = value;
    }

    pub fn finish(self) -> u32 {
        !self.0
    }
}

pub fn crc32c(data: &[u8]) -> u32 {
    let mut value = Checksum::default();
    value.update(data);
    value.finish()
}

/// Checksum of `count` zero bytes without materializing them.
pub fn crc32c_zeros(count: usize) -> u32 {
    let mut value = Checksum::default();
    value.update_zeros(count);
    value.finish()
}

#[derive(Default)]
pub(crate) struct Encode(pub Vec<u8>);

impl Encode {
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    pub fn u8(&mut self, number: u8) {
        self.0.push(number);
    }

    pub fn u32(&mut self, number: u32) {
        self.bytes(&number.to_le_bytes());
    }

    pub fn u64(&mut self, number: u64) {
        self.bytes(&number.to_le_bytes());
    }

    pub fn count(&mut self, count: usize) -> Result<()> {
        self.u32(
            u32::try_from(count).map_err(|_| Error::Invalid("record count exceeds v1".into()))?,
        );
        Ok(())
    }
}

pub(crate) struct Decode<'a> {
    data: &'a [u8],
    offset: usize,
    what: &'static str,
}

impl<'a> Decode<'a> {
    pub fn new(data: &'a [u8], what: &'static str) -> Self {
        Self {
            data,
            offset: 0,
            what,
        }
    }

    pub fn invalid(&self, message: impl std::fmt::Display) -> Error {
        Error::Corrupt(format!("{} byte {}: {message}", self.what, self.offset))
    }

    pub fn bytes(&mut self, size: usize) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(size)
            .ok_or_else(|| self.invalid("offset overflow"))?;
        let result = self
            .data
            .get(self.offset..end)
            .ok_or_else(|| self.invalid("short field"))?;
        self.offset = end;
        Ok(result)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }

    pub fn count(&mut self, maximum: usize, minimum_entry_bytes: usize) -> Result<usize> {
        let count = self.u32()? as usize;
        if count > maximum || count > (self.data.len() - self.offset) / minimum_entry_bytes {
            return Err(self.invalid("collection length out of bounds"));
        }
        Ok(count)
    }

    pub fn finish(self) -> Result<()> {
        if self.offset != self.data.len() {
            return Err(self.invalid("excess bytes"));
        }
        Ok(())
    }

    /// Bytes left after the fields consumed so far, for optional trailing fields.
    pub fn remaining(&self) -> usize {
        self.data.len() - self.offset
    }
}
