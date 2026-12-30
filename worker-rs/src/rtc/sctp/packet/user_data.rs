//! Data carried by a DATA or I-DATA chunk.

/// Message or fragment of it. `P` is the payload, which is owned unless specified.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct UserData<P = Vec<u8>> {
    pub(crate) stream_id: u16,
    /// Stream sequence number, only used in DATA chunks.
    pub(crate) ssn: u16,
    /// Message identifier, only used in I-DATA chunks.
    pub(crate) mid: u32,
    /// Fragment sequence number, only used in I-DATA chunks.
    pub(crate) fsn: u32,
    /// Payload protocol identifier. I-DATA chunks just have it in the first fragment.
    pub(crate) ppid: u32,
    pub(crate) payload: P,
    pub(crate) is_beginning: bool,
    pub(crate) is_end: bool,
    pub(crate) is_unordered: bool,
}

impl<P: AsRef<[u8]>> UserData<P> {
    fn with_payload<Q>(&self, payload: Q) -> UserData<Q> {
        UserData {
            stream_id: self.stream_id,
            ssn: self.ssn,
            mid: self.mid,
            fsn: self.fsn,
            ppid: self.ppid,
            payload,
            is_beginning: self.is_beginning,
            is_end: self.is_end,
            is_unordered: self.is_unordered,
        }
    }

    pub(crate) fn to_owned_payload(&self) -> UserData {
        self.with_payload(self.payload.as_ref().to_vec())
    }

    pub(crate) fn as_borrowed(&self) -> UserData<&[u8]> {
        self.with_payload(self.payload.as_ref())
    }
}
