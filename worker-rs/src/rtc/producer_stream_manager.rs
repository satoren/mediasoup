//! Decides what packets of the streams of a Producer are sent to a Consumer, and which layers.

mod pipe;
mod simple;
mod simulcast;
mod svc;

use crate::rtc::consumer_types::VideoLayers;
use crate::rtc::rtp::codecs::{Encoder, EncodingContext, PayloadDescriptorHandlers, Processed};
use crate::rtc::rtp::packet::Packet;
use crate::rtc::rtp::parameters::MediaKind;
use pipe::PipeProducerStreamManager;
use simple::{SimpleProducerStreamManager, SingleStreamBitrates};
use simulcast::SimulcastProducerStreamManager;
use std::collections::VecDeque;
use std::ops::RangeInclusive;
use svc::SvcProducerStreamManager;

/// Received stream of a Producer.
pub(crate) trait ProducerStream {
    /// 0 if the stream is dead.
    fn score(&self) -> u8;

    /// Without it the score of an inactive stream means nothing.
    fn has_rtp_inactivity_check(&self) -> bool;

    fn clock_rate(&self) -> u32;

    fn spatial_layers(&self) -> u8;

    fn temporal_layers(&self) -> u8;

    /// Highest RTP timestamp.
    fn max_packet_ts(&self) -> u32;

    /// Instant in which the media with the given RTP timestamp was captured, in the clock of the remote
    /// sender, according to the 'abs-capture-time' extension.
    fn remote_capture_at_us_from_abs_capture_time(&self, timestamp: u32) -> Option<i64>;

    /// Same but according to the RTCP Sender Reports.
    fn remote_capture_at_us_from_sender_report(&self, timestamp: u32) -> Option<i64>;

    /// Received bitrate, in bps, of all the temporal layers of the given spatial layer.
    fn spatial_layer_bitrate(&self, now_us: i64, spatial_layer: u8) -> i64;

    /// Bitrate of just the given layer.
    fn temporal_layer_bitrate(&self, now_us: i64, spatial_layer: u8, temporal_layer: u8) -> i64;

    /// Bitrate needed to send the given layers through a Transport that adds `packet_overhead` bytes to
    /// every packet. That is what the available bitrate must be compared with.
    fn sent_bitrate(
        &self,
        now_us: i64,
        spatial_layers: RangeInclusive<u8>,
        temporal_layers: RangeInclusive<u8>,
        packet_overhead: usize,
    ) -> i64;

    /// Same but of all the layers, and if there is just a key frame yet it is not taken as if more of them followed.
    /// That would be much more than what the stream really takes, so a video without layers could be stopped.
    fn known_sent_bitrate(&self, now_us: i64, packet_overhead: usize) -> i64;

    /// Bitrate that the last key frame takes by itself, even if it was received long ago. 0 if there has been none.
    fn key_frame_bitrate(&self, packet_overhead: usize) -> i64;
}

/// Streams that the Producer is receiving.
pub(crate) trait ProducerStreams {
    type Stream: ProducerStream;

    fn stream(&self, mapped_ssrc: u32) -> Option<&Self::Stream>;
}

/// Current state of what surrounds the manager, given in every call that needs it.
#[derive(Debug)]
pub(crate) struct ConsumerState<'a, S> {
    pub(crate) streams: &'a S,
    /// Whether the Transport is connected and neither the Consumer nor the Producer are paused.
    pub(crate) is_active: bool,
    pub(crate) now_us: i64,
}

impl<S> Clone for ConsumerState<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S> Copy for ConsumerState<'_, S> {}

/// State of the stream sent to the endpoint.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SentState {
    /// Whether the packet with the highest sequence number has the marker bit.
    pub(crate) last_packet_has_marker: bool,
    pub(crate) clock_rate: u32,
    /// Highest RTP timestamp.
    pub(crate) max_packet_ts: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProducerStreamManagerEvent {
    /// Request a key frame of the stream with this mapped SSRC.
    KeyFrameRequested(u32),
    /// The bitrate must be allocated again.
    NeedBitrateChange,
    LayersChanged,
    /// Discard the packets stored because of [`ProcessResult::Buffer`].
    ClearRetransmissionBuffer,
    Score,
}

/// What to do with a packet. If there is a `sync_seq`, the manager of sequence numbers must be synced
/// with it before anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessResult {
    Forward(Forward),
    /// Do not send it, and tell about it to the manager of sequence numbers.
    Drop {
        sync_seq: Option<u16>,
        /// The temporal layer may change in frames that are not sent.
        temporal_layer_changed: bool,
    },
    /// Do not send it. It does not belong to the stream being sent.
    SilentDrop,
    /// Store it, since it may belong to a key frame whose first packet has not arrived yet.
    Buffer,
}

impl ProcessResult {
    const DROP: Self = Self::Drop {
        sync_seq: None,
        temporal_layer_changed: false,
    };
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Forward {
    pub(crate) sync_seq: Option<u16>,
    /// To be subtracted from the RTP timestamp.
    pub(crate) ts_offset: u32,
    pub(crate) marker: bool,
    pub(crate) spatial_layer_switched: bool,
    pub(crate) temporal_layer_changed: bool,
    /// Packets stored because of [`ProcessResult::Buffer`] must be sent after this one.
    pub(crate) send_buffered_packets: bool,
    /// Needed to retransmit the packet.
    pub(crate) encoder: Option<Encoder>,
}

/// One of the points at which a Consumer may run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BitrateOption {
    /// Its cost in bps.
    pub(crate) bitrate: i64,
    /// None at all if nothing is sent.
    pub(crate) layers: VideoLayers,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BitrateOptions {
    /// Never empty. The least preferred one goes first.
    pub(crate) options: Vec<BitrateOption>,
    /// Index of the one in use. `None` if none was given yet.
    pub(crate) current_option: Option<usize>,
    /// Whether there are layers to be sent, even if they are not an option anymore.
    pub(crate) is_sending: bool,
    /// Whether the spatial layer of the lowest option that sends something is the one being sent, so going
    /// on with it needs no key frame.
    pub(crate) can_keep_sending: bool,
    /// Whether the alternative to sending it is not to send anything. That is too much for an estimate that may be low
    /// just for a moment, so there must be other signs of congestion to stop it, or not to start it.
    pub(crate) is_all_or_nothing: bool,
    /// Whether it is so because of the bitrate.
    pub(crate) is_stopped: bool,
}

impl BitrateOptions {
    /// Without layers to choose, the bitrate being sent is the only option.
    fn single(bitrate: i64) -> Self {
        Self {
            options: vec![BitrateOption {
                bitrate,
                layers: VideoLayers::NONE,
            }],
            current_option: Some(0),
            is_sending: false,
            can_keep_sending: false,
            is_all_or_nothing: false,
            is_stopped: false,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ProducerStreamManagerParams {
    /// Mapped SSRC of each consumable encoding.
    pub(crate) mapped_ssrcs: Vec<u32>,
    pub(crate) kind: MediaKind,
    /// Whether key frames can be told in the codec.
    pub(crate) key_frame_supported: bool,
    pub(crate) preferred_layers: VideoLayers,
}

/// What all the managers have.
#[derive(Debug)]
struct Common {
    params: ProducerStreamManagerParams,
    /// Whether there is a bitrate allocation. If so it chooses the layers. Otherwise nobody would do it,
    /// so the manager applies the best ones.
    bwe_managed: bool,
    /// Whether the bitrate of the link is known from the feedback of the remote side.
    bitrate_measured: bool,
    /// Whether the bitrate allocation gave any option.
    bitrate_allocated: bool,
    /// Whether to do it once connected, unless there are layers.
    requests_key_frames: bool,
    events: VecDeque<ProducerStreamManagerEvent>,
}

#[derive(Debug)]
enum Strategy {
    Simple(SimpleProducerStreamManager),
    Simulcast(SimulcastProducerStreamManager),
    Svc(SvcProducerStreamManager),
    Pipe(PipeProducerStreamManager),
}

/// It must be polled after calling any method that takes `&mut self`.
#[derive(Debug)]
pub(crate) struct ProducerStreamManager {
    common: Common,
    strategy: Strategy,
}

impl ProducerStreamManager {
    /// For a single stream without layers.
    pub(crate) fn new_simple(
        params: ProducerStreamManagerParams,
        encoding_context: Option<EncodingContext>,
    ) -> Self {
        Self::new(
            params,
            Strategy::Simple(SimpleProducerStreamManager::new(encoding_context)),
        )
    }

    /// For several streams, each one being a spatial layer.
    pub(crate) fn new_simulcast(
        params: ProducerStreamManagerParams,
        encoding_context: EncodingContext,
    ) -> Self {
        let spatial_layers = params.mapped_ssrcs.len();

        Self::new(
            params,
            Strategy::Simulcast(SimulcastProducerStreamManager::new(
                encoding_context,
                spatial_layers,
            )),
        )
    }

    /// For a single stream with layers.
    pub(crate) fn new_svc(
        params: ProducerStreamManagerParams,
        encoding_context: EncodingContext,
    ) -> Self {
        Self::new(
            params,
            Strategy::Svc(SvcProducerStreamManager::new(encoding_context)),
        )
    }

    /// For several streams which are all sent.
    pub(crate) fn new_pipe(params: ProducerStreamManagerParams) -> Self {
        let manager = PipeProducerStreamManager::new(&params.mapped_ssrcs);

        Self::new(params, Strategy::Pipe(manager))
    }

    fn new(params: ProducerStreamManagerParams, strategy: Strategy) -> Self {
        Self {
            common: Common {
                params,
                bwe_managed: false,
                bitrate_measured: false,
                bitrate_allocated: false,
                requests_key_frames: true,
                events: VecDeque::new(),
            },
            strategy,
        }
    }

    pub(crate) fn poll_event(&mut self) -> Option<ProducerStreamManagerEvent> {
        self.common.events.pop_front()
    }

    pub(crate) fn preferred_layers(&self) -> VideoLayers {
        self.common.params.preferred_layers
    }

    /// Call [`Self::may_change_layers()`] later to apply them.
    pub(crate) fn set_preferred_layers(&mut self, layers: VideoLayers) {
        self.common.params.preferred_layers = layers;
    }

    /// By default nothing is sent until a key frame comes, if the codec has them, which is requested once
    /// connected. But what is at the other side of a link requests those that it needs.
    pub(crate) fn ignore_key_frames(&mut self) {
        self.common.params.key_frame_supported = false;
        self.common.requests_key_frames = false;
    }

    pub(crate) fn set_bwe_managed(&mut self, bwe_managed: bool) {
        self.common.bwe_managed = bwe_managed;
    }

    pub(crate) fn is_bitrate_measured(&self) -> bool {
        self.common.bitrate_measured
    }

    /// Only if it is measured a video without layers may be stopped. Otherwise the available bitrate is just a
    /// guess that may never change, so the video could be stopped forever although the link has enough capacity.
    pub(crate) fn set_bitrate_measured(&mut self, measured: bool) {
        self.common.bitrate_measured = measured;

        if let Strategy::Simple(manager) = &mut self.strategy {
            if !measured {
                manager.may_resume(&mut self.common);
            }
        }
    }

    pub(crate) fn target_layers(&self) -> VideoLayers {
        match &self.strategy {
            Strategy::Simple(_) | Strategy::Pipe(_) => VideoLayers::NONE,
            Strategy::Simulcast(manager) => manager.target_layers(),
            Strategy::Svc(manager) => manager.target_layers(),
        }
    }

    pub(crate) fn current_layers(&self) -> VideoLayers {
        match &self.strategy {
            Strategy::Simple(manager) => manager.current_layers(),
            Strategy::Simulcast(manager) => manager.current_layers(),
            Strategy::Svc(manager) => manager.current_layers(),
            Strategy::Pipe(_) => VideoLayers::NONE,
        }
    }

    /// Mapped SSRC of the stream being sent, which the Producer may not be receiving. `None` in pipe
    /// since there may be several ones.
    pub(crate) fn current_mapped_ssrc(&self) -> Option<u32> {
        self.mapped_ssrc_of(self.current_layers())
    }

    /// Same but for the stream that should be sent.
    #[cfg(test)]
    pub(crate) fn target_mapped_ssrc(&self) -> Option<u32> {
        match &self.strategy {
            Strategy::Simple(_) => self.common.first_mapped_ssrc(),
            _ => self.mapped_ssrc_of(self.target_layers()),
        }
    }

    fn mapped_ssrc_of(&self, layers: VideoLayers) -> Option<u32> {
        let spatial_layer = layers.spatial?;

        match &self.strategy {
            Strategy::Simulcast(_) => self.common.mapped_ssrc(spatial_layer),
            Strategy::Simple(_) | Strategy::Svc(_) => self.common.first_mapped_ssrc(),
            Strategy::Pipe(_) => None,
        }
    }

    /// Whether a packet that is not given to [`Self::process_rtp_packet()`] must be dropped in the
    /// manager of sequence numbers.
    pub(crate) fn is_packet_for_current_stream(&self, mapped_ssrc: u32) -> bool {
        match &self.strategy {
            Strategy::Simulcast(_) => self.current_mapped_ssrc() == Some(mapped_ssrc),
            Strategy::Simple(_) | Strategy::Svc(_) | Strategy::Pipe(_) => true,
        }
    }

    /// Whether the Consumer is active and there is any stream to be sent.
    pub(crate) fn is_active<S: ProducerStreams>(&self, state: ConsumerState<'_, S>) -> bool {
        state.is_active
            && match &self.strategy {
                Strategy::Pipe(_) => true,
                _ => self.common.params.mapped_ssrcs.iter().any(|ssrc| {
                    state.streams.stream(*ssrc).is_some_and(|stream| {
                        stream.score() > 0 || !stream.has_rtp_inactivity_check()
                    })
                }),
            }
    }

    /// The Producer has a new stream, or a stream was replaced by a new one, once the Consumer exists.
    pub(crate) fn producer_new_rtp_stream<S: ProducerStreams>(
        &mut self,
        state: ConsumerState<'_, S>,
        mapped_ssrc: u32,
    ) {
        if matches!(self.strategy, Strategy::Pipe(_)) {
            return;
        }

        self.common
            .events
            .push_back(ProducerStreamManagerEvent::Score);

        if !self.is_active(state) {
            return;
        }

        self.may_change_layers(state);

        // If this is the target stream and it is not being sent, the previous request of a key frame did
        // nothing because the stream did not exist.
        if let Strategy::Simulcast(manager) = &self.strategy {
            if self.common.spatial_layer(mapped_ssrc) == manager.target_layers().spatial
                && manager.current_layers().spatial != manager.target_layers().spatial
            {
                manager.request_key_frame_for_target_spatial_layer(&mut self.common, state);
            }
        }
    }

    pub(crate) fn producer_rtp_stream_score<S: ProducerStreams>(
        &mut self,
        state: ConsumerState<'_, S>,
        mapped_ssrc: u32,
        score: u8,
        previous_score: u8,
    ) {
        match &mut self.strategy {
            Strategy::Simple(_) | Strategy::Pipe(_) => return,
            Strategy::Simulcast(manager) => {
                if score == 0 {
                    manager.handle_dead_stream(&self.common, state, mapped_ssrc);
                }
            }
            Strategy::Svc(_) => (),
        }

        if !state.is_active {
            return;
        }

        if matches!(self.strategy, Strategy::Simulcast(_)) && !self.is_active(state) {
            // All the streams are dead.
            self.update_target_layers(state, VideoLayers::NONE);
        } else if score == 0 || previous_score == 0 {
            self.may_change_layers(state);
        }
    }

    /// Takes whether it is the first Sender Report of the stream.
    pub(crate) fn producer_rtcp_sender_report<S: ProducerStreams>(
        &mut self,
        state: ConsumerState<'_, S>,
        first: bool,
    ) {
        let Strategy::Simulcast(manager) = &mut self.strategy else {
            return;
        };
        // NOTE: Always call it to update its state.
        let became_switchable = manager.update_switchable_spatial_layers(&self.common, state);

        // NOTE: Do not do it in every Sender Report, since it asks for a new allocation of the bitrate.
        if (first || became_switchable) && self.is_active(state) {
            self.may_change_layers(state);
        }
    }

    /// Layers without a known bitrate are not used, which the score of their stream cannot tell.
    pub(crate) fn producer_layer_bitrates_changed<S: ProducerStreams>(
        &mut self,
        state: ConsumerState<'_, S>,
    ) {
        if !self.is_active(state) {
            return;
        }

        if matches!(self.strategy, Strategy::Simple(_)) {
            // Now it is known whether it fits.
            if self.common.can_stop_single_stream() {
                self.common
                    .events
                    .push_back(ProducerStreamManagerEvent::NeedBitrateChange);
            }
        } else {
            self.may_change_layers(state);
        }
    }

    fn single_stream_bitrates<S: ProducerStreams>(
        &self,
        state: ConsumerState<'_, S>,
        packet_overhead: usize,
    ) -> SingleStreamBitrates {
        self.common
            .first_mapped_ssrc()
            .and_then(|ssrc| state.streams.stream(ssrc))
            .map_or_else(SingleStreamBitrates::default, |stream| {
                SingleStreamBitrates {
                    known: stream.known_sent_bitrate(state.now_us, packet_overhead),
                    key_frame: stream.key_frame_bitrate(packet_overhead),
                }
            })
    }

    /// Points at which the Consumer may run. If there is just one its bitrate cannot be changed.
    /// See [`ProducerStream::sent_bitrate()`] about `packet_overhead`.
    pub(crate) fn bitrate_options<S: ProducerStreams>(
        &self,
        state: ConsumerState<'_, S>,
        packet_overhead: usize,
    ) -> BitrateOptions {
        let options = match &self.strategy {
            Strategy::Simple(manager) => {
                let bitrates = self.single_stream_bitrates(state, packet_overhead);

                return manager.bitrate_options(&self.common, bitrates, state.now_us);
            }
            Strategy::Pipe(_) => {
                return BitrateOptions::single(self.desired_bitrate(state, packet_overhead))
            }
            Strategy::Simulcast(manager) => {
                manager.bitrate_options(&self.common, state, packet_overhead)
            }
            Strategy::Svc(manager) => manager.bitrate_options(&self.common, state, packet_overhead),
        };
        let target_layers = self.target_layers();
        // `None` if the option in use is not available anymore.
        let current_option = options
            .iter()
            .position(|option| option.layers == target_layers)
            .filter(|_| self.common.bitrate_allocated);
        let sent_spatial_layer = match &self.strategy {
            Strategy::Simulcast(manager) => manager.sent_spatial_layer(),
            Strategy::Svc(manager) => manager.sent_spatial_layer(),
            Strategy::Simple(_) | Strategy::Pipe(_) => None,
        };
        let can_keep_sending = options
            .get(1)
            .is_some_and(|lowest| lowest.layers.spatial == sent_spatial_layer);

        BitrateOptions {
            options,
            current_option,
            is_sending: target_layers.spatial.is_some(),
            can_keep_sending,
            is_all_or_nothing: false,
            is_stopped: false,
        }
    }

    /// Runs at the given point. It does nothing if there are no layers to choose.
    pub(crate) fn set_bitrate_option<S: ProducerStreams>(
        &mut self,
        state: ConsumerState<'_, S>,
        option: BitrateOption,
    ) {
        self.common.bitrate_allocated = true;

        if let Strategy::Simple(manager) = &mut self.strategy {
            manager.set_bitrate_option(&mut self.common, option, state.now_us);

            return;
        }

        if option.layers != self.target_layers() {
            self.update_target_layers(state, option.layers);
        }
    }

    /// Bitrate in bps of the layers that are being sent, if they are higher than the ones that were chosen
    /// but the latter cannot be sent until there is a key frame of them.
    /// See [`ProducerStream::sent_bitrate()`] about `packet_overhead`.
    pub(crate) fn bitrate_until_switch<S: ProducerStreams>(
        &self,
        state: ConsumerState<'_, S>,
        packet_overhead: usize,
    ) -> Option<i64> {
        match &self.strategy {
            Strategy::Simulcast(manager) => {
                manager.bitrate_until_switch(&self.common, state, packet_overhead)
            }
            // The switch to a lower layer of the same stream needs no key frame.
            Strategy::Simple(_) | Strategy::Svc(_) | Strategy::Pipe(_) => None,
        }
    }

    /// Sends nothing until the switch. It must be called only if there is
    /// [`Self::bitrate_until_switch()`].
    pub(crate) fn stop_until_switch(&mut self) {
        if let Strategy::Simulcast(manager) = &mut self.strategy {
            manager.stop_until_switch();
        }
    }

    /// Bitrate in bps that would be sent if there was no limit.
    /// See [`ProducerStream::sent_bitrate()`] about `packet_overhead`.
    pub(crate) fn desired_bitrate<S: ProducerStreams>(
        &self,
        state: ConsumerState<'_, S>,
        packet_overhead: usize,
    ) -> i64 {
        let bitrates = self
            .common
            .params
            .mapped_ssrcs
            .iter()
            .filter_map(|ssrc| state.streams.stream(*ssrc))
            .map(|stream| {
                stream.sent_bitrate(state.now_us, 0..=u8::MAX, 0..=u8::MAX, packet_overhead)
            });

        match &self.strategy {
            // NOTE: It may not be receiving anything, but the link must be probed to know whether it can be resumed.
            Strategy::Simple(manager) if manager.is_stopped() => self
                .single_stream_bitrates(state, packet_overhead)
                .to_resume()
                .max(bitrates.sum()),
            Strategy::Simple(_) | Strategy::Pipe(_) => bitrates.sum(),
            // NOTE: A higher stream that has just started may have less bitrate than a lower one.
            Strategy::Simulcast(_) => bitrates.max().unwrap_or(0),
            Strategy::Svc(manager) => manager.desired_bitrate(&self.common, state, packet_overhead),
        }
    }

    /// Whether the packets of a stream, given its mapped SSRC, are neither sent nor dropped in the manager
    /// of sequence numbers. There is no need to give them to [`Self::process_rtp_packet()`].
    pub(crate) fn ignores_stream(&self, mapped_ssrc: u32) -> bool {
        match &self.strategy {
            Strategy::Simulcast(manager) => {
                manager.ignores_layer(self.common.spatial_layer(mapped_ssrc))
            }
            Strategy::Simple(_) | Strategy::Svc(_) | Strategy::Pipe(_) => false,
        }
    }

    /// Takes the packet with the values given by the Producer, whose SSRC is the mapped one, and rewrites
    /// its payload if it must be sent.
    pub(crate) fn process_rtp_packet<S: ProducerStreams>(
        &mut self,
        state: ConsumerState<'_, S>,
        packet: &mut Packet,
        handlers: &PayloadDescriptorHandlers,
        sent: SentState,
    ) -> ProcessResult {
        match &mut self.strategy {
            Strategy::Simple(manager) => manager.process(&self.common, packet, handlers),
            Strategy::Simulcast(manager) => {
                manager.process(&mut self.common, state, packet, handlers, sent)
            }
            Strategy::Svc(manager) => manager.process(packet, handlers),
            Strategy::Pipe(manager) => manager.process(&self.common, packet, handlers),
        }
    }

    /// Requests a key frame of the streams being sent, and of the one that should be sent.
    pub(crate) fn request_key_frame<S: ProducerStreams>(&mut self, state: ConsumerState<'_, S>) {
        match &self.strategy {
            // It will be requested once it is resumed.
            Strategy::Simple(manager) if manager.is_stopped() => {}
            Strategy::Simulcast(manager) => manager.request_key_frame(&mut self.common, state),
            Strategy::Simple(_) | Strategy::Svc(_) | Strategy::Pipe(_) => {
                self.common.request_key_frames();
            }
        }
    }

    /// Same but not for a stream that should be sent and is not.
    pub(crate) fn request_key_frame_for_current_spatial_layer<S: ProducerStreams>(
        &mut self,
        state: ConsumerState<'_, S>,
    ) {
        match &self.strategy {
            Strategy::Simple(manager) if manager.is_stopped() => {}
            Strategy::Simulcast(manager) => {
                manager.request_key_frame_for_current_spatial_layer(&mut self.common, state);
            }
            Strategy::Simple(_) | Strategy::Svc(_) | Strategy::Pipe(_) => {
                self.common.request_key_frames();
            }
        }
    }

    /// Changes the target layers. The current ones change later, when packets that allow it arrive.
    pub(crate) fn update_target_layers<S: ProducerStreams>(
        &mut self,
        state: ConsumerState<'_, S>,
        layers: VideoLayers,
    ) {
        match &mut self.strategy {
            Strategy::Simple(_) | Strategy::Pipe(_) => (),
            Strategy::Simulcast(manager) => {
                manager.update_target_layers(&mut self.common, state, layers);
            }
            Strategy::Svc(manager) => manager.update_target_layers(&mut self.common, layers),
        }
    }

    /// Best layers, no matter the available bitrate. `None` if they already are the target ones.
    pub(crate) fn recalculate_target_layers<S: ProducerStreams>(
        &self,
        state: ConsumerState<'_, S>,
    ) -> Option<VideoLayers> {
        let layers = match &self.strategy {
            Strategy::Simple(_) | Strategy::Pipe(_) => return None,
            Strategy::Simulcast(manager) => manager.best_layers(&self.common, state),
            Strategy::Svc(manager) => manager.best_layers(&self.common, state),
        };

        (layers != self.target_layers()).then_some(layers)
    }

    /// To be called when something that affects to the target layers changes.
    pub(crate) fn may_change_layers<S: ProducerStreams>(&mut self, state: ConsumerState<'_, S>) {
        if let Some(layers) = self.recalculate_target_layers(state) {
            if self.common.bwe_managed {
                self.common
                    .events
                    .push_back(ProducerStreamManagerEvent::NeedBitrateChange);
            } else {
                self.update_target_layers(state, layers);
            }
        }
    }

    pub(crate) fn transport_connected<S: ProducerStreams>(&mut self, state: ConsumerState<'_, S>) {
        self.require_sync();

        if !self.is_active(state) {
            return;
        }

        if !self.has_layers() {
            if self.common.requests_key_frames {
                self.request_key_frame(state);
            }
        }
        // Otherwise the bitrate allocation chooses the layers.
        else if !self.common.bwe_managed {
            self.may_change_layers(state);
        }
    }

    pub(crate) fn transport_disconnected<S: ProducerStreams>(
        &mut self,
        state: ConsumerState<'_, S>,
    ) {
        if let Strategy::Pipe(manager) = &mut self.strategy {
            manager.set_sync_required(false);
        }

        self.update_target_layers(state, VideoLayers::NONE);
    }

    pub(crate) fn paused<S: ProducerStreams>(&mut self, state: ConsumerState<'_, S>) {
        self.transport_disconnected(state);

        // Other Consumers can use its bitrate.
        if self.common.bwe_managed {
            self.common
                .events
                .push_back(ProducerStreamManagerEvent::NeedBitrateChange);
        }
    }

    pub(crate) fn resumed<S: ProducerStreams>(&mut self, state: ConsumerState<'_, S>) {
        self.require_sync();

        if let Strategy::Simulcast(manager) = &mut self.strategy {
            manager.stop_checking_for_old_packets();
        }

        if !self.is_active(state) {
            return;
        }

        if !self.has_layers() {
            self.request_key_frame(state);
        }

        if self.common.bwe_managed {
            self.common
                .events
                .push_back(ProducerStreamManagerEvent::NeedBitrateChange);
        } else {
            self.may_change_layers(state);
        }
    }

    fn has_layers(&self) -> bool {
        matches!(self.strategy, Strategy::Simulcast(_) | Strategy::Svc(_))
    }

    fn require_sync(&mut self) {
        match &mut self.strategy {
            Strategy::Simple(manager) => manager.require_sync(),
            Strategy::Simulcast(manager) => manager.require_sync(),
            Strategy::Svc(manager) => manager.require_sync(),
            Strategy::Pipe(manager) => manager.set_sync_required(true),
        }
    }
}

impl Common {
    /// Audio is never stopped, since it takes little and matters more than video.
    fn can_stop_single_stream(&self) -> bool {
        self.params.kind == MediaKind::Video && self.bwe_managed && self.bitrate_measured
    }

    fn first_mapped_ssrc(&self) -> Option<u32> {
        self.params.mapped_ssrcs.first().copied()
    }

    /// Mapped SSRC of a spatial layer in simulcast.
    fn mapped_ssrc(&self, spatial_layer: u8) -> Option<u32> {
        self.params
            .mapped_ssrcs
            .get(usize::from(spatial_layer))
            .copied()
    }

    /// Spatial layer of a mapped SSRC in simulcast.
    fn spatial_layer(&self, mapped_ssrc: u32) -> Option<u8> {
        self.params
            .mapped_ssrcs
            .iter()
            .position(|ssrc| *ssrc == mapped_ssrc)
            .and_then(|index| u8::try_from(index).ok())
    }

    /// Requests a key frame of every stream.
    fn request_key_frames(&mut self) {
        if self.params.kind == MediaKind::Video {
            self.events.extend(
                self.params
                    .mapped_ssrcs
                    .iter()
                    .map(|ssrc| ProducerStreamManagerEvent::KeyFrameRequested(*ssrc)),
            );
        }
    }

    /// Chooses the best layers given the usable spatial ones, which must be sorted.
    fn best_layers(
        &self,
        usable_spatial_layers: impl Iterator<Item = u8>,
        temporal_layers: impl Fn(u8) -> u8,
    ) -> VideoLayers {
        let preferred = self.params.preferred_layers;
        let mut best = None;

        for spatial_layer in usable_spatial_layers {
            // Use a layer higher than the preferred one only if there is no other.
            if Some(spatial_layer) > preferred.spatial && best.is_some() {
                break;
            }

            best = Some(spatial_layer);

            if best >= preferred.spatial {
                break;
            }
        }

        VideoLayers {
            spatial: best,
            temporal: best
                .and_then(|layer| max_temporal_layer(temporal_layers(layer), preferred.temporal)),
        }
    }

    /// Points at which the Consumer may run given the usable spatial layers, which must be sorted. They
    /// follow the same criteria as [`Self::best_layers()`].
    fn bitrate_options(
        &self,
        usable_spatial_layers: impl Iterator<Item = u8>,
        temporal_layers: impl Fn(u8) -> u8,
        layer_bitrate: impl Fn(u8, u8) -> i64,
        option_bitrate: impl Fn(u8, u8) -> i64,
    ) -> Vec<BitrateOption> {
        let preferred = self.params.preferred_layers;
        // Sending nothing is always an option.
        let mut options = vec![BitrateOption::default()];

        for spatial_layer in usable_spatial_layers {
            let is_lowest = options.len() == 1;

            if Some(spatial_layer) > preferred.spatial && !is_lowest {
                break;
            }

            let Some(max_temporal_layer) =
                max_temporal_layer(temporal_layers(spatial_layer), preferred.temporal)
            else {
                continue;
            };
            // A temporal layer without bitrate is not being received, so neither are the higher ones.
            let layer_options = (0..=max_temporal_layer)
                .take_while(|temporal_layer| layer_bitrate(spatial_layer, *temporal_layer) != 0)
                .map(|temporal_layer| BitrateOption {
                    bitrate: option_bitrate(spatial_layer, temporal_layer),
                    layers: VideoLayers::new(spatial_layer, temporal_layer),
                });

            if is_lowest {
                options.extend(layer_options);
            } else {
                // The frame rate is only lowered in the lowest spatial layer.
                options.extend(layer_options.last());
            }

            let is_usable = options
                .last()
                .is_some_and(|option| option.layers.spatial == Some(spatial_layer));

            if is_usable && Some(spatial_layer) >= preferred.spatial {
                break;
            }
        }

        options
    }
}

fn max_temporal_layer(temporal_layers: u8, preferred: Option<u8>) -> Option<u8> {
    temporal_layers.checked_sub(1).min(preferred)
}

fn is_marker_set(packet: &Packet, processed: Processed) -> bool {
    packet.has_marker() || processed.marker
}

#[cfg(test)]
mod test_utils {
    use super::*;
    use crate::rtc::rtp::codecs::{
        process_rtp_packet, CodecKind, EncodingContextParams, ParsingContext,
    };
    use crate::rtc::rtp::packet::Extension;
    use crate::rtc::rtp::parameters::{ExtensionMapping, RtpHeaderExtensionUri};
    use std::collections::BTreeMap;

    pub(super) const SSRCS: [u32; 3] = [1000, 2000, 3000];

    /// RTP timestamp and the instant in which it was captured.
    pub(super) type CaptureInstant = Option<(u32, i64)>;

    #[derive(Debug, Clone)]
    pub(super) struct TestStream {
        pub(super) score: u8,
        pub(super) max_packet_ts: u32,
        pub(super) sender_report: CaptureInstant,
        pub(super) abs_capture_time: CaptureInstant,
        /// Bitrate of each temporal layer of each spatial layer.
        pub(super) bitrates: Vec<Vec<i64>>,
    }

    impl Default for TestStream {
        fn default() -> Self {
            Self {
                score: 10,
                max_packet_ts: 1000,
                sender_report: None,
                abs_capture_time: None,
                bitrates: vec![vec![100]],
            }
        }
    }

    fn capture_at_us(instant: CaptureInstant, timestamp: u32) -> Option<i64> {
        instant.map(|(ts, capture_at_us)| {
            let diff = i64::from(timestamp.wrapping_sub(ts) as i32);

            capture_at_us + diff * 1_000_000 / 90_000
        })
    }

    impl ProducerStream for TestStream {
        fn score(&self) -> u8 {
            self.score
        }

        fn has_rtp_inactivity_check(&self) -> bool {
            true
        }

        fn clock_rate(&self) -> u32 {
            90_000
        }

        fn spatial_layers(&self) -> u8 {
            self.bitrates.len() as u8
        }

        fn temporal_layers(&self) -> u8 {
            self.bitrates[0].len() as u8
        }

        fn max_packet_ts(&self) -> u32 {
            self.max_packet_ts
        }

        fn remote_capture_at_us_from_abs_capture_time(&self, timestamp: u32) -> Option<i64> {
            capture_at_us(self.abs_capture_time, timestamp)
        }

        fn remote_capture_at_us_from_sender_report(&self, timestamp: u32) -> Option<i64> {
            capture_at_us(self.sender_report, timestamp)
        }

        fn spatial_layer_bitrate(&self, _now_us: i64, spatial_layer: u8) -> i64 {
            self.bitrates[usize::from(spatial_layer)].iter().sum()
        }

        fn temporal_layer_bitrate(
            &self,
            _now_us: i64,
            spatial_layer: u8,
            temporal_layer: u8,
        ) -> i64 {
            self.bitrates[usize::from(spatial_layer)][usize::from(temporal_layer)]
        }

        fn key_frame_bitrate(&self, _packet_overhead: usize) -> i64 {
            0
        }

        /// Every layer sends a packet per second.
        fn known_sent_bitrate(&self, now_us: i64, packet_overhead: usize) -> i64 {
            self.sent_bitrate(now_us, 0..=u8::MAX, 0..=u8::MAX, packet_overhead)
        }

        fn sent_bitrate(
            &self,
            _now_us: i64,
            spatial_layers: RangeInclusive<u8>,
            temporal_layers: RangeInclusive<u8>,
            packet_overhead: usize,
        ) -> i64 {
            (0..=u8::MAX)
                .zip(&self.bitrates)
                .filter(|(layer, _)| spatial_layers.contains(layer))
                .flat_map(|(_, bitrates)| (0..=u8::MAX).zip(bitrates))
                .filter(|(layer, bitrate)| temporal_layers.contains(layer) && **bitrate != 0)
                .map(|(_, bitrate)| bitrate + packet_overhead as i64 * 8)
                .sum()
        }
    }

    impl ProducerStreams for BTreeMap<u32, TestStream> {
        type Stream = TestStream;

        fn stream(&self, mapped_ssrc: u32) -> Option<&TestStream> {
            self.get(&mapped_ssrc)
        }
    }

    pub(super) type State<'a> = ConsumerState<'a, BTreeMap<u32, TestStream>>;

    pub(super) struct TestPacket {
        pub(super) ssrc: u32,
        pub(super) seq: u16,
        pub(super) timestamp: u32,
        pub(super) marker: bool,
        pub(super) codec: CodecKind,
        pub(super) payload: Vec<u8>,
        pub(super) dependency_descriptor: Option<Vec<u8>>,
    }

    /// VP8 payload.
    pub(super) fn vp8(is_key_frame: bool, temporal_layer: u8) -> Vec<u8> {
        vec![
            0x90,
            0x20,
            temporal_layer << 6 | 0x20,
            u8::from(!is_key_frame),
        ]
    }

    /// VP9 payload with whole frames and switching up points.
    pub(super) fn vp9(is_key_frame: bool, spatial_layer: u8, temporal_layer: u8) -> Vec<u8> {
        vec![
            if is_key_frame { 0x2C } else { 0x6C },
            temporal_layer << 5 | 0x10 | spatial_layer << 1,
            0,
            0,
        ]
    }

    /// Manager with the state that surrounds it.
    pub(super) struct Tester {
        pub(super) manager: ProducerStreamManager,
        pub(super) streams: BTreeMap<u32, TestStream>,
        pub(super) is_active: bool,
        pub(super) now_us: i64,
        pub(super) sent: SentState,
        parsing_context: ParsingContext,
    }

    impl Tester {
        /// Every stream exists and has the default values.
        pub(super) fn new(manager: ProducerStreamManager) -> Self {
            let streams = manager
                .common
                .params
                .mapped_ssrcs
                .iter()
                .map(|ssrc| (*ssrc, TestStream::default()))
                .collect();

            Self {
                manager,
                streams,
                is_active: true,
                now_us: 1_000_000_000,
                sent: SentState {
                    last_packet_has_marker: false,
                    clock_rate: 90_000,
                    max_packet_ts: 0,
                },
                parsing_context: ParsingContext::default(),
            }
        }

        pub(super) fn call<T>(
            &mut self,
            f: impl FnOnce(&mut ProducerStreamManager, State<'_>) -> T,
        ) -> T {
            let state = ConsumerState {
                streams: &self.streams,
                is_active: self.is_active,
                now_us: self.now_us,
            };

            f(&mut self.manager, state)
        }

        pub(super) fn events(&mut self) -> Vec<ProducerStreamManagerEvent> {
            std::iter::from_fn(|| self.manager.poll_event()).collect()
        }

        pub(super) fn can_keep_sending(&mut self) -> bool {
            self.call(|manager, state| manager.bitrate_options(state, 0))
                .can_keep_sending
        }

        pub(super) fn set_target(&mut self, spatial: u8, temporal: u8) {
            self.call(|manager, state| {
                manager.update_target_layers(state, VideoLayers::new(spatial, temporal));
            });
        }

        pub(super) fn best_layers(&mut self) -> Option<VideoLayers> {
            self.call(|manager, state| manager.recalculate_target_layers(state))
        }

        pub(super) fn process(&mut self, test_packet: &TestPacket) -> ProcessResult {
            let mut packet = Packet::new();

            packet.set_ssrc(test_packet.ssrc);
            packet.set_sequence_number(test_packet.seq);
            packet.set_timestamp(test_packet.timestamp);
            packet.set_marker(test_packet.marker);
            assert!(packet.set_payload(&test_packet.payload));

            if let Some(value) = &test_packet.dependency_descriptor {
                let uri = RtpHeaderExtensionUri::DependencyDescriptor;
                let mut mapping = ExtensionMapping::default();

                mapping.set(uri, 1);
                assert!(packet.set_extensions(&[Extension { uri, id: 1, value }]));
                packet.set_extension_mapping(mapping);
            }

            let handlers =
                process_rtp_packet(test_packet.codec, &mut packet, &mut self.parsing_context)
                    .unwrap();
            let sent = self.sent;
            let result = self.call(|manager, state| {
                manager.process_rtp_packet(state, &mut packet, &handlers, sent)
            });

            if let ProcessResult::Forward(forward) = &result {
                self.sent.max_packet_ts = test_packet.timestamp.wrapping_sub(forward.ts_offset);
            }

            result
        }

        /// Same as `process()` but the packet must be forwarded.
        pub(super) fn forward(&mut self, packet: &TestPacket) -> Forward {
            match self.process(packet) {
                ProcessResult::Forward(forward) => forward,
                result => panic!("not forwarded: {result:?}"),
            }
        }
    }

    pub(super) fn params(
        streams: usize,
        key_frame_supported: bool,
        preferred_layers: VideoLayers,
    ) -> ProducerStreamManagerParams {
        ProducerStreamManagerParams {
            mapped_ssrcs: SSRCS[..streams].to_vec(),
            kind: MediaKind::Video,
            key_frame_supported,
            preferred_layers,
        }
    }

    pub(super) fn encoding_context(
        codec: CodecKind,
        params: EncodingContextParams,
    ) -> EncodingContext {
        EncodingContext::new(codec, params)
    }
}
