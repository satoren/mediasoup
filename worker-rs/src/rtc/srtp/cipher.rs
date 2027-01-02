use crate::rtc::srtp::SrtpCryptoSuite;
use aes::cipher::{BlockCipherEncrypt, InnerIvInit, KeyInit, StreamCipher};
use aes::{Aes128, Aes256};
use aes_gcm::aead::AeadInOut;
use aes_gcm::{Aes128Gcm, Aes256Gcm};
use ctr::{Ctr128BE, CtrCore};
use hmac::{Hmac, Mac};
use sha1::Sha1;

const AUTH_KEY_LEN: usize = 20;
/// It is the longest one.
pub(crate) const GCM_TAG_LEN: usize = 16;

/// First label of the key derivation, which are followed by those of the authentication key and
/// salt.
const RTP_LABEL: u8 = 0;
const RTCP_LABEL: u8 = 3;

/// The packet is not authentic, or it is too long to be encrypted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CipherError;

/// Session keys, ready to be used, for either RTP or RTCP.
pub(super) enum Cipher {
    /// AES-CM with HMAC-SHA1.
    Cm(Box<CmCipher>),
    /// AES-GCM.
    Gcm(Box<GcmCipher>),
}

impl Cipher {
    /// The lengths of the master key and salt must be those of the crypto suite.
    pub(super) fn new_rtp(suite: SrtpCryptoSuite, master_key: &[u8], master_salt: &[u8]) -> Self {
        let tag_len = match suite {
            SrtpCryptoSuite::AesCm128HmacSha132 => 4,
            _ => 10,
        };

        Self::new(suite, tag_len, RTP_LABEL, master_key, master_salt)
    }

    /// The lengths of the master key and salt must be those of the crypto suite.
    pub(super) fn new_rtcp(suite: SrtpCryptoSuite, master_key: &[u8], master_salt: &[u8]) -> Self {
        // The shorter tag is just for RTP. See RFC 5764 section 4.1.2.
        Self::new(suite, 10, RTCP_LABEL, master_key, master_salt)
    }

    fn new(
        suite: SrtpCryptoSuite,
        cm_tag_len: usize,
        label: u8,
        master_key: &[u8],
        master_salt: &[u8],
    ) -> Self {
        let new_gcm = |aead| {
            Self::Gcm(Box::new(GcmCipher {
                aead,
                salt: derive_key(master_key, master_salt, label + 2),
            }))
        };

        match suite {
            SrtpCryptoSuite::AesCm128HmacSha180 | SrtpCryptoSuite::AesCm128HmacSha132 => {
                let auth_key = derive_key::<AUTH_KEY_LEN>(master_key, master_salt, label + 1);
                let mut salt = [0; 16];

                salt[..14].copy_from_slice(&derive_key::<14>(master_key, master_salt, label + 2));

                Self::Cm(Box::new(CmCipher {
                    aes: Aes128::new(&derive_key::<16>(master_key, master_salt, label).into()),
                    salt,
                    mac: Hmac::new_from_slice(&auth_key).expect("HMAC accepts keys of any length"),
                    tag_len: cm_tag_len,
                }))
            }
            SrtpCryptoSuite::AeadAes128Gcm => new_gcm(Aead::Aes128(Aes128Gcm::new(
                &derive_key::<16>(master_key, master_salt, label).into(),
            ))),
            SrtpCryptoSuite::AeadAes256Gcm => new_gcm(Aead::Aes256(Aes256Gcm::new(
                &derive_key::<32>(master_key, master_salt, label).into(),
            ))),
        }
    }

    pub(super) fn tag_len(&self) -> usize {
        match self {
            Self::Cm(cipher) => cipher.tag_len,
            Self::Gcm(_) => GCM_TAG_LEN,
        }
    }
}

pub(super) struct CmCipher {
    aes: Aes128,
    salt: [u8; 16],
    /// Already keyed, so just cloned for every packet.
    mac: Hmac<Sha1>,
    tag_len: usize,
}

impl CmCipher {
    /// Encrypts or decrypts.
    pub(super) fn apply_keystream(&self, ssrc: u32, index: u64, data: &mut [u8]) {
        let mut iv = [0; 16];

        iv[4..8].copy_from_slice(&ssrc.to_be_bytes());
        iv[8..].copy_from_slice(&(index << 16).to_be_bytes());
        xor(&mut iv, &self.salt);

        let core = CtrCore::inner_iv_init(&self.aes, &iv.into());

        Ctr128BE::<&Aes128>::from_core(core).apply_keystream(data);
    }

    pub(super) fn sign(&self, data: &[&[u8]], tag: &mut [u8]) {
        let digest = self.compute_mac(data).finalize().into_bytes();

        tag.copy_from_slice(&digest[..self.tag_len]);
    }

    pub(super) fn verify(&self, data: &[&[u8]], tag: &[u8]) -> Result<(), CipherError> {
        self.compute_mac(data)
            .verify_truncated_left(tag)
            .map_err(|_| CipherError)
    }

    fn compute_mac(&self, data: &[&[u8]]) -> Hmac<Sha1> {
        let mut mac = self.mac.clone();

        for chunk in data {
            mac.update(chunk);
        }

        mac
    }
}

enum Aead {
    Aes128(Aes128Gcm),
    Aes256(Aes256Gcm),
}

pub(super) struct GcmCipher {
    aead: Aead,
    salt: [u8; 12],
}

impl GcmCipher {
    /// `tag` must have 16 bytes.
    pub(super) fn encrypt(
        &self,
        ssrc: u32,
        index: u64,
        aad: &[u8],
        data: &mut [u8],
        tag: &mut [u8],
    ) -> Result<(), CipherError> {
        let nonce = &self.nonce(ssrc, index).into();
        let computed = match &self.aead {
            Aead::Aes128(aead) => aead.encrypt_inout_detached(nonce, aad, data.into()),
            Aead::Aes256(aead) => aead.encrypt_inout_detached(nonce, aad, data.into()),
        }
        .map_err(|_| CipherError)?;

        tag.copy_from_slice(&computed);

        Ok(())
    }

    /// `tag` must have 16 bytes.
    pub(super) fn decrypt(
        &self,
        ssrc: u32,
        index: u64,
        aad: &[u8],
        data: &mut [u8],
        tag: &[u8],
    ) -> Result<(), CipherError> {
        let nonce = &self.nonce(ssrc, index).into();
        let tag = tag.try_into().map_err(|_| CipherError)?;

        match &self.aead {
            Aead::Aes128(aead) => aead.decrypt_inout_detached(nonce, aad, data.into(), tag),
            Aead::Aes256(aead) => aead.decrypt_inout_detached(nonce, aad, data.into(), tag),
        }
        .map_err(|_| CipherError)
    }

    fn nonce(&self, ssrc: u32, index: u64) -> [u8; 12] {
        let mut nonce = [0; 12];

        nonce[2..6].copy_from_slice(&ssrc.to_be_bytes());
        // The index has 48 bits.
        nonce[6..].copy_from_slice(&index.to_be_bytes()[2..]);
        xor(&mut nonce, &self.salt);

        nonce
    }
}

/// AES-CM key derivation of RFC 3711 section 4.3, with a key derivation rate of 0.
fn derive_key<const N: usize>(master_key: &[u8], master_salt: &[u8], label: u8) -> [u8; N] {
    let mut iv = [0; 16];

    // NOTE: The salt of AES-GCM has 12 bytes instead of 14, so it is padded with zeros.
    iv[..master_salt.len()].copy_from_slice(master_salt);
    iv[7] ^= label;

    match master_key.len() {
        32 => generate_keystream(
            &Aes256::new_from_slice(master_key).expect("valid length"),
            iv,
        ),
        _ => generate_keystream(
            &Aes128::new_from_slice(master_key).expect("valid length"),
            iv,
        ),
    }
}

fn generate_keystream<C, const N: usize>(aes: &C, iv: [u8; 16]) -> [u8; N]
where
    C: BlockCipherEncrypt<BlockSize = aes::cipher::consts::U16>,
{
    let mut keystream = [0; N];

    Ctr128BE::from_core(CtrCore::inner_iv_init(aes, &iv.into())).apply_keystream(&mut keystream);

    keystream
}

fn xor(data: &mut [u8], mask: &[u8]) {
    for (byte, mask) in data.iter_mut().zip(mask) {
        *byte ^= mask;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::srtp::session::tests::hex;

    /// RFC 3711 section B.3.
    #[test]
    fn key_derivation() {
        let master_key = hex("E1F97A0D3E018BE0D64FA32C06DE4139");
        let master_salt = hex("0EC675AD498AFEEBB6960B3AABE6");

        assert_eq!(
            derive_key::<16>(&master_key, &master_salt, 0)[..],
            hex("C61E7A93744F39EE10734AFE3FF7A087")
        );
        assert_eq!(
            derive_key::<14>(&master_key, &master_salt, 2)[..],
            hex("30CBBC08863D8C85D49DB34A9AE1")
        );
        assert_eq!(
            derive_key::<94>(&master_key, &master_salt, 1)[..],
            hex(concat!(
                "CEBE321F6FF7716B6FD4AB49AF256A156D38BAA48F0A0ACF3C34E2359E6CDBCEE049646C43D9327A",
                "D175578EF72270986371C10C9A369AC2F94A8C5FBCDDDC256D6E919A48B610EF17C2041E47403576",
                "6B68642C59BBFC2F34DB60DBDFB2"
            ))
        );
    }

    /// RFC 3711 section B.2.
    #[test]
    fn aes_cm_keystream() {
        let iv = hex("F0F1F2F3F4F5F6F7F8F9FAFBFCFD0000");
        let aes = Aes128::new_from_slice(&hex("2B7E151628AED2A6ABF7158809CF4F3C")).unwrap();

        assert_eq!(
            generate_keystream::<_, 48>(&aes, iv.try_into().unwrap())[..],
            hex(concat!(
                "E03EAD0935C95E80E166B16DD92B4EB4",
                "D23513162B02D0F72A43A2FE4A5F97AB",
                "41E95B3BB0A2E8DD477901E4FCA894C0"
            ))
        );
    }

    /// RFC 7714 sections 16.1.1, 16.2.1 and 17.1.
    #[test]
    fn aes_gcm() {
        const SALT: [u8; 12] = *b"Quid pro quo";
        const RTP_HEADER: &str = "8040F17B8041F8D35501A0B2";
        const RTP_PAYLOAD: &[u8; 38] = b"Gallia est omnis divisa in partes tres";

        let key: [u8; 32] = std::array::from_fn(|i| i as u8);
        let aes128 = || Aead::Aes128(Aes128Gcm::new_from_slice(&key[..16]).unwrap());
        let aes256 = Aead::Aes256(Aes256Gcm::new_from_slice(&key).unwrap());

        for (aead, ssrc, index, aad, payload, expected) in [
            (
                aes128(),
                0x5501_A0B2,
                0xF17B,
                hex(RTP_HEADER),
                RTP_PAYLOAD.to_vec(),
                concat!(
                    "F24DE3A3FB34DE6CACBA861C9D7E4BCABE633BD50D294E6F42A5F47A51C7D19B36DE3ADF8833",
                    "899D7F27BEB16A9152CF765EE4390CCE"
                ),
            ),
            (
                aes256,
                0x5501_A0B2,
                0xF17B,
                hex(RTP_HEADER),
                RTP_PAYLOAD.to_vec(),
                concat!(
                    "32B1DE78A822FE12EF9F78FA332E33AAB18012389A58E2F3B50B2A0276FFAE0F1BA63799B87B",
                    "7AA3DB36DFFFD6B0F9BB7878D7A76C13"
                ),
            ),
            (
                aes128(),
                0x4D61_7273,
                0x5D4,
                hex("81C8000D4D617273800005D4"),
                hex(concat!(
                    "4E5450314E545032525450200000042A0000E9304C756E61",
                    "DEADBEEFDEADBEEFDEADBEEFDEADBEEFDEADBEEF"
                )),
                concat!(
                    "63E94885DCDAB67CA727D7662F6B7E997FF5C0F76C06F32DC676A5F1730D6FDA4CE09B468630",
                    "3DED0BB9275BC84AA45896CF4D2FC5ABF87245D9EADE"
                ),
            ),
        ] {
            let cipher = GcmCipher { aead, salt: SALT };
            let mut data = payload.clone();
            let mut tag = [0; GCM_TAG_LEN];

            cipher
                .encrypt(ssrc, index, &aad, &mut data, &mut tag)
                .unwrap();
            assert_eq!([&data[..], &tag].concat(), hex(expected));

            cipher.decrypt(ssrc, index, &aad, &mut data, &tag).unwrap();
            assert_eq!(data, payload);

            tag[0] ^= 1;
            assert_eq!(
                cipher.decrypt(ssrc, index, &aad, &mut data, &tag),
                Err(CipherError)
            );
        }
    }
}
