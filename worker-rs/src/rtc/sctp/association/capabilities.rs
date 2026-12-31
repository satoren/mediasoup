//! Extensions and number of streams supported by both peers.

use crate::rtc::sctp::options::SctpOptions;
use crate::rtc::sctp::packet::chunk::{chunk_type, InitChunk};
use crate::rtc::sctp::packet::parameter::Parameter;
use crate::rtc::sctp::types::ZeroChecksumMethod;
use std::cmp::min;

/// What the peer announces in its INIT or INIT-ACK chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Capabilities {
    pub(super) max_outbound_streams: u16,
    pub(super) max_inbound_streams: u16,
    pub(super) partial_reliability: bool,
    pub(super) message_interleaving: bool,
    pub(super) re_config: bool,
    pub(super) zero_checksum_method: ZeroChecksumMethod,
}

impl Capabilities {
    pub(super) fn from_init_chunk(chunk: &InitChunk<'_>) -> Self {
        // Only the first parameter of each type is taken into account.
        let supported_extensions = chunk
            .parameters
            .iter()
            .find_map(|parameter| match parameter {
                Parameter::SupportedExtensions(chunk_types) => Some(*chunk_types),
                _ => None,
            })
            .unwrap_or_default();
        let supports = |chunk_type| supported_extensions.contains(&chunk_type);

        Self {
            max_outbound_streams: chunk.number_of_outbound_streams,
            max_inbound_streams: chunk.number_of_inbound_streams,
            partial_reliability: supports(chunk_type::FORWARD_TSN)
                || chunk.parameters.contains(&Parameter::ForwardTsnSupported),
            message_interleaving: supports(chunk_type::I_DATA)
                && supports(chunk_type::I_FORWARD_TSN),
            re_config: supports(chunk_type::RE_CONFIG),
            zero_checksum_method: chunk
                .parameters
                .iter()
                .find_map(|parameter| match parameter {
                    Parameter::ZeroChecksumAcceptable(method) => Some(*method),
                    _ => None,
                })
                .unwrap_or_default(),
        }
    }
}

/// What both peers support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NegotiatedCapabilities {
    pub(super) max_outbound_streams: u16,
    pub(super) max_inbound_streams: u16,
    pub(super) partial_reliability: bool,
    pub(super) message_interleaving: bool,
    pub(super) re_config: bool,
    pub(super) zero_checksum: bool,
}

impl NegotiatedCapabilities {
    pub(super) fn new(options: &SctpOptions, remote: &Capabilities) -> Self {
        Self {
            max_outbound_streams: min(
                options.announced_max_outbound_streams,
                remote.max_inbound_streams,
            ),
            max_inbound_streams: min(
                options.announced_max_inbound_streams,
                remote.max_outbound_streams,
            ),
            partial_reliability: options.enable_partial_reliability && remote.partial_reliability,
            message_interleaving: options.enable_message_interleaving
                && remote.message_interleaving,
            re_config: remote.re_config,
            zero_checksum: options.zero_checksum_method != ZeroChecksumMethod::None
                && options.zero_checksum_method == remote.zero_checksum_method,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announced(parameters: Vec<Parameter<'_>>) -> Capabilities {
        Capabilities::from_init_chunk(&InitChunk {
            initiate_tag: 1,
            a_rwnd: 1,
            number_of_outbound_streams: 100,
            number_of_inbound_streams: 200,
            initial_tsn: 1,
            parameters,
        })
    }

    #[test]
    fn announced_capabilities() {
        let none = Capabilities {
            max_outbound_streams: 100,
            max_inbound_streams: 200,
            ..Default::default()
        };

        assert_eq!(announced(vec![]), none);
        assert_eq!(
            announced(vec![
                Parameter::SupportedExtensions(&[0x82, 0xC0, 0x40, 0xC2]),
                Parameter::ZeroChecksumAcceptable(ZeroChecksumMethod::SctpOverDtls),
            ]),
            Capabilities {
                partial_reliability: true,
                message_interleaving: true,
                re_config: true,
                zero_checksum_method: ZeroChecksumMethod::SctpOverDtls,
                ..none
            }
        );
        // Message interleaving needs both chunks.
        for chunk_type in [0x40, 0xC2] {
            assert_eq!(
                announced(vec![Parameter::SupportedExtensions(&[chunk_type])]),
                none
            );
        }
        assert_eq!(
            announced(vec![Parameter::ForwardTsnSupported]),
            Capabilities {
                partial_reliability: true,
                ..none
            }
        );
    }

    #[test]
    fn negotiation() {
        let remote = Capabilities {
            max_outbound_streams: 100,
            max_inbound_streams: 2000,
            partial_reliability: true,
            message_interleaving: true,
            re_config: true,
            zero_checksum_method: ZeroChecksumMethod::SctpOverDtls,
        };
        let options = SctpOptions {
            announced_max_outbound_streams: 1000,
            announced_max_inbound_streams: 1000,
            zero_checksum_method: ZeroChecksumMethod::SctpOverDtls,
            ..Default::default()
        };
        let all = NegotiatedCapabilities {
            max_outbound_streams: 1000,
            max_inbound_streams: 100,
            partial_reliability: true,
            message_interleaving: true,
            re_config: true,
            zero_checksum: true,
        };

        assert_eq!(NegotiatedCapabilities::new(&options, &remote), all);
        assert_eq!(
            NegotiatedCapabilities::new(
                &SctpOptions {
                    enable_partial_reliability: false,
                    enable_message_interleaving: false,
                    zero_checksum_method: ZeroChecksumMethod::TrustedNetwork,
                    ..options.clone()
                },
                &remote
            ),
            NegotiatedCapabilities {
                partial_reliability: false,
                message_interleaving: false,
                zero_checksum: false,
                ..all
            }
        );
        assert_eq!(
            NegotiatedCapabilities::new(
                &options,
                &Capabilities {
                    max_outbound_streams: 100,
                    max_inbound_streams: 2000,
                    ..Default::default()
                }
            ),
            NegotiatedCapabilities {
                partial_reliability: false,
                message_interleaving: false,
                re_config: false,
                zero_checksum: false,
                ..all
            }
        );
        // `None` is not a method, even if both have it.
        assert!(
            !NegotiatedCapabilities::new(&SctpOptions::default(), &Capabilities::default())
                .zero_checksum
        );
    }
}
