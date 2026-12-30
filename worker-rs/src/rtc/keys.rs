//! Keys by which entities are found in the entity that owns them.
//!
//! NOTE: Ids given through the channel are just used to translate them into keys.

slotmap::new_key_type! {
    pub(crate) struct WebRtcServerKey;
    pub(crate) struct RouterKey;
    pub(crate) struct TransportKey;
    pub(crate) struct ProducerKey;
    pub(crate) struct ConsumerKey;
    pub(crate) struct DataProducerKey;
    pub(crate) struct DataConsumerKey;
    pub(crate) struct RtpObserverKey;
}
