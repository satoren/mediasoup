//! Base64 decoding.

use crate::error::{ms_new_type_error, Result};

const MS_CLASS: &str = "Utils::String";

/// Decodes in the same permissive way as the C++ worker: characters out of the alphabet, such as
/// line breaks, are ignored, and so are the bits beyond the last byte.
pub(crate) fn decode(encoded: &str) -> Result<Vec<u8>> {
    let error = || ms_new_type_error!("Base64Decode", "invalid data");
    let symbols: Vec<_> = encoded
        .bytes()
        .filter(|byte| matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'='))
        .collect();
    let (blocks, rest) = symbols.as_chunks::<4>();

    if blocks.is_empty() || !rest.is_empty() {
        return Err(error());
    }

    let mut decoded = Vec::with_capacity(blocks.len() * 3);

    for block in blocks {
        let bits = block
            .iter()
            .fold(0, |bits, symbol| (bits << 6) | value(*symbol));
        let padding = block.iter().filter(|symbol| **symbol == b'=').count();

        if padding > 2 {
            return Err(error());
        }

        decoded.extend_from_slice(&bits.to_be_bytes()[1..4 - padding]);

        // Whatever follows the padding is ignored.
        if padding > 0 {
            break;
        }
    }

    Ok(decoded)
}

fn value(symbol: u8) -> u32 {
    u32::from(match symbol {
        b'A'..=b'Z' => symbol - b'A',
        b'a'..=b'z' => symbol - b'a' + 26,
        b'0'..=b'9' => symbol - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        // Padding.
        _ => 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorKind;
    use base64ct::{Base64, Encoding};

    #[test]
    fn valid_data() {
        for (encoded, decoded) in [
            ("YWJjZA==", "abcd".as_bytes()),
            ("ScOxYWtp", "Iñaki".as_bytes()),
            ("+/+/", &[0xFB, 0xFF, 0xBF]),
            // Out of the alphabet, not canonical and with data after the padding.
            (" YW-Jj\r\nZA==\n", b"abcd"),
            ("YWJjZF==", b"abcd"),
            ("YWI=YWI=", b"ab"),
        ] {
            assert_eq!(decode(encoded).unwrap(), decoded, "{encoded}");
        }

        let encoded = "1WfmbWJXSlhTbGhUYkdoVVlrZG9WVmxyWkc5Vw==";
        let decoded = decode(encoded).unwrap();

        assert_eq!(decoded.len(), 28);
        assert_eq!(Base64::encode_string(&decoded), encoded);

        let data: Vec<_> = (0..=255).collect();

        for len in 1..data.len() {
            assert_eq!(
                decode(&Base64::encode_string(&data[..len])).unwrap(),
                data[..len]
            );
        }
    }

    #[test]
    fn invalid_data() {
        for encoded in ["", "\n", "YWJ", "YWJjZ", "A===", "===="] {
            assert_eq!(
                decode(encoded).unwrap_err().kind(),
                ErrorKind::Type,
                "{encoded}"
            );
        }
    }
}
