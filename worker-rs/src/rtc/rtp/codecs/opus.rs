//! Opus payload.

use super::{EncodingContext, Processed};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PayloadDescriptor {
    pub(crate) stereo: bool,
    /// Number and kind of frames in the packet.
    pub(crate) code: u8,
    pub(crate) is_dtx: bool,
}

impl PayloadDescriptor {
    pub(crate) fn parse(data: &[u8]) -> Option<Self> {
        let toc = *data.first()?;
        let code = toc & 0x03;
        let is_dtx = match (code, data.len()) {
            // Just the TOC byte.
            (0 | 1, len) => len == 1,
            // Not valid as per spec.
            (_, 1) => return None,
            // The only valid packet with 2 bytes is the one with 2 empty frames.
            (2, len) => len == 2,
            _ => false,
        };

        Some(Self {
            stereo: toc & 0x04 != 0,
            code,
            is_dtx,
        })
    }

    pub(super) fn process(&self, context: &EncodingContext) -> Option<Processed> {
        (!self.is_dtx || !context.is_dtx_ignored()).then(Processed::default)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{CodecKind, EncodingContextParams};
    use super::*;

    #[test]
    fn dtx() {
        let is_dtx =
            |data: &[u8]| PayloadDescriptor::parse(data).map(|descriptor| descriptor.is_dtx);

        assert_eq!(is_dtx(&[]), None);

        for (code, expected) in [
            (0, [Some(true), Some(false), Some(false)]),
            (1, [Some(true), Some(false), Some(false)]),
            (2, [None, Some(true), Some(false)]),
            (3, [None, Some(false), Some(false)]),
        ] {
            assert_eq!(
                [1, 2, 3].map(|len| is_dtx(&[code, 0, 0][..len])),
                expected,
                "code {code}"
            );
        }

        let mut context = EncodingContext::new(CodecKind::Opus, EncodingContextParams::default());
        let descriptor = PayloadDescriptor::parse(&[0x04]).unwrap();

        assert!(descriptor.stereo);
        assert!(descriptor.process(&context).is_some());
        context.set_ignore_dtx(true);
        assert!(descriptor.process(&context).is_none());
    }
}
