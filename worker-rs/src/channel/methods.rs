//! Names of the channel requests, for logs and error messages.

use crate::fbs::channel::ChannelRequestBodyRef;

pub(crate) fn method_name(body: &ChannelRequestBodyRef<'_>) -> &'static str {
    match body {
        ChannelRequestBodyRef::WorkerDump(_) => "worker.dump",
        ChannelRequestBodyRef::WorkerGetResourceUsage(_) => "worker.getResourceUsage",
        ChannelRequestBodyRef::WorkerUpdateSettings(_) => "worker.updateSettings",
        ChannelRequestBodyRef::WorkerCreateRouter(_) => "worker.createRouter",
        ChannelRequestBodyRef::WorkerCloseRouter(_) => "worker.closeRouter",
        ChannelRequestBodyRef::WorkerCreateWebRtcServer(_) => "worker.createWebRtcServer",
        ChannelRequestBodyRef::WorkerCloseWebRtcServer(_) => "worker.closeWebRtcServer",
        ChannelRequestBodyRef::RouterDump(_) => "router.dump",
        ChannelRequestBodyRef::RouterCreateWebRtcTransport(_) => "router.createWebRtcTransport",
        ChannelRequestBodyRef::RouterCreatePlainTransport(_) => "router.createPlainTransport",
        ChannelRequestBodyRef::RouterCreatePipeTransport(_) => "router.createPipeTransport",
        ChannelRequestBodyRef::RouterCreateDirectTransport(_) => "router.createDirectTransport",
        ChannelRequestBodyRef::RouterCloseTransport(_) => "router.closeTransport",
        ChannelRequestBodyRef::RouterCreateActiveSpeakerObserver(_) => {
            "router.createActiveSpeakerObserver"
        }
        ChannelRequestBodyRef::RouterCreateAudioLevelObserver(_) => {
            "router.createAudioLevelObserver"
        }
        ChannelRequestBodyRef::RouterCloseRtpObserver(_) => "router.closeRtpObserver",
        ChannelRequestBodyRef::WebRtcServerDump(_) => "webRtcServer.dump",
        ChannelRequestBodyRef::TransportDump(_) => "transport.dump",
        ChannelRequestBodyRef::TransportGetStats(_) => "transport.getStats",
        ChannelRequestBodyRef::TransportSetMaxIncomingBitrate(_) => {
            "transport.setMaxIncomingBitrate"
        }
        ChannelRequestBodyRef::TransportSetMaxOutgoingBitrate(_) => {
            "transport.setMaxOutgoingBitrate"
        }
        ChannelRequestBodyRef::TransportSetMinOutgoingBitrate(_) => {
            "transport.setMinOutgoingBitrate"
        }
        ChannelRequestBodyRef::TransportProduce(_) => "transport.produce",
        ChannelRequestBodyRef::TransportProduceData(_) => "transport.produceData",
        ChannelRequestBodyRef::TransportConsume(_) => "transport.consume",
        ChannelRequestBodyRef::TransportConsumeData(_) => "transport.consumeData",
        ChannelRequestBodyRef::TransportEnableTraceEvent(_) => "transport.enableTraceEvent",
        ChannelRequestBodyRef::TransportCloseProducer(_) => "transport.closeProducer",
        ChannelRequestBodyRef::TransportCloseConsumer(_) => "transport.closeConsumer",
        ChannelRequestBodyRef::TransportCloseDataProducer(_) => "transport.closeDataProducer",
        ChannelRequestBodyRef::TransportCloseDataConsumer(_) => "transport.closeDataConsumer",
        ChannelRequestBodyRef::PlainTransportConnect(_) => "plainTransport.connect",
        ChannelRequestBodyRef::PipeTransportConnect(_) => "pipeTransport.connect",
        ChannelRequestBodyRef::WebRtcTransportConnect(_) => "webRtcTransport.connect",
        ChannelRequestBodyRef::WebRtcTransportRestartIce(_) => "webRtcTransport.restartIce",
        ChannelRequestBodyRef::ProducerDump(_) => "producer.dump",
        ChannelRequestBodyRef::ProducerGetStats(_) => "producer.getStats",
        ChannelRequestBodyRef::ProducerPause(_) => "producer.pause",
        ChannelRequestBodyRef::ProducerResume(_) => "producer.resume",
        ChannelRequestBodyRef::ProducerEnableTraceEvent(_) => "producer.enableTraceEvent",
        ChannelRequestBodyRef::ConsumerDump(_) => "consumer.dump",
        ChannelRequestBodyRef::ConsumerGetStats(_) => "consumer.getStats",
        ChannelRequestBodyRef::ConsumerPause(_) => "consumer.pause",
        ChannelRequestBodyRef::ConsumerResume(_) => "consumer.resume",
        ChannelRequestBodyRef::ConsumerSetPreferredLayers(_) => "consumer.setPreferredLayers",
        ChannelRequestBodyRef::ConsumerSetPriority(_) => "consumer.setPriority",
        ChannelRequestBodyRef::ConsumerRequestKeyFrame(_) => "consumer.requestKeyFrame",
        ChannelRequestBodyRef::ConsumerEnableTraceEvent(_) => "consumer.enableTraceEvent",
        ChannelRequestBodyRef::DataProducerDump(_) => "dataProducer.dump",
        ChannelRequestBodyRef::DataProducerGetStats(_) => "dataProducer.getStats",
        ChannelRequestBodyRef::DataProducerPause(_) => "dataProducer.pause",
        ChannelRequestBodyRef::DataProducerResume(_) => "dataProducer.resume",
        ChannelRequestBodyRef::DataConsumerDump(_) => "dataConsumer.dump",
        ChannelRequestBodyRef::DataConsumerGetStats(_) => "dataConsumer.getStats",
        ChannelRequestBodyRef::DataConsumerPause(_) => "dataConsumer.pause",
        ChannelRequestBodyRef::DataConsumerResume(_) => "dataConsumer.resume",
        ChannelRequestBodyRef::DataConsumerGetBufferedAmount(_) => "dataConsumer.getBufferedAmount",
        ChannelRequestBodyRef::DataConsumerSetBufferedAmountLowThreshold(_) => {
            "dataConsumer.setBufferedAmountLowThreshold"
        }
        ChannelRequestBodyRef::DataConsumerSend(_) => "dataConsumer.send",
        ChannelRequestBodyRef::DataConsumerSetSubchannels(_) => "dataConsumer.setSubchannels",
        ChannelRequestBodyRef::DataConsumerAddSubchannel(_) => "dataConsumer.addSubchannel",
        ChannelRequestBodyRef::DataConsumerRemoveSubchannel(_) => "dataConsumer.removeSubchannel",
        ChannelRequestBodyRef::RtpObserverPause(_) => "rtpObserver.pause",
        ChannelRequestBodyRef::RtpObserverResume(_) => "rtpObserver.resume",
        ChannelRequestBodyRef::RtpObserverAddProducer(_) => "rtpObserver.addProducer",
        ChannelRequestBodyRef::RtpObserverRemoveProducer(_) => "rtpObserver.removeProducer",
    }
}
