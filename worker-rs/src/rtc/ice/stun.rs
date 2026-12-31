use crate::logger::ms_warn_tag;
use crate::utils::bytes::{
    get_u16, get_u32, get_u64, is_padded_to_4_bytes, pad_to_4_bytes, set_u16,
};
use crate::utils::crypto::{crc32, hmac_sha1};
use std::net::{IpAddr, SocketAddr};
use subtle::ConstantTimeEq;

const MS_CLASS: &str = "RTC::ICE::StunPacket";

const FIXED_HEADER_LEN: usize = 20;
const ATTRIBUTE_HEADER_LEN: usize = 4;
const MESSAGE_INTEGRITY_LEN: usize = 20;
const FINGERPRINT_LEN: usize = 4;
const USERNAME_MAX_LEN: usize = 512;
const SOFTWARE_MAX_LEN: usize = 763;
const XOR_MAPPED_ADDRESS_IPV4_LEN: usize = 8;
const XOR_MAPPED_ADDRESS_IPV6_LEN: usize = 20;
const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const FINGERPRINT_XOR: u32 = 0x5354_554E;

const METHOD_BINDING: u16 = 1;

const USERNAME: u16 = 0x0006;
const MESSAGE_INTEGRITY: u16 = 0x0008;
const ERROR_CODE: u16 = 0x0009;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;
const PRIORITY: u16 = 0x0024;
const USE_CANDIDATE: u16 = 0x0025;
/// See <https://juberti.github.io/draft-renomination/draft-thatcher-tsvwg-renomination.html>.
const NOMINATION: u16 = 0x0030;
const SOFTWARE: u16 = 0x8022;
const FINGERPRINT: u16 = 0x8028;
const ICE_CONTROLLED: u16 = 0x8029;
const ICE_CONTROLLING: u16 = 0x802A;
/// Used by libwebrtc, although no specification defines it.
const NOMINATION_OLD: u16 = 0xC001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StunClass {
    Request,
    Indication,
    SuccessResponse,
    ErrorResponse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthenticationResult {
    Ok,
    Unauthorized,
    BadMessage,
}

#[derive(Debug, Clone, Copy)]
struct Attribute<'a> {
    kind: u16,
    /// Offset of the attribute (not of its value) from the start of the packet.
    offset: usize,
    value: &'a [u8],
}

/// Received STUN packet, as in RFC 5389 and RFC 8445.
#[derive(Debug)]
pub(crate) struct StunPacket<'a> {
    data: &'a [u8],
    class: StunClass,
    method: u16,
    /// Known attributes, each of them present once at most.
    attributes: Vec<Attribute<'a>>,
}

impl<'a> StunPacket<'a> {
    pub(crate) fn is_stun(data: &[u8]) -> bool {
        // The first byte is in the range given by RFC 7983.
        data.len() >= FIXED_HEADER_LEN && data[0] <= 3 && data[4..8] == MAGIC_COOKIE
    }

    /// `data` must be exactly a STUN packet.
    pub(crate) fn parse(data: &'a [u8]) -> Option<Self> {
        const FUNC: &str = "Parse";

        if !Self::is_stun(data) {
            ms_warn_tag!(Ice, FUNC, "not a STUN packet");

            return None;
        }

        let message_len = usize::from(get_u16(data, 2));

        if message_len != data.len() - FIXED_HEADER_LEN || !is_padded_to_4_bytes(message_len) {
            ms_warn_tag!(
                Ice,
                FUNC,
                "invalid STUN packet, message length field ({message_len}) does not match given buffer length or it's not a multiple of 4 bytes"
            );

            return None;
        }

        let kind = get_u16(data, 0);
        let class = match ((kind & 0x0100) >> 7) | ((kind & 0x0010) >> 4) {
            0 => StunClass::Request,
            1 => StunClass::Indication,
            2 => StunClass::SuccessResponse,
            _ => StunClass::ErrorResponse,
        };
        let packet = Self {
            data,
            class,
            method: (kind & 0x000F) | ((kind & 0x00E0) >> 1) | ((kind & 0x3E00) >> 2),
            attributes: parse_attributes(data)?,
        };

        if let Some(fingerprint) = packet.attribute(FINGERPRINT) {
            // The fuzzer could hardly guess it.
            if !cfg!(fuzzing)
                && get_u32(fingerprint.value, 0) != compute_fingerprint(&data[..fingerprint.offset])
            {
                ms_warn_tag!(
                    Ice,
                    FUNC,
                    "invalid STUN packet, computed fingerprint value does not match the value in the FINGERPRINT attribute"
                );

                return None;
            }
        }

        Some(packet)
    }

    pub(crate) fn class(&self) -> StunClass {
        self.class
    }

    pub(crate) fn method(&self) -> u16 {
        self.method
    }

    pub(crate) fn is_binding(&self) -> bool {
        self.method == METHOD_BINDING
    }

    pub(crate) fn transaction_id(&self) -> &'a [u8] {
        &self.data[8..FIXED_HEADER_LEN]
    }

    pub(crate) fn username(&self) -> Option<&'a [u8]> {
        self.value(USERNAME)
    }

    pub(crate) fn priority(&self) -> Option<u32> {
        self.value(PRIORITY).map(|value| get_u32(value, 0))
    }

    #[cfg(test)]
    pub(crate) fn ice_controlling(&self) -> Option<u64> {
        self.value(ICE_CONTROLLING).map(|value| get_u64(value, 0))
    }

    pub(crate) fn ice_controlled(&self) -> Option<u64> {
        self.value(ICE_CONTROLLED).map(|value| get_u64(value, 0))
    }

    pub(crate) fn has_use_candidate(&self) -> bool {
        self.value(USE_CANDIDATE).is_some()
    }

    pub(crate) fn nomination(&self) -> Option<u32> {
        self.value(NOMINATION)
            .or_else(|| self.value(NOMINATION_OLD))
            .map(|value| get_u32(value, 0))
    }

    #[cfg(test)]
    pub(crate) fn software(&self) -> Option<&'a [u8]> {
        self.value(SOFTWARE)
    }

    #[cfg(test)]
    pub(crate) fn xor_mapped_address(&self) -> Option<SocketAddr> {
        let value = self.value(XOR_MAPPED_ADDRESS)?;
        let port = get_u16(value, 2) ^ get_u16(&MAGIC_COOKIE, 0);
        // The IP is XORed with the magic cookie followed by the transaction id.
        let mask = &self.data[4..FIXED_HEADER_LEN];

        let ip = match (value[1], value.len()) {
            (1, XOR_MAPPED_ADDRESS_IPV4_LEN) => IpAddr::from(xor::<4>(&value[4..], mask)),
            (2, XOR_MAPPED_ADDRESS_IPV6_LEN) => IpAddr::from(xor::<16>(&value[4..], mask)),
            _ => {
                ms_warn_tag!(
                    Ice,
                    "GetXorMappedAddress",
                    "cannot get XOR_MAPPED_ADDRESS attribute value, unknown family or wrong length"
                );

                return None;
            }
        };

        Some(SocketAddr::new(ip, port))
    }

    /// Error code and reason phrase.
    #[cfg(test)]
    pub(crate) fn error_code(&self) -> Option<(u16, &'a [u8])> {
        let value = self.value(ERROR_CODE)?;
        let code = u16::from(value[2] & 0b111) * 100 + u16::from(value[3]);

        Some((code, &value[4..]))
    }

    #[cfg(test)]
    pub(crate) fn has_message_integrity(&self) -> bool {
        self.value(MESSAGE_INTEGRITY).is_some()
    }

    pub(crate) fn has_fingerprint(&self) -> bool {
        self.value(FINGERPRINT).is_some()
    }

    /// `username_fragment` is only used for requests and indications.
    pub(crate) fn check_authentication(
        &self,
        username_fragment: &str,
        password: &str,
    ) -> AuthenticationResult {
        const FUNC: &str = "CheckAuthentication";

        let Some(message_integrity) = self.attribute(MESSAGE_INTEGRITY) else {
            ms_warn_tag!(
                Ice,
                FUNC,
                "cannot authenticate, missing MESSAGE-INTEGRITY attribute"
            );

            return AuthenticationResult::BadMessage;
        };

        if matches!(self.class, StunClass::Request | StunClass::Indication) {
            if username_fragment.is_empty() {
                ms_warn_tag!(
                    Ice,
                    FUNC,
                    "cannot authenticate request or indication, empty usernameFragment1 given"
                );

                return AuthenticationResult::BadMessage;
            }

            let Some(username) = self.username() else {
                ms_warn_tag!(
                    Ice,
                    FUNC,
                    "cannot authenticate request or indication, missing USERNAME attribute"
                );

                return AuthenticationResult::BadMessage;
            };

            // USERNAME must begin with our username fragment plus ":".
            if username
                .strip_prefix(username_fragment.as_bytes())
                .is_none_or(|rest| rest.first() != Some(&b':'))
            {
                return AuthenticationResult::Unauthorized;
            }
        }

        // The FINGERPRINT attribute is not counted in the message length used to compute
        // MESSAGE-INTEGRITY.
        let mut message_len = get_u16(self.data, 2);

        if self.has_fingerprint() {
            message_len -= (ATTRIBUTE_HEADER_LEN + FINGERPRINT_LEN) as u16;
        }

        let computed = hmac_sha1(
            password.as_bytes(),
            &[
                &self.data[..2],
                &message_len.to_be_bytes(),
                &self.data[4..message_integrity.offset],
            ],
        );

        // NOTE: It must take constant time. See GHSA-xvjj-6cm4-ppgq.
        // The fuzzer could hardly guess it.
        if cfg!(fuzzing) || bool::from(computed.ct_eq(message_integrity.value)) {
            AuthenticationResult::Ok
        } else {
            AuthenticationResult::Unauthorized
        }
    }

    fn attribute(&self, kind: u16) -> Option<&Attribute<'a>> {
        self.attributes
            .iter()
            .find(|attribute| attribute.kind == kind)
    }

    fn value(&self, kind: u16) -> Option<&'a [u8]> {
        self.attribute(kind).map(|attribute| attribute.value)
    }
}

fn parse_attributes(data: &[u8]) -> Option<Vec<Attribute<'_>>> {
    const FUNC: &str = "ParseAttributes";

    let mut attributes = Vec::<Attribute<'_>>::with_capacity(8);
    let mut offset = FIXED_HEADER_LEN;

    // NOTE: The length of `data` is a multiple of 4.
    while offset < data.len() {
        let kind = get_u16(data, offset);
        let len = usize::from(get_u16(data, offset + 2));
        let value_offset = offset + ATTRIBUTE_HEADER_LEN;

        let Some(value) = data.get(value_offset..value_offset + len) else {
            ms_warn_tag!(
                Ice,
                FUNC,
                "invalid STUN packet, not enough space for the announced value of the attribute with type {kind}"
            );

            return None;
        };

        // FINGERPRINT must be the last attribute, and just it can follow MESSAGE-INTEGRITY.
        let is_misplaced = match attributes.last().map(|attribute| attribute.kind) {
            Some(FINGERPRINT) => true,
            Some(MESSAGE_INTEGRITY) => kind != FINGERPRINT,
            _ => false,
        };

        if is_misplaced {
            ms_warn_tag!(
                Ice,
                FUNC,
                "invalid STUN packet, attribute with type {kind} is not allowed after MESSAGE-INTEGRITY or FINGERPRINT"
            );

            return None;
        }

        let has_valid_len = match kind {
            USERNAME => len <= USERNAME_MAX_LEN,
            SOFTWARE => len <= SOFTWARE_MAX_LEN,
            PRIORITY | NOMINATION | NOMINATION_OLD => len == 4,
            ICE_CONTROLLING | ICE_CONTROLLED => len == 8,
            USE_CANDIDATE => len == 0,
            XOR_MAPPED_ADDRESS => {
                len == XOR_MAPPED_ADDRESS_IPV4_LEN || len == XOR_MAPPED_ADDRESS_IPV6_LEN
            }
            ERROR_CODE => len >= 4,
            MESSAGE_INTEGRITY => len == MESSAGE_INTEGRITY_LEN,
            FINGERPRINT => len == FINGERPRINT_LEN,
            // Unknown attributes are ignored.
            _ => {
                offset = value_offset + pad_to_4_bytes(len);

                continue;
            }
        };

        if !has_valid_len {
            ms_warn_tag!(
                Ice,
                FUNC,
                "invalid STUN packet, wrong length of the attribute with type {kind} ({len} bytes)"
            );

            return None;
        }

        if attributes.iter().any(|attribute| attribute.kind == kind) {
            ms_warn_tag!(
                Ice,
                FUNC,
                "invalid STUN packet, duplicated attribute with type {kind}"
            );

            return None;
        }

        attributes.push(Attribute {
            kind,
            offset,
            value,
        });
        offset = value_offset + pad_to_4_bytes(len);
    }

    Some(attributes)
}

/// STUN packet to be sent.
#[derive(Debug, Clone)]
pub(crate) struct StunPacketBuilder {
    data: Vec<u8>,
}

impl StunPacketBuilder {
    pub(crate) fn success_response(request: &StunPacket<'_>) -> Self {
        Self::new(
            StunClass::SuccessResponse,
            request.method(),
            request.transaction_id(),
        )
    }

    pub(crate) fn error_response(request: &StunPacket<'_>, code: u16, reason_phrase: &str) -> Self {
        let mut value = vec![0, 0, (code / 100) as u8, (code % 100) as u8];

        value.extend_from_slice(reason_phrase.as_bytes());

        Self::new(
            StunClass::ErrorResponse,
            request.method(),
            request.transaction_id(),
        )
        .attribute(ERROR_CODE, &value)
    }

    fn new(class: StunClass, method: u16, transaction_id: &[u8]) -> Self {
        let class = match class {
            StunClass::Request => 0x0000,
            StunClass::Indication => 0x0010,
            StunClass::SuccessResponse => 0x0100,
            StunClass::ErrorResponse => 0x0110,
        };
        let kind: u16 =
            ((method & 0x0F80) << 2) | ((method & 0x0070) << 1) | (method & 0x000F) | class;
        let mut data = Vec::with_capacity(128);

        data.extend_from_slice(&kind.to_be_bytes());
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&MAGIC_COOKIE);
        data.extend_from_slice(transaction_id);

        Self { data }
    }

    pub(crate) fn xor_mapped_address(self, address: SocketAddr) -> Self {
        let port = address.port() ^ get_u16(&MAGIC_COOKIE, 0);
        let mask = &self.data[4..FIXED_HEADER_LEN];
        let mut value = vec![0, if address.is_ipv4() { 1 } else { 2 }];

        value.extend_from_slice(&port.to_be_bytes());

        match address.ip() {
            IpAddr::V4(ip) => value.extend_from_slice(&xor::<4>(&ip.octets(), mask)),
            IpAddr::V6(ip) => value.extend_from_slice(&xor::<16>(&ip.octets(), mask)),
        }

        self.attribute(XOR_MAPPED_ADDRESS, &value)
    }

    /// Ends the packet by adding FINGERPRINT, preceded by MESSAGE-INTEGRITY if there is a password.
    pub(crate) fn protect(self, password: Option<&str>) -> Vec<u8> {
        let mut this = self;

        if let Some(password) = password {
            this.reserve_message_len(MESSAGE_INTEGRITY_LEN);

            let message_integrity = hmac_sha1(password.as_bytes(), &[&this.data]);

            this = this.attribute(MESSAGE_INTEGRITY, &message_integrity);
        }

        this.reserve_message_len(FINGERPRINT_LEN);

        let fingerprint = compute_fingerprint(&this.data);

        this.attribute(FINGERPRINT, &fingerprint.to_be_bytes()).data
    }

    fn attribute(mut self, kind: u16, value: &[u8]) -> Self {
        self.data.extend_from_slice(&kind.to_be_bytes());
        self.data
            .extend_from_slice(&(value.len() as u16).to_be_bytes());
        self.data.extend_from_slice(value);
        self.data.resize(pad_to_4_bytes(self.data.len()), 0);

        let message_len = self.data.len() - FIXED_HEADER_LEN;

        set_u16(&mut self.data, 2, message_len as u16);

        self
    }

    /// Both MESSAGE-INTEGRITY and FINGERPRINT are computed with a message length that counts them.
    fn reserve_message_len(&mut self, value_len: usize) {
        let message_len = self.data.len() - FIXED_HEADER_LEN + ATTRIBUTE_HEADER_LEN + value_len;

        set_u16(&mut self.data, 2, message_len as u16);
    }
}

fn compute_fingerprint(data: &[u8]) -> u32 {
    crc32(data) ^ FINGERPRINT_XOR
}

fn xor<const N: usize>(data: &[u8], mask: &[u8]) -> [u8; N] {
    std::array::from_fn(|i| data[i] ^ mask[i])
}

/// The Worker never sends requests.
#[cfg(test)]
impl StunPacketBuilder {
    pub(crate) fn request(method: u16) -> Self {
        Self::new(
            StunClass::Request,
            method,
            &crate::utils::crypto::random_bytes::<12>(),
        )
    }

    pub(crate) fn username(self, username: &str) -> Self {
        self.attribute(USERNAME, username.as_bytes())
    }

    pub(crate) fn priority(self, priority: u32) -> Self {
        self.attribute(PRIORITY, &priority.to_be_bytes())
    }

    pub(crate) fn ice_controlling(self, value: u64) -> Self {
        self.attribute(ICE_CONTROLLING, &value.to_be_bytes())
    }

    pub(crate) fn ice_controlled(self, value: u64) -> Self {
        self.attribute(ICE_CONTROLLED, &value.to_be_bytes())
    }

    pub(crate) fn use_candidate(self) -> Self {
        self.attribute(USE_CANDIDATE, &[])
    }

    pub(crate) fn nomination(self, nomination: u32) -> Self {
        self.attribute(NOMINATION, &nomination.to_be_bytes())
            .attribute(NOMINATION_OLD, &nomination.to_be_bytes())
    }

    /// Ends the packet without protecting it.
    pub(crate) fn build(self) -> Vec<u8> {
        self.data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Binding Request of Chrome.
    const REQUEST: [u8; 128] = [
        0x00, 0x01, 0x00, 0x6C, 0x21, 0x12, 0xA4, 0x42, 0x4A, 0x31, 0x77, 0x59, 0x41, 0x76, 0x4E,
        0x54, 0x70, 0x64, 0x4B, 0x33, 0x00, 0x06, 0x00, 0x25, 0x37, 0x38, 0x74, 0x61, 0x6C, 0x35,
        0x70, 0x63, 0x36, 0x64, 0x6B, 0x79, 0x76, 0x31, 0x72, 0x70, 0x67, 0x35, 0x36, 0x76, 0x75,
        0x61, 0x79, 0x35, 0x6A, 0x65, 0x31, 0x33, 0x63, 0x65, 0x77, 0x6D, 0x3A, 0x73, 0x33, 0x4A,
        0x67, 0x00, 0x00, 0x00, 0xC0, 0x57, 0x00, 0x04, 0x00, 0x03, 0x00, 0x0A, 0x80, 0x2A, 0x00,
        0x08, 0xDC, 0x9F, 0x43, 0x72, 0xE9, 0x1D, 0x90, 0x14, 0x00, 0x25, 0x00, 0x00, 0x00, 0x24,
        0x00, 0x04, 0x6E, 0x7D, 0x1E, 0xFF, 0x00, 0x08, 0x00, 0x14, 0xF3, 0x9A, 0x23, 0xB3, 0xA6,
        0x05, 0x4E, 0x75, 0xB3, 0x9D, 0xF2, 0x17, 0x71, 0x00, 0x18, 0x2D, 0xA7, 0x68, 0x34, 0xF8,
        0x80, 0x28, 0x00, 0x04, 0x6A, 0x37, 0x3F, 0x8C,
    ];

    const RESPONSE: [u8; 44] = [
        0x01, 0x01, 0x00, 0x18, 0x21, 0x12, 0xA4, 0x42, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
        0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x00, 0x20, 0x00, 0x14, 0x00, 0x02, 0x25, 0xC0, 0x01, 0x13,
        0xA9, 0xFA, 0x84, 0xA1, 0x03, 0x04, 0x05, 0x06, 0x8D, 0x26, 0x0A, 0x7A, 0x78, 0x38,
    ];

    #[test]
    fn parse_request() {
        let packet = StunPacket::parse(&REQUEST).unwrap();

        assert_eq!(packet.class(), StunClass::Request);
        assert!(packet.is_binding());
        assert_eq!(packet.transaction_id(), b"J1wYAvNTpdK3");
        assert_eq!(
            packet.username().unwrap(),
            b"78tal5pc6dkyv1rpg56vuay5je13cewm:s3Jg"
        );
        assert_eq!(packet.priority(), Some(1_853_693_695));
        assert_eq!(packet.ice_controlling(), Some(15_897_499_370_457_501_716));
        assert_eq!(packet.ice_controlled(), None);
        assert!(packet.has_use_candidate());
        assert_eq!(packet.nomination(), None);
        assert_eq!(packet.software(), None);
        assert_eq!(packet.xor_mapped_address(), None);
        assert_eq!(packet.error_code(), None);
        assert!(packet.has_message_integrity());
        assert!(packet.has_fingerprint());

        assert_eq!(
            packet.check_authentication(
                "78tal5pc6dkyv1rpg56vuay5je13cewm",
                "1ezk7fni4jeo5bt7ibcdk4wjl8712suw"
            ),
            AuthenticationResult::Ok
        );

        // Any change breaks the fingerprint.
        let mut wrong = REQUEST;

        wrong[30] ^= 1;
        assert!(StunPacket::parse(&wrong).is_none());
        // Truncated.
        for len in 0..REQUEST.len() {
            assert!(StunPacket::parse(&REQUEST[..len]).is_none());
        }
    }

    #[test]
    fn parse_responses() {
        let packet = StunPacket::parse(&RESPONSE).unwrap();

        assert_eq!(packet.class(), StunClass::SuccessResponse);
        assert_eq!(
            packet.xor_mapped_address(),
            Some("[2001:db8:85a3::8a2e:370:7334]:1234".parse().unwrap())
        );
        assert!(!packet.has_message_integrity());
        assert!(!packet.has_fingerprint());

        // The length must match the family.
        let mut wrong = RESPONSE;

        wrong[25] = 1;
        assert_eq!(
            StunPacket::parse(&wrong).unwrap().xor_mapped_address(),
            None
        );
    }

    #[test]
    fn build_and_parse() {
        let request = StunPacketBuilder::request(METHOD_BINDING)
            .username("œæ€å∫∂")
            .priority(987_654_321)
            .ice_controlled(12_345_678)
            .use_candidate()
            .nomination(5)
            .attribute(SOFTWARE, b"mediasoup test")
            .protect(Some("password"));
        let request = StunPacket::parse(&request).unwrap();

        assert_eq!(request.username().unwrap(), "œæ€å∫∂".as_bytes());
        assert_eq!(request.priority(), Some(987_654_321));
        assert_eq!(request.ice_controlled(), Some(12_345_678));
        assert_eq!(request.nomination(), Some(5));
        assert_eq!(request.software(), Some(&b"mediasoup test"[..]));

        for address in ["22.33.0.125:5678", "[2001:db8:85a3::8a2e:370:7334]:1234"] {
            let address = address.parse().unwrap();
            let response = StunPacketBuilder::success_response(&request)
                .xor_mapped_address(address)
                .protect(Some("qweqwe"));
            let response = StunPacket::parse(&response).unwrap();

            assert_eq!(response.class(), StunClass::SuccessResponse);
            assert_eq!(response.transaction_id(), request.transaction_id());
            assert_eq!(response.xor_mapped_address(), Some(address));
            assert_eq!(
                response.check_authentication("", "qweqwe"),
                AuthenticationResult::Ok
            );
        }

        let response =
            StunPacketBuilder::error_response(&request, 487, "Role Conflict").protect(None);
        let response = StunPacket::parse(&response).unwrap();

        assert_eq!(response.class(), StunClass::ErrorResponse);
        assert_eq!(response.error_code(), Some((487, &b"Role Conflict"[..])));
        assert!(!response.has_message_integrity());
        assert!(response.has_fingerprint());
    }

    #[test]
    fn method_and_class() {
        // NOTE: The range of the first byte leaves out methods with more than 8 bits.
        for method in [0x001, 0x003, 0x05A, 0x0FF] {
            for class in [
                StunClass::Request,
                StunClass::Indication,
                StunClass::SuccessResponse,
                StunClass::ErrorResponse,
            ] {
                let data = StunPacketBuilder::new(class, method, &[0; 12]).build();
                let packet = StunPacket::parse(&data).unwrap();

                assert_eq!((packet.class(), packet.method()), (class, method));
            }
        }
    }

    #[test]
    fn is_stun() {
        let mut data = StunPacketBuilder::new(StunClass::Request, 1, &[0; 12]).build();

        for first_byte in 0..=3 {
            data[0] = first_byte;
            assert!(StunPacket::is_stun(&data));
        }

        data[0] = 4;
        assert!(!StunPacket::is_stun(&data));
        data[0] = 0;
        assert!(!StunPacket::is_stun(&data[..19]));
        data[7] = 0x43;
        assert!(!StunPacket::is_stun(&data));
    }

    #[test]
    fn invalid_packets() {
        let packet = || StunPacketBuilder::request(METHOD_BINDING);
        // Its length exceeds the packet.
        let mut too_long = packet().username("abcd").build();

        set_u16(&mut too_long, 22, 5);

        for (data, reason) in [
            (vec![4; 20], "not a STUN packet"),
            (
                [packet().build(), vec![0; 4]].concat(),
                "message length field (0) does not match",
            ),
            (
                packet().priority(1).priority(2).build(),
                "duplicated attribute with type 36",
            ),
            (
                packet().attribute(PRIORITY, &[0; 3]).build(),
                "wrong length of the attribute with type 36 (3 bytes)",
            ),
            (
                packet().attribute(ERROR_CODE, &[0; 3]).build(),
                "wrong length of the attribute with type 9 (3 bytes)",
            ),
            (
                packet().attribute(USE_CANDIDATE, &[0]).build(),
                "wrong length of the attribute with type 37 (1 bytes)",
            ),
            (
                packet().username(&"x".repeat(513)).build(),
                "wrong length of the attribute with type 6 (513 bytes)",
            ),
            (
                packet()
                    .attribute(MESSAGE_INTEGRITY, &[0; 20])
                    .priority(1)
                    .build(),
                "attribute with type 36 is not allowed after MESSAGE-INTEGRITY",
            ),
            (
                StunPacketBuilder {
                    data: packet().protect(None),
                }
                .attribute(0xC057, &[])
                .build(),
                "attribute with type 49239 is not allowed after MESSAGE-INTEGRITY",
            ),
            (
                too_long,
                "not enough space for the announced value of the attribute with type 6",
            ),
            (
                packet().attribute(FINGERPRINT, &[0; 4]).build(),
                "computed fingerprint value does not match",
            ),
        ] {
            let logs = crate::logger::capture_logs(|| assert!(StunPacket::parse(&data).is_none()));

            assert!(
                logs.len() == 1 && logs[0].contains(reason),
                "{reason}: {logs:?}"
            );
        }
    }

    #[test]
    fn check_authentication() {
        use AuthenticationResult::{BadMessage, Ok, Unauthorized};

        let request = StunPacketBuilder::request(METHOD_BINDING)
            .username("abc:xyz")
            .protect(Some("password"));
        let request = StunPacket::parse(&request).unwrap();

        for (username_fragment, password, result) in [
            ("abc", "password", Ok),
            ("abc", "wrong", Unauthorized),
            ("ab", "password", Unauthorized),
            ("abc:xyz", "password", Unauthorized),
            ("abc:xyz:qwe", "password", Unauthorized),
            ("xyz", "password", Unauthorized),
            ("", "password", BadMessage),
        ] {
            assert_eq!(
                request.check_authentication(username_fragment, password),
                result,
                "{username_fragment} {password}"
            );
        }

        for data in [
            StunPacketBuilder::request(METHOD_BINDING)
                .username("abc:xyz")
                .protect(None),
            StunPacketBuilder::request(METHOD_BINDING).protect(Some("password")),
        ] {
            assert_eq!(
                StunPacket::parse(&data)
                    .unwrap()
                    .check_authentication("abc", "password"),
                BadMessage
            );
        }
    }

    #[test]
    fn random_data_does_not_panic() {
        for _ in 0..20_000 {
            let mut data = REQUEST.to_vec();
            let random = crate::utils::crypto::random_bytes::<8>();

            // Leave out the fingerprint so that wrong packets are not discarded because of it.
            data.truncate(FIXED_HEADER_LEN + usize::from(random[0] % 25) * 4);
            set_u16(&mut data, 2, 0);

            for pair in random[1..].as_chunks::<2>().0 {
                let offset = 20 + usize::from(pair[0]);

                if let Some(byte) = data.get_mut(offset) {
                    *byte = pair[1];
                }
            }

            let message_len = data.len() - FIXED_HEADER_LEN;

            set_u16(&mut data, 2, message_len as u16);

            if let Some(packet) = StunPacket::parse(&data) {
                packet.check_authentication("a", "b");
                packet.xor_mapped_address();
                packet.error_code();
                packet.nomination();
            }
        }
    }

    /// Binding Error Response.
    const ERROR_RESPONSE: [u8; 108] = [
        0x01, 0x11, 0x00, 0x58, 0x21, 0x12, 0xA4, 0x42, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
        0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x00, 0x06, 0x00, 0x0F, 0xC5, 0x93, 0xC3, 0xA6, 0xE2, 0x82,
        0xAC, 0xC3, 0xA5, 0xE2, 0x88, 0xAB, 0xE2, 0x88, 0x82, 0x00, 0x80, 0x29, 0x00, 0x08, 0x00,
        0x00, 0x00, 0x00, 0x00, 0xBC, 0x61, 0x4E, 0x80, 0x22, 0x00, 0x0E, 0x6D, 0x65, 0x64, 0x69,
        0x61, 0x73, 0x6F, 0x75, 0x70, 0x20, 0x74, 0x65, 0x73, 0x74, 0x00, 0x00, 0x00, 0x09, 0x00,
        0x1F, 0x00, 0x00, 0x04, 0x38, 0x53, 0x6F, 0x6D, 0x65, 0x74, 0x68, 0x69, 0x6E, 0x67, 0x20,
        0x66, 0x61, 0x69, 0x6C, 0x65, 0x64, 0x20, 0xCE, 0xA9, 0xE2, 0x88, 0x91, 0xC2, 0xA9, 0x20,
        0x3A, 0x29, 0x00,
    ];

    #[test]
    fn captured_packets_are_built_equally() {
        let packet = StunPacket::parse(&ERROR_RESPONSE).unwrap();
        let reason = "Something failed Ω∑© :)";

        assert_eq!(packet.class(), StunClass::ErrorResponse);
        assert_eq!(packet.username(), Some("œæ€å∫∂".as_bytes()));
        assert_eq!(packet.ice_controlled(), Some(12_345_678));
        assert_eq!(packet.software(), Some(&b"mediasoup test"[..]));
        assert_eq!(packet.error_code(), Some((456, reason.as_bytes())));
        assert_eq!(
            StunPacketBuilder::new(
                StunClass::ErrorResponse,
                METHOD_BINDING,
                packet.transaction_id()
            )
            .username("œæ€å∫∂")
            .ice_controlled(12_345_678)
            .attribute(SOFTWARE, b"mediasoup test")
            .attribute(ERROR_CODE, &[&[0, 0, 4, 56], reason.as_bytes()].concat())
            .build(),
            ERROR_RESPONSE
        );

        let packet = StunPacket::parse(&RESPONSE).unwrap();

        assert_eq!(
            StunPacketBuilder::success_response(&packet)
                .xor_mapped_address(packet.xor_mapped_address().unwrap())
                .build(),
            RESPONSE
        );

        // Not a code that exists.
        let reason = "UPPS UNKNOWN ERROR 😊";
        let response = StunPacketBuilder::error_response(&packet, 666, reason).protect(None);

        assert_eq!(
            StunPacket::parse(&response).unwrap().error_code(),
            Some((666, reason.as_bytes()))
        );
    }
}
