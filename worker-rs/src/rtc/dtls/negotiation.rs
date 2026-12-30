use crate::utils::bytes::{get_u16, get_u24};

const RECORD_HEADER_LEN: usize = 13;
const HANDSHAKE_HEADER_LEN: usize = 12;
const CONTENT_TYPE_HANDSHAKE: u8 = 22;
const SERVER_HELLO: u8 = 2;
const SERVER_KEY_EXCHANGE: u8 = 12;
const CURVE_TYPE_NAMED: u8 = 3;

/// Cipher suite and group negotiated in a DTLS 1.2 handshake.
///
/// They are just informative. dimpl does not expose them, so they are taken from the messages of
/// the server, which are not encrypted.
#[derive(Debug, Default)]
pub(super) struct Negotiation {
    cipher_suite: Option<u16>,
    group: Option<u16>,
}

impl Negotiation {
    /// It must be given all datagrams of the handshake, sent and received.
    pub(super) fn inspect(&mut self, mut datagram: &[u8]) {
        while datagram.len() >= RECORD_HEADER_LEN {
            let record_len = usize::from(get_u16(datagram, 11));
            let is_plain_handshake =
                datagram[0] == CONTENT_TYPE_HANDSHAKE && get_u16(datagram, 3) == 0;
            let Some(record) = datagram.get(RECORD_HEADER_LEN..RECORD_HEADER_LEN + record_len)
            else {
                return;
            };

            if is_plain_handshake {
                self.inspect_record(record);
            }

            datagram = &datagram[RECORD_HEADER_LEN + record_len..];
        }
    }

    fn inspect_record(&mut self, mut record: &[u8]) {
        while record.len() >= HANDSHAKE_HEADER_LEN {
            let message_type = record[0];
            let fragment_offset = get_u24(record, 6);
            let fragment_len = get_u24(record, 9) as usize;
            let Some(fragment) =
                record.get(HANDSHAKE_HEADER_LEN..HANDSHAKE_HEADER_LEN + fragment_len)
            else {
                return;
            };

            // What we look for is at the beginning of the messages, so the first fragment has it.
            if fragment_offset == 0 {
                match message_type {
                    SERVER_HELLO if self.cipher_suite.is_none() => {
                        self.cipher_suite = parse_server_hello(fragment);
                    }
                    SERVER_KEY_EXCHANGE if self.group.is_none() => {
                        self.group = parse_server_key_exchange(fragment);
                    }
                    _ => {}
                }
            }

            record = &record[HANDSHAKE_HEADER_LEN + fragment_len..];
        }
    }

    /// Standard (IANA) name.
    pub(super) fn cipher_suite_name(&self) -> Option<&'static str> {
        match self.cipher_suite? {
            0xC02B => Some("TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256"),
            0xC02C => Some("TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384"),
            0xCCA9 => Some("TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256"),
            _ => None,
        }
    }

    /// Standard (IANA) name.
    pub(super) fn group_name(&self) -> Option<&'static str> {
        match self.group? {
            23 => Some("secp256r1"),
            24 => Some("secp384r1"),
            29 => Some("x25519"),
            _ => None,
        }
    }
}

fn parse_server_hello(message: &[u8]) -> Option<u16> {
    // It follows the version, the random and the session id.
    const SESSION_ID_OFFSET: usize = 2 + 32;

    let session_id_len = usize::from(*message.get(SESSION_ID_OFFSET)?);
    let cipher_suite = message.get(SESSION_ID_OFFSET + 1 + session_id_len..)?;

    (cipher_suite.len() >= 2).then(|| get_u16(cipher_suite, 0))
}

fn parse_server_key_exchange(message: &[u8]) -> Option<u16> {
    (message.len() >= 3 && message[0] == CURVE_TYPE_NAMED).then(|| get_u16(message, 1))
}
