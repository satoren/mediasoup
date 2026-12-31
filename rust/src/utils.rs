//! Utils.

use base64::prelude::*;
use mediasoup_worker::types::DataMessage;
use std::borrow::Cow;

/// Generates a random RTCP CNAME as RFC 7022 recommends: 96 random bits encoded in Base64 (16
/// characters).
pub(crate) fn generate_cname() -> String {
    let mut bytes = [0_u8; 12];

    getrandom::fill(&mut bytes).expect("Failed to generate random bytes");

    BASE64_STANDARD.encode(bytes)
}

/// Returns the SCTP PPID and the payload to send for the given message. If no PPID is given, the
/// WebRTC DataChannel one for the message is used.
pub(crate) fn data_message_ppid_and_payload<'a>(
    message: impl DataMessage<'a>,
    ppid: Option<u32>,
) -> (u32, Cow<'a, [u8]>) {
    let (payload, default_ppid) = message.into_payload_and_default_ppid();
    let ppid = ppid.unwrap_or(default_ppid);

    // Ensure we honor PPIDs.
    let payload = match ppid {
        56 => Cow::Borrowed(&b" "[..]),
        57 => Cow::Borrowed(&[0_u8][..]),
        _ => payload,
    };

    (ppid, payload)
}
