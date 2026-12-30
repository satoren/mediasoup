//! Random generation, checksums and HMAC.

use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;

/// Reflected generator polynomials.
const CRC32_POLYNOMIAL: u32 = 0xEDB8_8320;
const CRC32C_POLYNOMIAL: u32 = 0x82F6_3B78;

const CRC_SLICES: usize = 8;

type CrcTables = [[u32; 256]; CRC_SLICES];

static CRC32_TABLES: CrcTables = generate_crc_tables(CRC32_POLYNOMIAL);
static CRC32C_TABLES: CrcTables = generate_crc_tables(CRC32C_POLYNOMIAL);

const fn generate_crc_tables(polynomial: u32) -> CrcTables {
    let mut tables = [[0; 256]; CRC_SLICES];
    let mut i = 0;

    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;

        while bit < 8 {
            crc = (crc >> 1) ^ (polynomial & (crc & 1).wrapping_neg());
            bit += 1;
        }

        tables[0][i] = crc;
        i += 1;
    }

    i = 0;

    while i < 256 {
        let mut slice = 1;

        while slice < CRC_SLICES {
            let previous = tables[slice - 1][i];

            tables[slice][i] = tables[0][(previous & 0xFF) as usize] ^ (previous >> 8);
            slice += 1;
        }

        i += 1;
    }

    tables
}

/// Computes 8 bytes at a time.
fn compute_crc(tables: &CrcTables, data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    let (chunks, remainder) = data.as_chunks::<CRC_SLICES>();

    for chunk in chunks {
        let folded = (u64::from_le_bytes(*chunk) ^ u64::from(crc)).to_le_bytes();

        crc = folded
            .iter()
            .zip(tables.iter().rev())
            .fold(0, |crc, (byte, table)| crc ^ table[usize::from(*byte)]);
    }

    for byte in remainder {
        crc = (crc >> 8) ^ tables[0][((crc ^ u32::from(*byte)) & 0xFF) as usize];
    }

    !crc
}

/// CRC-32 (IEEE 802.3), used by the STUN FINGERPRINT attribute.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    compute_crc(&CRC32_TABLES, data)
}

/// CRC-32C (Castagnoli) with its bytes swapped as in RFC 9260 Appendix A, so it must be written in
/// big endian into SCTP packets.
pub(crate) fn crc32c(data: &[u8]) -> u32 {
    compute_crc(&CRC32C_TABLES, data).swap_bytes()
}

pub(crate) fn hmac_sha1(key: &[u8], data: &[&[u8]]) -> [u8; 20] {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC accepts keys of any length");

    for chunk in data {
        mac.update(chunk);
    }

    mac.finalize().into_bytes().into()
}

/// # Panics
/// If the operating system fails to provide random data.
pub(crate) fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];

    getrandom::fill(&mut bytes).expect("failed to get random data");

    bytes
}

/// # Panics
/// If the operating system fails to provide random data.
pub(crate) fn random_u32() -> u32 {
    getrandom::u32().expect("failed to get random data")
}

/// Random string made of digits and lower case letters.
pub(crate) fn random_string(len: usize) -> String {
    const CHARS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

    (0..len)
        .map(|_| char::from(CHARS[random_index(CHARS.len() as u32) as usize]))
        .collect()
}

/// Returns a cryptographically secure random number in the `0..len` range.
///
/// # Panics
/// If `len` is 0 or if the operating system fails to provide random data.
pub(crate) fn random_index(len: u32) -> u32 {
    assert!(
        len > 0,
        "cannot choose a random index out of an empty range"
    );

    // Discard the values in the incomplete last block so that the result is not biased.
    let limit = u32::MAX - u32::MAX % len;

    loop {
        let value = getrandom::u32().expect("failed to get random data");

        if value < limit {
            return value % len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_values() {
        assert_eq!(crc32(&[]), 0);
        assert_eq!(crc32(&[0]), 0xD202_EF8D);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn crc32c_values() {
        let incrementing: Vec<u8> = (0..32).collect();

        assert_eq!(crc32c(&[]), 0);
        assert_eq!(crc32c(&[0]), 0x5153_7D52);
        assert_eq!(crc32c(&[0; 32]), 0xAA36_918A);
        assert_eq!(crc32c(&[0xFF; 32]), 0x43AB_A862);
        assert_eq!(crc32c(&incrementing), 0x4E79_DD46);
    }

    #[test]
    fn hmac_sha1_of_rfc_2202() {
        assert_eq!(
            hmac_sha1(b"Jefe", &[b"what do ya want ", b"for nothing?"]),
            [
                0xEF, 0xFC, 0xDF, 0x6A, 0xE5, 0xEB, 0x2F, 0xA2, 0xD2, 0x74, 0x16, 0xD5, 0xF1, 0x84,
                0xDF, 0x9C, 0x25, 0x9A, 0x7C, 0x79
            ]
        );
    }

    #[test]
    fn random_strings() {
        let string = random_string(32);

        assert_eq!(string.len(), 32);
        assert!(string
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte.is_ascii_lowercase()));
        assert_ne!(string, random_string(32));
        assert_ne!(random_bytes::<16>(), random_bytes::<16>());
    }

    #[test]
    fn random_index_covers_the_whole_range() {
        let mut seen = [false; 5];

        for _ in 0..1000 {
            seen[random_index(5) as usize] = true;
        }

        assert_eq!(seen, [true; 5]);
        assert_eq!(random_index(1), 0);
        assert!(random_index(u32::MAX) < u32::MAX);
    }
}
