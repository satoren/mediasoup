//! Reading and writing of fields that are not aligned to bytes.

/// Reads from the most significant bit of the first byte.
#[derive(Debug, Clone)]
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    pub(crate) fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Number of bits already read.
    pub(crate) fn offset(&self) -> usize {
        self.offset
    }

    pub(crate) fn left_bits(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.offset)
    }

    /// Once the data is over it returns `false`, so check [`Self::left_bits()`] before.
    pub(crate) fn bit(&mut self) -> bool {
        if self.left_bits() == 0 {
            return false;
        }

        let bit = bit_at(self.data, self.offset);

        self.offset += 1;

        bit
    }

    /// Same as [`Self::bit()`] for up to 32 bits.
    pub(crate) fn bits(&mut self, count: usize) -> u32 {
        (0..count).fold(0, |bits, _| (bits << 1) | u32::from(self.bit()))
    }

    pub(crate) fn skip_bits(&mut self, count: usize) {
        self.offset += count;
    }

    /// Reads a non-symmetric unsigned integer lower than `n`, as defined in the AV1 specification.
    /// `None` if there are not enough bits.
    pub(crate) fn non_symmetric(&mut self, n: u32) -> Option<u32> {
        let w = u32::BITS - n.leading_zeros();
        let short_len = w.checked_sub(1)? as usize;

        if self.left_bits() < short_len {
            return None;
        }

        let value = u64::from(self.bits(short_len));
        let m = (1u64 << w) - u64::from(n);

        if value < m {
            return Some(value as u32);
        }

        if self.left_bits() < 1 {
            return None;
        }

        Some(((value << 1) - m + u64::from(self.bit())) as u32)
    }
}

/// Writes from the most significant bit of the first byte. Bits are only set, never cleared, so the
/// buffer must be zeroed. It panics if the buffer is exceeded.
#[derive(Debug)]
pub(crate) struct BitWriter<'a> {
    data: &'a mut [u8],
    offset: usize,
}

impl<'a> BitWriter<'a> {
    pub(crate) fn new(data: &'a mut [u8]) -> Self {
        Self { data, offset: 0 }
    }

    /// Number of bits already written.
    pub(crate) fn offset(&self) -> usize {
        self.offset
    }

    pub(crate) fn put_bit(&mut self, bit: bool) {
        self.data[self.offset / 8] |= u8::from(bit) << (7 - self.offset % 8);
        self.offset += 1;
    }

    /// Writes the `count` less significant bits.
    pub(crate) fn put_bits(&mut self, count: usize, bits: u32) {
        for index in (0..count).rev() {
            self.put_bit((bits >> index) & 1 != 0);
        }
    }

    /// Copies the bits of `src` in the given range, which may be empty.
    pub(crate) fn put_bit_range(&mut self, src: &[u8], range: std::ops::Range<usize>) {
        for offset in range {
            self.put_bit(bit_at(src, offset));
        }
    }
}

fn bit_at(data: &[u8], offset: usize) -> bool {
    (data[offset / 8] >> (7 - offset % 8)) & 1 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_are_read_across_bytes() {
        let mut reader = BitReader::new(&[0xA5, 0x3C]);

        assert!(reader.bit());
        assert_eq!(reader.bits(3), 0b010);
        assert_eq!(reader.bits(8), 0b0101_0011);
        assert_eq!((reader.offset(), reader.left_bits()), (12, 4));
        assert_eq!(reader.bits(4), 0b1100);
        // Nothing else to read.
        assert_eq!(reader.bits(8), 0);
        assert_eq!((reader.offset(), reader.left_bits()), (16, 0));

        reader.skip_bits(5);
        assert_eq!(reader.left_bits(), 0);
    }

    #[test]
    fn non_symmetric_integers() {
        let mut reader = BitReader::new(&[0b0101_1000]);

        assert_eq!(reader.non_symmetric(3), Some(0));
        assert_eq!(reader.offset(), 1);
        assert_eq!(reader.non_symmetric(3), Some(1));
        assert_eq!(reader.offset(), 3);
        assert_eq!(reader.non_symmetric(3), Some(2));
        assert_eq!(reader.offset(), 5);

        reader.skip_bits(3);
        assert_eq!(reader.non_symmetric(3), None);
        // A single possible value takes no bits.
        assert_eq!(reader.non_symmetric(1), Some(0));
        assert_eq!(
            BitReader::new(&[0xFF; 4]).non_symmetric(u32::MAX),
            Some(u32::MAX - 1)
        );
    }

    #[test]
    fn bits_are_written_across_bytes() {
        let mut buffer = [0; 3];
        let mut writer = BitWriter::new(&mut buffer);

        writer.put_bits(4, 0b1010);
        writer.put_bits(8, 0b0101_0011);
        writer.put_bit_range(&[0xA5, 0x3C], 4..12);
        writer.put_bit_range(&[], 0..0);
        writer.put_bit(true);

        assert_eq!(writer.offset(), 21);
        assert_eq!(buffer, [0xA5, 0x35, 0b0011_1000]);
    }
}
