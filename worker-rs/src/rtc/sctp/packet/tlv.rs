//! Type-length-value structure shared by chunks, parameters and error causes.
//!
//! The first two bytes are the type (and the flags in chunks), and the next two ones the length.
//! It includes this header but not the padding that makes the total length multiple of 4.

use crate::logger::ms_warn_tag;
use crate::utils::bytes::{get_u16, pad_to_4_bytes, set_u16};

const MS_CLASS: &str = "RTC::SCTP::TLV";

pub(super) const HEADER_LEN: usize = 4;

#[derive(Debug, Clone, Copy)]
pub(super) struct Tlv<'a> {
    /// The whole item, with header and padding.
    pub(super) data: &'a [u8],
    /// Without padding.
    pub(super) value: &'a [u8],
}

impl<'a> Tlv<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        if data.len() < HEADER_LEN {
            ms_warn_tag!(Sctp, "IsTLV", "no space for header [len:{}]", data.len());

            return None;
        }

        let len = usize::from(get_u16(data, 2));

        if len < HEADER_LEN {
            ms_warn_tag!(Sctp, "IsTLV", "wrong length field [value:{len}]");

            return None;
        }

        let padded_len = pad_to_4_bytes(len);

        if data.len() < padded_len {
            ms_warn_tag!(
                Sctp,
                "IsTLV",
                "no space for announced length [paddedLen:{padded_len}, len:{}]",
                data.len()
            );

            return None;
        }

        Some(Self {
            data: &data[..padded_len],
            value: &data[HEADER_LEN..len],
        })
    }

    pub(super) fn item_type(&self) -> u16 {
        get_u16(self.data, 0)
    }

    /// Value including the padding, as items inside of it may need it.
    pub(super) fn padded_value(&self) -> &'a [u8] {
        &self.data[HEADER_LEN..]
    }
}

/// Parses consecutive items. All of them must be valid.
pub(super) fn parse_all<'a, T>(
    mut data: &'a [u8],
    parse_item: impl Fn(Tlv<'a>) -> Option<T>,
) -> Option<Vec<T>> {
    let mut items = Vec::new();

    while !data.is_empty() {
        let tlv = Tlv::parse(data)?;

        items.push(parse_item(tlv)?);
        data = &data[tlv.data.len()..];
    }

    Some(items)
}

/// Writes an item. The given function writes its value and returns how many of the bytes that it
/// wrote are padding of the last nested item. Same for the value returned by this function.
pub(super) fn write(
    out: &mut Vec<u8>,
    item_type: u16,
    write_value: impl FnOnce(&mut Vec<u8>) -> usize,
) -> usize {
    let start = out.len();

    out.extend(item_type.to_be_bytes());
    out.extend([0; 2]);

    let nested_padding = write_value(out);
    let len = out.len() - start - nested_padding;
    let padded_len = pad_to_4_bytes(len);

    // NOTE: Items too long for this field do not fit in a packet, so they are later discarded.
    set_u16(out, start + 2, len as u16);
    out.resize(start + padded_len, 0);

    padded_len - len
}

/// Writes an item with the given value.
pub(super) fn write_bytes(out: &mut Vec<u8>, item_type: u16, value: &[u8]) -> usize {
    write(out, item_type, |out| {
        out.extend(value);

        0
    })
}

/// Writes consecutive items and returns the padding of the last one.
pub(super) fn write_all<T>(
    out: &mut Vec<u8>,
    items: &[T],
    write_item: impl Fn(&T, &mut Vec<u8>) -> usize,
) -> usize {
    items
        .iter()
        .fold(0, |_previous_padding, item| write_item(item, out))
}
