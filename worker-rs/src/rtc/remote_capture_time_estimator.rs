//! Local instant at which the media of a remote sender was captured.

use crate::logger::{ms_debug_tag, ms_warn_tag};
use crate::rtc::remote_clock_offset_estimator::RemoteClockOffsetEstimator;

const MS_CLASS: &str = "RTC::RemoteCaptureTimeEstimator";

/// How long a sender that negotiated 'abs-capture-time' may go without sending it.
const ABS_CAPTURE_TIME_TIMEOUT_US: i64 = 5_000_000;

/// Where the capture time is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CaptureTimeSource {
    AbsCaptureTime,
    SenderReport,
}

/// An instance must be shared by all RTP streams with the same CNAME, and all of them must use the
/// same source since their errors differ. The source moves from 'abs-capture-time' to Sender Report
/// if some Producer did not negotiate it or if it is never received, and it never moves back.
#[derive(Debug, Default)]
pub(crate) struct RemoteCaptureTimeEstimator {
    clock_offset_estimator: RemoteClockOffsetEstimator,
    source: Option<CaptureTimeSource>,
    first_packet_us: Option<i64>,
    /// Whether any stream of this sender has ever carried it.
    abs_capture_time_received: bool,
}

impl RemoteCaptureTimeEstimator {
    /// Takes into account a Producer of this sender.
    pub(crate) fn update_source(&mut self, abs_capture_time_negotiated: bool) {
        if self.source == Some(CaptureTimeSource::SenderReport) {
            if abs_capture_time_negotiated {
                ms_warn_tag!(
                    Rtcp,
                    "UpdateSource",
                    "cannot move capture instant source back to abs-capture-time"
                );
            }

            return;
        }

        let source = if abs_capture_time_negotiated {
            CaptureTimeSource::AbsCaptureTime
        } else {
            CaptureTimeSource::SenderReport
        };

        self.source = Some(source);

        ms_debug_tag!(
            Rtcp,
            "UpdateSource",
            "capture instant source set to {source:?}"
        );
    }

    /// `None` until the first Producer has been taken into account.
    #[cfg(test)]
    pub(crate) fn source(&self) -> Option<CaptureTimeSource> {
        self.source
    }

    /// A Sender Report was received in any RTP stream of this sender. See
    /// [`RemoteClockOffsetEstimator::add_sender_report()`].
    pub(crate) fn sender_report_received(
        &mut self,
        remote_ntp_us: i64,
        received_at_us: i64,
        rtt_us: Option<i64>,
    ) {
        self.clock_offset_estimator
            .add_sender_report(remote_ntp_us, received_at_us, rtt_us);
    }

    pub(crate) fn clock_offset_us(&self) -> Option<i64> {
        self.clock_offset_estimator.offset_us()
    }

    /// Capture time in the local monotonic clock, or `None` if it cannot be told yet.
    ///
    /// `stream_has_abs_capture_time` tells whether the RTP stream has ever carried the extension.
    /// `remote_capture_us` must return the capture time of the packet in the remote clock out of the
    /// given source.
    pub(crate) fn local_capture_us(
        &mut self,
        stream_has_abs_capture_time: bool,
        now_us: i64,
        remote_capture_us: impl FnOnce(CaptureTimeSource) -> Option<i64>,
    ) -> Option<i64> {
        if self.source == Some(CaptureTimeSource::AbsCaptureTime) {
            self.may_fall_back_to_sender_report(stream_has_abs_capture_time, now_us);
        }

        self.clock_offset_estimator
            .remote_us_to_local_us(remote_capture_us(self.source?)?)
    }

    fn may_fall_back_to_sender_report(&mut self, stream_has_abs_capture_time: bool, now_us: i64) {
        self.abs_capture_time_received |= stream_has_abs_capture_time;

        if self.abs_capture_time_received {
            return;
        }

        let first_packet_us = *self.first_packet_us.get_or_insert(now_us);

        if now_us - first_packet_us < ABS_CAPTURE_TIME_TIMEOUT_US {
            return;
        }

        ms_warn_tag!(
            Rtcp,
            "MayFallBackToSenderReport",
            "abs-capture-time negotiated but never received, reading the capture instant from Sender Reports instead"
        );

        self.source = Some(CaptureTimeSource::SenderReport);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REMOTE_BASE_US: i64 = 3_976_000_000_000_000;
    const LOCAL_BASE_US: i64 = 1_000_000_000;

    #[test]
    fn source_never_moves_back() {
        use CaptureTimeSource::{AbsCaptureTime, SenderReport};

        for (negotiated, source) in [
            (&[][..], None),
            (&[true][..], Some(AbsCaptureTime)),
            (&[false][..], Some(SenderReport)),
            (&[true, false][..], Some(SenderReport)),
            (&[false, true, true][..], Some(SenderReport)),
        ] {
            let mut estimator = RemoteCaptureTimeEstimator::default();

            for negotiated in negotiated {
                estimator.update_source(*negotiated);
            }

            assert_eq!(estimator.source(), source);
        }
    }

    #[test]
    fn fall_back_if_the_extension_is_never_received() {
        let mut now_us = LOCAL_BASE_US;

        for received in [false, true] {
            let mut estimator = RemoteCaptureTimeEstimator::default();

            estimator.update_source(true);
            now_us += 60_000_000;

            for elapsed_us in [0, 4_999_999] {
                assert_eq!(
                    estimator.local_capture_us(received, now_us + elapsed_us, |_| None),
                    None
                );
                assert_eq!(estimator.source(), Some(CaptureTimeSource::AbsCaptureTime));
            }

            // NOTE: Other streams of the sender do not matter.
            estimator.local_capture_us(false, now_us + 5_000_000, |_| None);
            assert_eq!(
                estimator.source() == Some(CaptureTimeSource::AbsCaptureTime),
                received
            );
        }
    }

    #[test]
    fn capture_time_is_translated() {
        let mut estimator = RemoteCaptureTimeEstimator::default();
        let from_sender_report = |source| {
            (source == CaptureTimeSource::SenderReport).then_some(REMOTE_BASE_US + 3_000_000)
        };

        // Without source yet.
        assert_eq!(
            estimator.local_capture_us(true, LOCAL_BASE_US, |_| Some(REMOTE_BASE_US)),
            None
        );
        estimator.update_source(true);

        for idx in 0..3 {
            let elapsed_us = idx * 1_000_000;

            assert_eq!(estimator.clock_offset_us(), None);
            estimator.sender_report_received(
                REMOTE_BASE_US + elapsed_us,
                LOCAL_BASE_US + elapsed_us,
                None,
            );
        }

        // Sender Reports are not used while the source is 'abs-capture-time'.
        assert_eq!(
            estimator.local_capture_us(false, LOCAL_BASE_US, from_sender_report),
            None
        );
        estimator.update_source(false);
        assert_eq!(
            estimator.local_capture_us(false, LOCAL_BASE_US, from_sender_report),
            Some(LOCAL_BASE_US + 3_000_000)
        );
    }
}
