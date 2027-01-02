//! Big endian reads and writes, and padding.
//!
//! They panic if out of bounds, so lengths coming from the network must be validated before.

macro_rules! define_getter {
    ($name:ident, $type:ty) => {
        pub(crate) fn $name(data: &[u8], offset: usize) -> $type {
            let mut bytes = [0; size_of::<$type>()];

            bytes.copy_from_slice(&data[offset..offset + size_of::<$type>()]);

            <$type>::from_be_bytes(bytes)
        }
    };
}

macro_rules! define_setter {
    ($name:ident, $type:ty) => {
        pub(crate) fn $name(data: &mut [u8], offset: usize, value: $type) {
            data[offset..offset + size_of::<$type>()].copy_from_slice(&value.to_be_bytes());
        }
    };
}

define_getter!(get_u16, u16);
define_getter!(get_u32, u32);
define_getter!(get_u64, u64);
define_setter!(set_u16, u16);
define_setter!(set_u32, u32);
#[cfg(test)]
define_setter!(set_u64, u64);

pub(crate) fn get_u24(data: &[u8], offset: usize) -> u32 {
    let bytes = &data[offset..offset + 3];

    u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
}

pub(crate) fn set_u24(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 3].copy_from_slice(&value.to_be_bytes()[1..]);
}

pub(crate) fn get_i24(data: &[u8], offset: usize) -> i32 {
    // Shift right and back so that the sign is extended.
    ((get_u24(data, offset) << 8) as i32) >> 8
}

#[cfg(test)]
pub(crate) fn set_i24(data: &mut [u8], offset: usize, value: i32) {
    set_u24(data, offset, value as u32);
}

pub(crate) const fn is_padded_to_4_bytes(len: usize) -> bool {
    len.is_multiple_of(4)
}

pub(crate) const fn pad_to_4_bytes(len: usize) -> usize {
    len.next_multiple_of(4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_big_endian() {
        let mut data = [0; 10];

        set_u16(&mut data, 1, 0x1234);
        assert_eq!(data[..4], [0, 0x12, 0x34, 0]);
        assert_eq!(get_u16(&data, 1), 0x1234);

        set_u24(&mut data, 1, 0xFF12_3456);
        assert_eq!(data[..5], [0, 0x12, 0x34, 0x56, 0]);
        assert_eq!(get_u24(&data, 1), 0x12_3456);

        set_u32(&mut data, 1, 0x1234_5678);
        assert_eq!(get_u32(&data, 1), 0x1234_5678);

        set_u64(&mut data, 1, 0x1234_5678_9ABC_DEF0);
        assert_eq!(get_u64(&data, 1), 0x1234_5678_9ABC_DEF0);
        assert_eq!(data[8], 0xF0);
    }

    #[test]
    fn signed_24_bits() {
        let mut data = [0; 3];

        for value in [0, 1, -1, 8_388_607, -8_388_608, 8_388_600, -8_388_600] {
            set_i24(&mut data, 0, value);
            assert_eq!(get_i24(&data, 0), value);
        }

        assert_eq!(get_i24(&[0xFF, 0xFF, 0xFE], 0), -2);
    }

    #[test]
    fn padding() {
        assert!(is_padded_to_4_bytes(0));
        assert!(!is_padded_to_4_bytes(5));
        assert_eq!([0, 1, 4, 5, 251].map(pad_to_4_bytes), [0, 4, 4, 8, 252]);
    }
}
