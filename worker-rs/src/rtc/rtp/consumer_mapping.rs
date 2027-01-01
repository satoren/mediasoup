//! Turns the payload types and header extension ids of the Router into the ones of a Consumer.

use super::packet::Packet;
use super::parameters::{ExtensionMapping, RtpParameters};
use super::red;
use crate::rtc::producer::mapped_extension_id;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConsumerMapping {
    /// Payload types of the Router and of the Consumer. Empty if they are the same ones.
    payload_types: Vec<(u8, u8)>,
    /// Payload types that audio RED has in the Router.
    red_payload_types: Vec<u8>,
    /// `None` if they have the ids of the Router.
    extensions: Option<ExtensionMapping>,
}

impl ConsumerMapping {
    /// `payload_types` are pairs with the ones of the Router and of the Consumer. `None` if there is
    /// nothing to replace.
    pub(crate) fn new(parameters: &RtpParameters, payload_types: &[(u8, u8)]) -> Option<Self> {
        let replaces_extensions = parameters
            .header_extensions
            .iter()
            .any(|extension| extension.id != mapped_extension_id::id(extension.uri));
        let replaces_payload_types = payload_types.iter().any(|(from, to)| from != to);

        if !replaces_extensions && !replaces_payload_types {
            return None;
        }

        let payload_types = if replaces_payload_types {
            payload_types.to_vec()
        } else {
            Vec::new()
        };
        let red_payload_types = payload_types
            .iter()
            .filter(|(_, to)| {
                parameters
                    .codecs
                    .iter()
                    .any(|codec| codec.payload_type == *to && codec.mime_type.is_audio_red())
            })
            .map(|(from, _)| *from)
            .collect();

        Some(Self {
            payload_types,
            red_payload_types,
            extensions: replaces_extensions
                .then(|| ExtensionMapping::new(&parameters.header_extensions)),
        })
    }

    pub(crate) fn extensions(&self) -> Option<ExtensionMapping> {
        self.extensions
    }

    /// The packet must not be RTX encoded yet.
    pub(crate) fn apply(&self, packet: &mut Packet) {
        if self.red_payload_types.contains(&packet.payload_type()) {
            // NOTE: It never fails, since the Producer already checked that the payload is valid.
            let _ = red::map_payload_types(packet.payload_mut(), |payload_type| {
                Some(self.payload_type(payload_type))
            });
        }

        packet.set_payload_type(self.payload_type(packet.payload_type()));

        if let Some(extensions) = &self.extensions {
            packet.replace_extension_ids(extensions);
        }
    }

    fn payload_type(&self, payload_type: u8) -> u8 {
        self.payload_types
            .iter()
            .find(|(from, _)| *from == payload_type)
            .map_or(payload_type, |(_, to)| *to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol;
    use crate::rtc::rtp::packet::Extension;
    use crate::rtc::rtp::parameters::tests::codec;
    use crate::rtc::rtp::parameters::RtpHeaderExtensionUri as Uri;
    use crate::types;

    fn parameters(codecs: &[(&str, u8)], extensions: &[(Uri, u8)]) -> RtpParameters {
        RtpParameters::new(protocol::RtpParameters {
            codecs: codecs
                .iter()
                .map(|(mime_type, payload_type)| codec(mime_type, *payload_type))
                .collect(),
            header_extensions: extensions
                .iter()
                .map(|(uri, id)| types::RtpHeaderExtensionParameters {
                    uri: *uri,
                    id: *id,
                    encrypt: None,
                    parameters: Default::default(),
                })
                .collect(),
            encodings: vec![types::RtpEncodingParameters::default()],
            rtcp: types::RtcpParameters {
                cname: Some("cname".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn there_is_no_mapping_if_nothing_changes() {
        let parameters = parameters(
            &[("video/VP8", 100)],
            &[(Uri::Mid, mapped_extension_id::MID)],
        );

        assert_eq!(ConsumerMapping::new(&parameters, &[(100, 100)]), None);
        assert_eq!(ConsumerMapping::new(&parameters, &[]), None);
    }

    #[test]
    fn ids_and_payload_types_are_replaced() {
        // The ids are swapped, and one of the extensions is not negotiated.
        let parameters = parameters(
            &[("audio/red", 63), ("audio/opus", 111)],
            &[
                (Uri::Mid, mapped_extension_id::TRANSPORT_WIDE_CC_01),
                (Uri::TransportWideCcDraft01, mapped_extension_id::MID),
            ],
        );
        let mapping = ConsumerMapping::new(&parameters, &[(101, 63), (100, 111)]).unwrap();
        let mut packet = Packet::new();

        packet.set_payload_type(101);
        packet.set_marker(true);
        assert!(packet.set_extensions(&[
            Extension {
                uri: Uri::Mid,
                id: mapped_extension_id::MID,
                value: &[0; 8],
            },
            Extension {
                uri: Uri::AbsSendTime,
                id: mapped_extension_id::ABS_SEND_TIME,
                value: &[7; 3],
            },
            Extension {
                uri: Uri::TransportWideCcDraft01,
                id: mapped_extension_id::TRANSPORT_WIDE_CC_01,
                value: &[1, 2],
            },
        ]));
        assert!(packet.set_payload(&red::tests::red(&[(100, &[1]), (100, &[2])])));
        mapping.apply(&mut packet);
        assert!(packet.update_mid("mid"));
        assert!(packet.update_transport_wide_cc01(0x0304));
        assert!(!packet.update_abs_send_time(1));

        let packet = Packet::parse(packet.data().to_vec()).unwrap();

        assert_eq!(packet.payload_type(), 63);
        assert!(packet.has_marker());
        assert_eq!(
            packet.payload(),
            red::tests::red(&[(111, &[1]), (111, &[2])])
        );
        assert_eq!(
            packet.extension(mapped_extension_id::TRANSPORT_WIDE_CC_01),
            Some(&b"mid"[..])
        );
        assert_eq!(
            packet.extension(mapped_extension_id::MID),
            Some(&[3, 4][..])
        );
        assert_eq!(packet.extension(mapped_extension_id::ABS_SEND_TIME), None);
    }
}
