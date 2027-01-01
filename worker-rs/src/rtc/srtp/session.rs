use crate::error::{ms_new_type_error, Result};
use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::srtp::cipher::Cipher;
use crate::rtc::srtp::replay_window::{ReplayCheck, ReplayWindow};
use crate::rtc::srtp::SrtpCryptoSuite;
use crate::utils::bytes::{get_u16, get_u32, set_u32};
use std::collections::{HashMap, VecDeque};

const MS_CLASS: &str = "RTC::SRTP::SrtpSession";

const RTP_FIXED_HEADER_LEN: usize = 12;
const RTCP_HEADER_LEN: usize = 8;
/// Flag telling that the RTCP packet is encrypted, followed by its index.
const RTCP_TRAILER_LEN: usize = 4;
const RTCP_ENCRYPTED_FLAG: u32 = 1 << 31;
const RTCP_MAX_INDEX: u32 = RTCP_ENCRYPTED_FLAG - 1;
/// Half of the sequence numbers space.
const SEQ_MEDIAN: i32 = 1 << 15;

/// Number of SSRCs whose state is kept although only RTCP packets were received from them. Nothing else
/// tells when they are over, and the remote side can use as many as it wants.
const MAX_RTCP_ONLY_SSRCS: usize = 1024;

type Reason = &'static str;

const NOT_AUTHENTIC: Reason = "authentication failure";
const PACKET_TOO_SHORT: Reason = "packet too short";

/// State of a SSRC.
#[derive(Default)]
struct Stream {
    /// 1024 packets. Its indexes are the rollover counter followed by the sequence number.
    rtp_window: ReplayWindow<16>,
    /// 128 packets. Just used when receiving.
    rtcp_window: ReplayWindow<2>,
    /// Index of the last RTCP packet sent.
    rtcp_index: u32,
}

/// Encrypts or decrypts the packets of any SSRC sent in one direction, as in RFC 3711 and
/// RFC 7714. It behaves as libsrtp does.
///
/// A session must be used to either send or receive.
pub(crate) struct SrtpSession {
    crypto_suite: SrtpCryptoSuite,
    rtp_cipher: Cipher,
    rtcp_cipher: Cipher,
    streams: HashMap<u32, Stream>,
    /// Those of the streams whose first received packet was a RTCP one, from the oldest to the newest.
    rtcp_ssrcs: VecDeque<u32>,
}

impl SrtpSession {
    /// `key` is the master key followed by the master salt.
    pub(crate) fn new(crypto_suite: SrtpCryptoSuite, key: &[u8]) -> Result<Self> {
        let (key_len, salt_len) = crypto_suite.master_lens();

        if key.len() != key_len + salt_len {
            return Err(ms_new_type_error!(
                "SrtpSession",
                "given key length ({}) does not match profile master key + salt length",
                key.len()
            ));
        }

        let (key, salt) = key.split_at(key_len);

        Ok(Self {
            crypto_suite,
            rtp_cipher: Cipher::new_rtp(crypto_suite, key, salt),
            rtcp_cipher: Cipher::new_rtcp(crypto_suite, key, salt),
            streams: HashMap::new(),
            rtcp_ssrcs: VecDeque::new(),
        })
    }

    pub(crate) fn crypto_suite(&self) -> SrtpCryptoSuite {
        self.crypto_suite
    }

    /// Bytes that encrypting a RTP packet adds to it.
    pub(crate) fn rtp_trailer_len(&self) -> usize {
        self.rtp_cipher.tag_len()
    }

    /// Bytes that encrypting a RTCP packet adds to it.
    pub(crate) fn rtcp_trailer_len(&self) -> usize {
        self.rtcp_cipher.tag_len() + RTCP_TRAILER_LEN
    }

    /// Encrypts in place the RTP packet in the first `len` bytes of `buffer`, which must have room
    /// for [`Self::rtp_trailer_len()`] more. Returns the length of the SRTP packet.
    pub(crate) fn encrypt_rtp(&mut self, buffer: &mut [u8], len: usize) -> Option<usize> {
        self.protect_rtp(buffer, len)
            .inspect_err(|reason| ms_warn_tag!(Srtp, "EncryptRtp", "failed: {reason}"))
            .ok()
    }

    /// Decrypts in place a SRTP packet. Returns the RTP packet, which is the beginning of `data`.
    pub(crate) fn decrypt_srtp<'a>(&mut self, data: &'a mut [u8]) -> Option<&'a mut [u8]> {
        self.unprotect_rtp(data)
            .inspect_err(|reason| ms_debug_tag!(Srtp, "DecryptSrtp", "failed: {reason}"))
            .ok()
            .map(|len| &mut data[..len])
    }

    /// Encrypts in place the RTCP packet in the first `len` bytes of `buffer`, which must have room
    /// for [`Self::rtcp_trailer_len()`] more. Returns the length of the SRTCP packet.
    pub(crate) fn encrypt_rtcp(&mut self, buffer: &mut [u8], len: usize) -> Option<usize> {
        self.protect_rtcp(buffer, len)
            .inspect_err(|reason| ms_warn_tag!(Srtp, "EncryptRtcp", "failed: {reason}"))
            .ok()
    }

    /// Decrypts in place a SRTCP packet. Returns the RTCP packet, which is the beginning of `data`.
    pub(crate) fn decrypt_srtcp<'a>(&mut self, data: &'a mut [u8]) -> Option<&'a mut [u8]> {
        self.unprotect_rtcp(data)
            .inspect_err(|reason| ms_debug_tag!(Srtp, "DecryptSrtcp", "failed: {reason}"))
            .ok()
            .map(|len| &mut data[..len])
    }

    /// Forgets the state of the given SSRC, so its sequence numbers can start again.
    pub(crate) fn remove_stream(&mut self, ssrc: u32) {
        if self.streams.remove(&ssrc).is_none() {
            return;
        }

        if let Some(index) = self.rtcp_ssrcs.iter().position(|it| *it == ssrc) {
            self.rtcp_ssrcs.remove(index);
        }
    }

    /// Same as [`Self::remove_stream()`] but keeping what is known about its RTCP packets, if any.
    pub(crate) fn remove_rtp_stream(&mut self, ssrc: u32) {
        match self.streams.get_mut(&ssrc) {
            Some(stream) if !stream.rtcp_window.is_empty() => {
                stream.rtp_window = ReplayWindow::default();

                // From now on there is nothing else that limits how many there are.
                if !self.rtcp_ssrcs.contains(&ssrc) {
                    self.add_rtcp_ssrc(ssrc);
                }
            }
            _ => self.remove_stream(ssrc),
        }
    }

    /// Whether any RTP packet with the given SSRC was encrypted or decrypted.
    pub(crate) fn has_rtp_stream(&self, ssrc: u32) -> bool {
        self.streams
            .get(&ssrc)
            .is_some_and(|stream| !stream.rtp_window.is_empty())
    }

    fn protect_rtp(&mut self, buffer: &mut [u8], len: usize) -> Result<usize, Reason> {
        let srtp_len = len + self.rtp_trailer_len();
        let packet = buffer.get_mut(..srtp_len).ok_or("buffer too small")?;
        let header_len = get_rtp_header_len(&packet[..len])?;
        let ssrc = get_u32(packet, 8);
        let window = &mut self.streams.entry(ssrc).or_default().rtp_window;
        let index = estimate_index(window.highest(), get_u16(packet, 2));

        // Repeated packets are allowed since they are sent when retransmitting without RTX.
        if window.check(index) == ReplayCheck::TooOld {
            return Err("replay check failed (index too old)");
        }

        window.add(index);

        let (rtp, tag) = packet.split_at_mut(len);
        let (header, payload) = rtp.split_at_mut(header_len);

        match &self.rtp_cipher {
            Cipher::Cm(cipher) => {
                cipher.apply_keystream(ssrc, index, payload);
                cipher.sign(&[rtp, &rollover_counter(index)], tag);
            }
            Cipher::Gcm(cipher) => cipher
                .encrypt(ssrc, index, header, payload, tag)
                .map_err(|_| "cipher failure")?,
        }

        Ok(srtp_len)
    }

    fn unprotect_rtp(&mut self, packet: &mut [u8]) -> Result<usize, Reason> {
        let header_len = get_rtp_header_len(packet)?;
        let len = packet
            .len()
            .checked_sub(self.rtp_trailer_len())
            .filter(|len| header_len <= *len)
            .ok_or(PACKET_TOO_SHORT)?;
        let ssrc = get_u32(packet, 8);
        let seq = get_u16(packet, 2);

        let index = match self.streams.get(&ssrc) {
            Some(stream) => {
                let index = estimate_index(stream.rtp_window.highest(), seq);

                check_replay(&stream.rtp_window, index)?;

                index
            }
            None => u64::from(seq),
        };

        let (rtp, tag) = packet.split_at_mut(len);

        match &self.rtp_cipher {
            Cipher::Cm(cipher) => {
                cipher
                    .verify(&[rtp, &rollover_counter(index)], tag)
                    .map_err(|_| NOT_AUTHENTIC)?;
                cipher.apply_keystream(ssrc, index, &mut rtp[header_len..]);
            }
            Cipher::Gcm(cipher) => {
                let (header, payload) = rtp.split_at_mut(header_len);

                cipher
                    .decrypt(ssrc, index, header, payload, tag)
                    .map_err(|_| NOT_AUTHENTIC)?;
            }
        }

        // NOTE: The state must not be changed by packets that are not authentic.
        self.streams.entry(ssrc).or_default().rtp_window.add(index);

        Ok(len)
    }

    fn protect_rtcp(&mut self, buffer: &mut [u8], len: usize) -> Result<usize, Reason> {
        if len < RTCP_HEADER_LEN {
            return Err(PACKET_TOO_SHORT);
        }

        let srtcp_len = len + self.rtcp_trailer_len();
        let packet = buffer.get_mut(..srtcp_len).ok_or("buffer too small")?;
        let ssrc = get_u32(packet, 4);
        let stream = self.streams.entry(ssrc).or_default();

        if stream.rtcp_index >= RTCP_MAX_INDEX {
            return Err("key expired");
        }

        stream.rtcp_index += 1;

        let index = u64::from(stream.rtcp_index);
        let trailer = RTCP_ENCRYPTED_FLAG | stream.rtcp_index;

        match &self.rtcp_cipher {
            Cipher::Cm(cipher) => {
                cipher.apply_keystream(ssrc, index, &mut packet[RTCP_HEADER_LEN..len]);
                set_u32(packet, len, trailer);

                let (authenticated, tag) = packet.split_at_mut(len + RTCP_TRAILER_LEN);

                cipher.sign(&[authenticated], tag);
            }
            Cipher::Gcm(cipher) => {
                let (rtcp, rest) = packet.split_at_mut(len);
                let (tag, trailer_field) = rest.split_at_mut(self.rtcp_cipher.tag_len());
                let (header, payload) = rtcp.split_at_mut(RTCP_HEADER_LEN);

                cipher
                    .encrypt(ssrc, index, &gcm_rtcp_aad(header, trailer), payload, tag)
                    .map_err(|_| "cipher failure")?;
                set_u32(trailer_field, 0, trailer);
            }
        }

        Ok(srtcp_len)
    }

    fn unprotect_rtcp(&mut self, packet: &mut [u8]) -> Result<usize, Reason> {
        let len = packet
            .len()
            .checked_sub(self.rtcp_trailer_len())
            .filter(|len| *len >= RTCP_HEADER_LEN)
            .ok_or(PACKET_TOO_SHORT)?;
        let ssrc = get_u32(packet, 4);
        let trailer_offset = match &self.rtcp_cipher {
            Cipher::Cm(_) => len,
            Cipher::Gcm(_) => packet.len() - RTCP_TRAILER_LEN,
        };
        let trailer = get_u32(packet, trailer_offset);
        let is_encrypted = trailer & RTCP_ENCRYPTED_FLAG != 0;
        let index = u64::from(trailer & RTCP_MAX_INDEX);

        if let Some(stream) = self.streams.get(&ssrc) {
            check_replay(&stream.rtcp_window, index)?;
        }

        match &self.rtcp_cipher {
            Cipher::Cm(cipher) => {
                if !is_encrypted {
                    return Err("packet not encrypted");
                }

                let (authenticated, tag) = packet.split_at_mut(len + RTCP_TRAILER_LEN);

                cipher
                    .verify(&[authenticated], tag)
                    .map_err(|_| NOT_AUTHENTIC)?;
                cipher.apply_keystream(ssrc, index, &mut packet[RTCP_HEADER_LEN..len]);
            }
            Cipher::Gcm(cipher) => {
                let (rtcp, rest) = packet.split_at_mut(len);
                let tag = &rest[..rest.len() - RTCP_TRAILER_LEN];

                // Packets that are authentic but not encrypted are accepted, as libsrtp does.
                if is_encrypted {
                    let (header, payload) = rtcp.split_at_mut(RTCP_HEADER_LEN);

                    cipher.decrypt(ssrc, index, &gcm_rtcp_aad(header, trailer), payload, tag)
                } else {
                    let aad = [&*rtcp, &trailer.to_be_bytes()].concat();

                    cipher.decrypt(ssrc, index, &aad, &mut [], tag)
                }
                .map_err(|_| NOT_AUTHENTIC)?;
            }
        }

        // NOTE: The state must not be changed by packets that are not authentic.
        if !self.streams.contains_key(&ssrc) {
            self.add_rtcp_ssrc(ssrc);
        }

        self.streams.entry(ssrc).or_default().rtcp_window.add(index);

        Ok(len)
    }

    /// Makes room for the state of a SSRC from which a RTCP packet was received.
    fn add_rtcp_ssrc(&mut self, ssrc: u32) {
        self.rtcp_ssrcs.push_back(ssrc);

        if self.rtcp_ssrcs.len() <= MAX_RTCP_ONLY_SSRCS {
            return;
        }

        if let Some(oldest_ssrc) = self.rtcp_ssrcs.pop_front() {
            // NOTE: If there are RTP packets their rollover counter is needed, and the stream is removed once
            // it is closed.
            if self
                .streams
                .get(&oldest_ssrc)
                .is_some_and(|stream| stream.rtp_window.is_empty())
            {
                self.streams.remove(&oldest_ssrc);
            }
        }
    }
}

/// Length of the header, including CSRCs and extensions, which is not encrypted.
fn get_rtp_header_len(packet: &[u8]) -> Result<usize, Reason> {
    const INVALID_HEADER: Reason = "invalid RTP header";

    let first_byte = *packet.first().ok_or(INVALID_HEADER)?;
    let mut len = RTP_FIXED_HEADER_LEN + usize::from(first_byte & 0x0F) * 4;

    if first_byte & 0x10 != 0 {
        let extension_header = packet.get(len..len + 4).ok_or(INVALID_HEADER)?;

        len += 4 + usize::from(get_u16(extension_header, 2)) * 4;
    }

    if packet.len() < len {
        return Err(INVALID_HEADER);
    }

    Ok(len)
}

fn check_replay<const WORDS: usize>(
    window: &ReplayWindow<WORDS>,
    index: u64,
) -> Result<(), Reason> {
    match window.check(index) {
        ReplayCheck::New => Ok(()),
        ReplayCheck::Repeated => Err("replay check failed (bad index)"),
        ReplayCheck::TooOld => Err("replay check failed (index too old)"),
    }
}

/// Guesses the rollover counter of a packet as the one that makes its index closest to the highest
/// one used. See RFC 3711 section 3.3.1.
fn estimate_index(highest: u64, seq: u16) -> u64 {
    // The rollover counter cannot be lower than 0.
    if highest <= SEQ_MEDIAN as u64 {
        return u64::from(seq);
    }

    let highest_roc = (highest >> 16) as u32;
    let distance = i32::from(seq) - i32::from(highest as u16);
    let roc = if distance > SEQ_MEDIAN {
        highest_roc.wrapping_sub(1)
    } else if distance < -SEQ_MEDIAN {
        highest_roc.wrapping_add(1)
    } else {
        highest_roc
    };

    (u64::from(roc) << 16) | u64::from(seq)
}

fn rollover_counter(index: u64) -> [u8; 4] {
    ((index >> 16) as u32).to_be_bytes()
}

/// Data authenticated but not encrypted in a SRTCP packet.
fn gcm_rtcp_aad(header: &[u8], trailer: u32) -> [u8; RTCP_HEADER_LEN + RTCP_TRAILER_LEN] {
    let mut aad = [0; RTCP_HEADER_LEN + RTCP_TRAILER_LEN];

    aad[..RTCP_HEADER_LEN].copy_from_slice(header);
    set_u32(&mut aad, RTCP_HEADER_LEN, trailer);

    aad
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use sha1::{Digest, Sha1};
    use SrtpCryptoSuite::{AeadAes128Gcm, AeadAes256Gcm, AesCm128HmacSha132, AesCm128HmacSha180};

    const SUITES: [SrtpCryptoSuite; 4] = [
        AeadAes256Gcm,
        AeadAes128Gcm,
        AesCm128HmacSha180,
        AesCm128HmacSha132,
    ];

    pub(in crate::rtc::srtp) fn hex(string: &str) -> Vec<u8> {
        (0..string.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&string[i..i + 2], 16).unwrap())
            .collect()
    }

    fn sessions(suite: SrtpCryptoSuite) -> (SrtpSession, SrtpSession) {
        let (key_len, salt_len) = suite.master_lens();
        let key: Vec<u8> = (0..).take(key_len + salt_len).collect();

        (
            SrtpSession::new(suite, &key).unwrap(),
            SrtpSession::new(suite, &key).unwrap(),
        )
    }

    fn rtp(seq: u16) -> Vec<u8> {
        let mut packet = hex("80600000000000011122334401020304");

        packet[2..4].copy_from_slice(&seq.to_be_bytes());

        packet
    }

    fn encrypt_rtp(session: &mut SrtpSession, packet: &[u8]) -> Option<Vec<u8>> {
        let mut buffer = packet.to_vec();

        buffer.resize(packet.len() + session.rtp_trailer_len(), 0);

        let len = session.encrypt_rtp(&mut buffer, packet.len())?;

        assert_eq!(len, buffer.len());

        Some(buffer)
    }

    fn encrypt_rtcp(session: &mut SrtpSession, packet: &[u8]) -> Option<Vec<u8>> {
        let mut buffer = packet.to_vec();

        buffer.resize(packet.len() + session.rtcp_trailer_len(), 0);

        let len = session.encrypt_rtcp(&mut buffer, packet.len())?;

        assert_eq!(len, buffer.len());

        Some(buffer)
    }

    /// Test vectors of `srtp_validate()` and `srtp_validate_gcm()` of libsrtp.
    #[test]
    fn libsrtp_vectors() {
        let rtp = hex("800F1234DECAFBADCAFEBABEABABABABABABABABABABABABABABABAB");
        let rtcp = hex("81C8000BCAFEBABEABABABABABABABABABABABABABABABAB");

        for (suite, key, srtp, srtcp) in [
            (
                AesCm128HmacSha180,
                "E1F97A0D3E018BE0D64FA32C06DE41390EC675AD498AFEEBB6960B3AABE6",
                "800F1234DECAFBADCAFEBABE4E55DC4CE79978D88CA4D215949D2402B78D6ACC99EA179B8DBB",
                "81C8000BCAFEBABE7128035BE487B9BDBEF89041F977A5A880000001993E08CD54D6C1230798",
            ),
            (
                AeadAes128Gcm,
                "000102030405060708090A0B0C0D0E0FA0A1A2A3A4A5A6A7A8A9AAAB",
                concat!(
                    "800F1234DECAFBADCAFEBABEC5002EDE04CFDD2EB91159E0880AA06ED2976826F796B201",
                    "DF3131A127E8A392"
                ),
                concat!(
                    "81C8000BCAFEBABEC98B8B5DF0392A55852B6C21AC8E7025C52C6FBEA2B3B446EA31123B",
                    "A88CE61E80000001"
                ),
            ),
        ] {
            let mut sender = SrtpSession::new(suite, &hex(key)).unwrap();
            let mut receiver = SrtpSession::new(suite, &hex(key)).unwrap();

            assert_eq!(encrypt_rtp(&mut sender, &rtp).unwrap(), hex(srtp));
            assert_eq!(encrypt_rtcp(&mut sender, &rtcp).unwrap(), hex(srtcp));
            assert_eq!(receiver.decrypt_srtp(&mut hex(srtp)).unwrap(), &rtp[..]);
            assert_eq!(receiver.decrypt_srtcp(&mut hex(srtcp)).unwrap(), &rtcp[..]);
        }
    }

    /// Same pseudorandom traffic given to libsrtp 3 (configured as the C++ worker does), whose
    /// output had these hashes. There are rollovers, losses, reordering, repeated and too old
    /// packets, wrong bits, truncated packets, CSRCs and extensions.
    #[test]
    fn behaves_as_libsrtp() {
        const COUNT: usize = 6000;

        for (suite, expected) in SUITES.into_iter().zip([
            "1FA3E67E70D98A38B109F3854F0CAD509F697EDF",
            "6514A401A981763F07DB0CB4E57E560B39E6629F",
            "515335DD04CB9738B93F81A8E13CC89930B71E8F",
            "5D1E30BBC5F1DC3DEF00EE44B2B234239B098104",
        ]) {
            let mut state = 1u32;
            let mut random = |max: usize| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);

                (state >> 16) as usize % max
            };
            let (mut sender, mut receiver) = sessions(suite);
            let mut highest_seqs = [0u32, 40000, 65000];
            let mut sent = Vec::new();
            let mut hasher = Sha1::new();
            let mut record = |packet: Option<&[u8]>| {
                hasher.update([u8::from(packet.is_some())]);
                hasher.update(packet.unwrap_or_default());
            };

            for _ in 0..COUNT {
                let stream = random(3);
                let ssrc = (stream as u32 + 1).to_be_bytes();
                let is_rtcp = random(5) == 0;

                let srtp = if is_rtcp {
                    let len = 8 + 4 * random(20);
                    let mut packet: Vec<u8> = (0..len).map(|_| random(256) as u8).collect();

                    packet[..2].copy_from_slice(&[0x81, 0xC8]);
                    packet[4..8].copy_from_slice(&ssrc);

                    encrypt_rtcp(&mut sender, &packet)
                } else {
                    highest_seqs[stream] += if random(5) == 0 {
                        random(3000) as u32
                    } else {
                        1
                    };

                    let mut seq = highest_seqs[stream];

                    if random(7) == 0 {
                        seq = seq.wrapping_sub(random(1500) as u32);
                    }

                    let csrc_count = if random(4) == 0 { 2 } else { 0 };
                    let extension_words = if random(3) == 0 { random(3) + 1 } else { 0 };
                    let len = 12 + 4 * csrc_count + 4 * extension_words + random(100);
                    let mut packet: Vec<u8> = (0..len).map(|_| random(256) as u8).collect();

                    packet[0] = 0x80 | csrc_count as u8;
                    packet[2..4].copy_from_slice(&(seq as u16).to_be_bytes());
                    packet[8..12].copy_from_slice(&ssrc);

                    if extension_words > 0 {
                        packet[0] |= 0x10;
                        packet[12 + 4 * csrc_count + 2] = 0;
                        packet[12 + 4 * csrc_count + 3] = extension_words as u8 - 1;
                    }

                    encrypt_rtp(&mut sender, &packet)
                };

                record(srtp.as_deref());
                sent.push(srtp);
            }

            for i in 0..COUNT {
                let index = if random(4) == 0 {
                    i.checked_sub(random(400))
                } else {
                    Some(i)
                };
                let Some(index) = index else { continue };

                if random(6) == 0 {
                    continue;
                }

                let Some(mut packet) = sent[index].clone() else {
                    continue;
                };

                if random(10) == 0 {
                    let offset = random(packet.len());

                    packet[offset] ^= 1 << random(8);
                }

                if random(30) == 0 {
                    packet.truncate(random(packet.len()));
                }

                record(
                    if packet.starts_with(&[0x81, 0xC8]) {
                        receiver.decrypt_srtcp(&mut packet)
                    } else {
                        receiver.decrypt_srtp(&mut packet)
                    }
                    .as_deref(),
                );
            }

            assert_eq!(hasher.finalize()[..], hex(expected), "{suite:?}");
        }
    }

    #[test]
    fn trailer_lens() {
        for (suite, rtp_trailer_len, rtcp_trailer_len) in [
            (AeadAes256Gcm, 16, 20),
            (AeadAes128Gcm, 16, 20),
            (AesCm128HmacSha180, 10, 14),
            (AesCm128HmacSha132, 4, 14),
        ] {
            let (session, _) = sessions(suite);

            assert_eq!(session.crypto_suite(), suite);
            assert_eq!(session.rtp_trailer_len(), rtp_trailer_len);
            assert_eq!(session.rtcp_trailer_len(), rtcp_trailer_len);
            assert!(SrtpSession::new(suite, &[0; 29]).is_err());
        }
    }

    #[test]
    fn repeated_packets() {
        for suite in SUITES {
            let (mut sender, mut receiver) = sessions(suite);
            let srtp = encrypt_rtp(&mut sender, &rtp(2000)).unwrap();

            // They can be sent, but are discarded when received.
            assert_eq!(encrypt_rtp(&mut sender, &rtp(2000)).unwrap(), srtp);
            assert!(receiver.decrypt_srtp(&mut srtp.clone()).is_some());
            assert!(receiver.decrypt_srtp(&mut srtp.clone()).is_none());

            // The window has 1024 packets.
            assert!(encrypt_rtp(&mut sender, &rtp(2000 - 1023)).is_some());
            assert!(encrypt_rtp(&mut sender, &rtp(2000 - 1024)).is_none());

            // Unless it is a new stream.
            sender.remove_stream(0x1122_3344);
            receiver.remove_stream(0x1122_3344);

            let mut srtp = encrypt_rtp(&mut sender, &rtp(10)).unwrap();

            assert!(receiver.decrypt_srtp(&mut srtp).is_some());
        }
    }

    #[test]
    fn many_ssrcs_without_rtp_anymore() {
        let (mut sender, mut receiver) = sessions(AeadAes128Gcm);

        for ssrc in 1..=MAX_RTCP_ONLY_SSRCS as u32 * 2 {
            let mut packet = rtp(1);
            let mut rtcp = hex("81C8000B00000000ABABABAB");

            packet[8..12].copy_from_slice(&ssrc.to_be_bytes());
            rtcp[4..8].copy_from_slice(&ssrc.to_be_bytes());

            let mut srtp = encrypt_rtp(&mut sender, &packet).unwrap();
            let srtcp = encrypt_rtcp(&mut sender, &rtcp).unwrap();

            assert!(receiver.decrypt_srtp(&mut srtp).is_some());
            assert!(receiver.decrypt_srtcp(&mut srtcp.clone()).is_some());
            receiver.remove_rtp_stream(ssrc);
            assert!(!receiver.has_rtp_stream(ssrc));
            assert!(receiver.decrypt_srtcp(&mut srtcp.clone()).is_none());
        }

        assert_eq!(receiver.streams.len(), MAX_RTCP_ONLY_SSRCS);
        assert_eq!(receiver.rtcp_ssrcs.len(), MAX_RTCP_ONLY_SSRCS);
    }

    #[test]
    fn many_ssrcs_with_just_rtcp() {
        let (mut sender, mut receiver) = sessions(AesCm128HmacSha180);
        let mut receive_rtcp = |receiver: &mut SrtpSession, ssrc: u32| {
            let mut packet = hex("81C8000B00000000ABABABAB");

            packet[4..8].copy_from_slice(&ssrc.to_be_bytes());

            let mut srtcp = encrypt_rtcp(&mut sender, &packet).unwrap();

            assert_eq!(
                receiver.decrypt_srtcp(&mut srtcp.clone()).unwrap(),
                &packet[..]
            );
            // It is repeated.
            assert_eq!(receiver.decrypt_srtcp(&mut srtcp), None);
        };
        let rtp_ssrc = get_u32(&rtp(0), 8);
        let (mut rtp_sender, _) = sessions(AesCm128HmacSha180);

        receive_rtcp(&mut receiver, rtp_ssrc);

        // With a rollover.
        for seq in [65_000, 100, 200] {
            let mut srtp = encrypt_rtp(&mut rtp_sender, &rtp(seq)).unwrap();

            assert!(receiver.decrypt_srtp(&mut srtp).is_some());
        }

        for ssrc in 1..=MAX_RTCP_ONLY_SSRCS as u32 * 2 {
            receive_rtcp(&mut receiver, ssrc);
        }

        // The one with RTP packets does not count.
        assert_eq!(receiver.streams.len(), MAX_RTCP_ONLY_SSRCS + 1);
        assert_eq!(receiver.rtcp_ssrcs.len(), MAX_RTCP_ONLY_SSRCS);

        let mut srtp = encrypt_rtp(&mut rtp_sender, &rtp(300)).unwrap();

        assert!(receiver.decrypt_srtp(&mut srtp).is_some());
        // The forgotten ones are still accepted.
        receive_rtcp(&mut receiver, 1);

        // A stream that is removed and comes back takes the place of a single one.
        for _ in 0..MAX_RTCP_ONLY_SSRCS {
            receiver.remove_stream(1);
            receive_rtcp(&mut receiver, 1);
        }

        assert_eq!(receiver.rtcp_ssrcs.len(), MAX_RTCP_ONLY_SSRCS);
        assert!(receiver
            .streams
            .contains_key(&(MAX_RTCP_ONLY_SSRCS as u32 * 2)));
    }

    #[test]
    fn unencrypted_srtcp_is_just_accepted_with_gcm() {
        let rtcp = hex("81C8000BCAFEBABEABABABABABABABAB");
        let (_, mut receiver) = sessions(AeadAes128Gcm);
        let Cipher::Gcm(cipher) = &receiver.rtcp_cipher else {
            unreachable!()
        };
        let trailer = [0, 0, 0, 5];
        let mut tag = [0; 16];

        cipher
            .encrypt(
                0xCAFE_BABE,
                5,
                &[&rtcp[..], &trailer].concat(),
                &mut [],
                &mut tag,
            )
            .unwrap();

        let packet = [&rtcp[..], &tag, &trailer].concat();
        let mut wrong = packet.clone();

        wrong[10] ^= 1;
        assert!(receiver.decrypt_srtcp(&mut wrong).is_none());
        assert_eq!(
            receiver.decrypt_srtcp(&mut packet.clone()).unwrap(),
            &rtcp[..]
        );

        let (mut sender, mut receiver) = sessions(AesCm128HmacSha180);
        let mut srtcp = encrypt_rtcp(&mut sender, &rtcp).unwrap();

        srtcp[rtcp.len()] = 0;
        assert!(receiver.decrypt_srtcp(&mut srtcp).is_none());
    }

    #[test]
    fn invalid_packets() {
        for suite in SUITES {
            let (mut sender, mut receiver) = sessions(suite);

            for packet in [
                // Shorter than its header, CSRCs or extension.
                &hex("8060000000000001112233")[..],
                &hex("816000000000000111223344"),
                &hex("906000000000000111223344BEDE00"),
                &hex("906000000000000111223344BEDE000101020300")[..19],
                &[],
            ] {
                assert!(encrypt_rtp(&mut sender, packet).is_none());
                assert!(receiver.decrypt_srtp(&mut packet.to_vec()).is_none());
                assert!(receiver.decrypt_srtcp(&mut packet.to_vec()).is_none());
            }

            assert!(encrypt_rtcp(&mut sender, &[0; 7]).is_none());
            // No room for the trailer.
            assert!(sender.encrypt_rtp(&mut rtp(1), 16).is_none());
            assert!(sender.encrypt_rtcp(&mut rtp(1), 16).is_none());

            for _ in 0..2000 {
                let random = crate::utils::crypto::random_bytes::<64>();
                let len = usize::from(random[63] % 64);

                assert!(receiver.decrypt_srtp(&mut random[..len].to_vec()).is_none());
                assert!(receiver
                    .decrypt_srtcp(&mut random[..len].to_vec())
                    .is_none());
            }

            // None of them changed the state.
            assert!(receiver.streams.is_empty());
        }
    }
}
