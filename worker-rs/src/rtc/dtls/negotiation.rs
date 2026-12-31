use crate::utils::bytes::{get_u16, get_u24};

const RECORD_HEADER_LEN: usize = 13;
const HANDSHAKE_HEADER_LEN: usize = 12;
const CONTENT_TYPE_ALERT: u8 = 21;
const CONTENT_TYPE_HANDSHAKE: u8 = 22;
const ALERT_LEVEL_FATAL: u8 = 2;
const SERVER_HELLO: u8 = 2;
const HELLO_VERIFY_REQUEST: u8 = 3;
const SERVER_KEY_EXCHANGE: u8 = 12;
const CURVE_TYPE_NAMED: u8 = 3;
const KEY_SHARE_EXTENSION: u16 = 51;

/// Cipher suite and group negotiated in a DTLS handshake.
///
/// They are just informative. dimpl does not expose them, so they are taken from the messages of
/// the server that are not encrypted: ServerHello and, in DTLS 1.2, ServerKeyExchange.
#[derive(Debug, Default)]
pub(super) struct Negotiation {
    cipher_suite: Option<u16>,
    group: Option<u16>,
}

impl Negotiation {
    /// It must be given all datagrams of the handshake, sent and received.
    pub(super) fn inspect(&mut self, mut datagram: &[u8]) {
        // NOTE: It also stops at the encrypted records of DTLS 1.3, whose header is different. None
        // of what we look for comes after them.
        while let Some((content_type, record, rest)) = split_plain_record(datagram) {
            if content_type == CONTENT_TYPE_HANDSHAKE {
                self.inspect_record(record);
            }

            datagram = rest;
        }
    }

    fn inspect_record(&mut self, mut record: &[u8]) {
        while let Some(message) = HandshakeFragment::parse(record) {
            // What we look for is at the beginning of the messages, so the first fragment has it.
            if message.offset == 0 {
                match message.kind {
                    SERVER_HELLO => {
                        if let Some(server_hello) = ServerHello::parse(message.data) {
                            self.cipher_suite.get_or_insert(server_hello.cipher_suite);
                            // Only in DTLS 1.3. A HelloRetryRequest may not have it.
                            self.group = self.group.or(server_hello.group());
                        }
                    }
                    SERVER_KEY_EXCHANGE if self.group.is_none() => {
                        self.group = parse_server_key_exchange(message.data);
                    }
                    _ => {}
                }
            }

            record = &record[HANDSHAKE_HEADER_LEN + message.data.len()..];
        }
    }

    /// Standard (IANA) name.
    pub(super) fn cipher_suite_name(&self) -> Option<&'static str> {
        match self.cipher_suite? {
            0x1301 => Some("TLS_AES_128_GCM_SHA256"),
            0x1302 => Some("TLS_AES_256_GCM_SHA384"),
            0x1303 => Some("TLS_CHACHA20_POLY1305_SHA256"),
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
            0x11EC => Some("X25519MLKEM768"),
            _ => None,
        }
    }
}

/// Whether the given datagram can be the first one that a client gets from the server, which tells
/// the version to be used.
///
/// Until then dimpl takes any other datagram as a fatal error, although it may have just arrived
/// before the ServerHello, and it panics if the extensions of the ServerHello are malformed.
pub(super) fn is_first_server_datagram(datagram: &[u8]) -> bool {
    match split_plain_record(datagram) {
        Some((CONTENT_TYPE_HANDSHAKE, record, _)) => {
            HandshakeFragment::parse(record).is_some_and(|message| match message.kind {
                HELLO_VERIFY_REQUEST => true,
                SERVER_HELLO => message.offset == 0 && ServerHello::parse(message.data).is_some(),
                _ => false,
            })
        }
        // The server rejects the ClientHello.
        Some((CONTENT_TYPE_ALERT, record, _)) => record.first() == Some(&ALERT_LEVEL_FATAL),
        _ => false,
    }
}

/// Splits the first record of a datagram, returning its content type, its content and what comes
/// next. `None` if it is encrypted or malformed.
fn split_plain_record(datagram: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (header, rest) = datagram.split_at_checked(RECORD_HEADER_LEN)?;
    let is_plain = (20..32).contains(&header[0]) && get_u16(header, 3) == 0;
    let (record, rest) = rest.split_at_checked(usize::from(get_u16(header, 11)))?;

    is_plain.then_some((header[0], record, rest))
}

struct HandshakeFragment<'a> {
    kind: u8,
    offset: u32,
    data: &'a [u8],
}

impl<'a> HandshakeFragment<'a> {
    /// Parses the first one of a record.
    fn parse(record: &'a [u8]) -> Option<Self> {
        let (header, rest) = record.split_at_checked(HANDSHAKE_HEADER_LEN)?;

        Some(Self {
            kind: header[0],
            offset: get_u24(header, 6),
            data: rest.get(..get_u24(header, 9) as usize)?,
        })
    }
}

/// Also a HelloRetryRequest, which is a ServerHello with a given random.
struct ServerHello<'a> {
    cipher_suite: u16,
    extensions: Vec<(u16, &'a [u8])>,
}

impl<'a> ServerHello<'a> {
    fn parse(message: &'a [u8]) -> Option<Self> {
        // It follows the version, the random and the session id.
        const SESSION_ID_OFFSET: usize = 2 + 32;
        const CIPHER_SUITE_LEN: usize = 2;
        const COMPRESSION_METHOD_LEN: usize = 1;

        let session_id_len = usize::from(*message.get(SESSION_ID_OFFSET)?);
        let rest = message.get(SESSION_ID_OFFSET + 1 + session_id_len..)?;
        let (cipher_suite, rest) = rest.split_at_checked(CIPHER_SUITE_LEN)?;
        let mut rest = rest.get(COMPRESSION_METHOD_LEN..)?;
        let mut extensions = Vec::new();

        // They are optional in DTLS 1.2.
        if !rest.is_empty() {
            let (len, data) = rest.split_at_checked(2)?;

            rest = data.get(..usize::from(get_u16(len, 0)))?;
        }

        while !rest.is_empty() {
            let (header, next) = rest.split_at_checked(4)?;
            let (data, next) = next.split_at_checked(usize::from(get_u16(header, 2)))?;

            extensions.push((get_u16(header, 0), data));
            rest = next;
        }

        Some(Self {
            cipher_suite: get_u16(cipher_suite, 0),
            extensions,
        })
    }

    fn group(&self) -> Option<u16> {
        self.extensions
            .iter()
            .find(|(kind, data)| *kind == KEY_SHARE_EXTENSION && data.len() >= 2)
            .map(|(_, data)| get_u16(data, 0))
    }
}

fn parse_server_key_exchange(message: &[u8]) -> Option<u16> {
    (message.len() >= 3 && message[0] == CURVE_TYPE_NAMED).then(|| get_u16(message, 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A datagram with a single record that has a whole message.
    fn datagram(content_type: u8, message_type: u8, message: &[u8]) -> Vec<u8> {
        let len = (message.len() as u32).to_be_bytes();
        let handshake = [&[message_type], &len[1..], &[0; 2 + 3], &len[1..], message].concat();

        [
            &[content_type, 0xFE, 0xFD][..],
            &[0; 8],
            &(handshake.len() as u16).to_be_bytes(),
            &handshake,
        ]
        .concat()
    }

    fn server_hello(cipher_suite: u16, rest: &[u8]) -> Vec<u8> {
        let message = [&[0; 34][..], &[1, 7], &cipher_suite.to_be_bytes(), rest].concat();

        datagram(CONTENT_TYPE_HANDSHAKE, SERVER_HELLO, &message)
    }

    #[test]
    fn first_server_datagram() {
        const SUPPORTED_VERSIONS: [u8; 6] = [0, 43, 0, 2, 0xFE, 0xFC];

        let extensions =
            |len: u8, data: &[u8]| server_hello(0x1301, &[&[0, 0, len][..], data].concat());
        let mut encrypted = extensions(6, &SUPPORTED_VERSIONS);
        let mut continuation = encrypted.clone();

        encrypted[4] = 1;
        continuation[RECORD_HEADER_LEN + 8] = 1;

        for (datagram, expected) in [
            (extensions(6, &SUPPORTED_VERSIONS), true),
            // Without extensions.
            (server_hello(0xC02B, &[0]), true),
            (
                datagram(CONTENT_TYPE_HANDSHAKE, HELLO_VERIFY_REQUEST, &[]),
                true,
            ),
            (
                datagram(CONTENT_TYPE_HANDSHAKE, SERVER_KEY_EXCHANGE, &[]),
                false,
            ),
            (datagram(CONTENT_TYPE_ALERT, ALERT_LEVEL_FATAL, &[]), true),
            (datagram(CONTENT_TYPE_ALERT, 1, &[]), false),
            // The value of the extension is missing.
            (extensions(4, &SUPPORTED_VERSIONS[..4]), false),
            (extensions(5, &SUPPORTED_VERSIONS[..5]), false),
            (extensions(3, &SUPPORTED_VERSIONS[..3]), false),
            (extensions(7, &SUPPORTED_VERSIONS), false),
            (server_hello(0x1301, &[]), false),
            (encrypted, false),
            (continuation, false),
            (vec![0x2F; 40], false),
            (vec![], false),
        ] {
            assert_eq!(
                is_first_server_datagram(&datagram),
                expected,
                "{datagram:?}"
            );
        }

        // It must not panic if truncated.
        let datagram = extensions(6, &SUPPORTED_VERSIONS);

        for len in 0..datagram.len() {
            assert!(!is_first_server_datagram(&datagram[..len]));
        }
    }

    #[test]
    fn hello_retry_request() {
        let mut negotiation = Negotiation::default();

        // It just has a cookie.
        negotiation.inspect(&server_hello(0x1302, &[0, 0, 6, 0, 44, 0, 2, 1, 2]));
        assert_eq!(negotiation.group_name(), None);

        // The encrypted record that comes next is ignored.
        let mut server_hello = server_hello(0x1302, &[0, 0, 8, 0, 51, 0, 4, 0, 24, 0, 0]);

        server_hello.extend_from_slice(&[0x2F; 40]);
        negotiation.inspect(&server_hello);
        assert_eq!(negotiation.group_name(), Some("secp384r1"));
        assert_eq!(
            negotiation.cipher_suite_name(),
            Some("TLS_AES_256_GCM_SHA384")
        );
    }
}
