//! JSON of the messages that Workers and their owners exchange.
//!
//! NOTE: These are not unit tests because the implementations of `PartialEq` of serde_json make the types
//! of many other assertions ambiguous.

use mediasoup_worker::protocol::*;
use mediasoup_worker::types::{
    ConsumerScore, DtlsRole, RtpCodecParametersParametersValue, SctpState, TransportProtocol,
};
use serde_json::{from_value, json, to_value};

#[test]
fn requests_from_json() {
    let subchannel = SubchannelRequest { subchannel: 7 };

    for (json, method, expected) in [
        (
            json!({ "method": "worker.dump" }),
            "worker.dump",
            RequestBody::WorkerDump,
        ),
        (
            json!({ "method": "worker.createRouter", "data": { "routerId": "r" } }),
            "worker.createRouter",
            RequestBody::WorkerCreateRouter(RouterIdRequest {
                router_id: "r".to_owned(),
            }),
        ),
        (
            json!({ "method": "dataConsumer.addSubchannel", "data": { "subchannel": 7 } }),
            "dataConsumer.addSubchannel",
            RequestBody::DataConsumerAddSubchannel(subchannel),
        ),
    ] {
        let request: RequestBody = from_value(json).unwrap();

        assert_eq!(request, expected);
        assert_eq!(request.method(), method);
    }

    for json in [
        json!({ "method": "foo" }),
        json!({ "method": "worker.createRouter" }),
        json!({ "method": "worker.createRouter", "data": { "routerId": 1 } }),
        // Numbers must fit.
        json!({ "method": "dataConsumer.addSubchannel", "data": { "subchannel": 65536 } }),
        json!({ "method": "dataConsumer.addSubchannel", "data": { "subchannel": -1 } }),
    ] {
        assert!(from_value::<RequestBody>(json.clone()).is_err(), "{json}");
    }
}

#[test]
fn defaults_of_listen_infos_and_transports() {
    let info: ListenInfo = from_value(json!({ "protocol": "udp", "ip": "::1" })).unwrap();

    assert_eq!(
        info,
        ListenInfo {
            protocol: TransportProtocol::Udp,
            ip: "::1".to_owned(),
            announced_address: None,
            expose_internal_ip: false,
            port: 0,
            port_range: PortRange { min: 0, max: 0 },
            flags: SocketFlags {
                ipv6_only: false,
                udp_reuse_port: false,
            },
            send_buffer_size: 0,
            recv_buffer_size: 0,
            tcp_validation_timeout_ms: 10_000,
        }
    );
    assert_eq!(
        from_value::<TransportOptions>(json!({ "enableSctp": true })).unwrap(),
        TransportOptions {
            enable_sctp: true,
            ..Default::default()
        }
    );
}

#[test]
fn codec_parameters_keep_their_order() {
    use RtpCodecParametersParametersValue::{Double, Number, String};

    let codec: RtpCodecParameters = serde_json::from_str(
        r#"{
            "mimeType": "video/foo",
            "payloadType": 100,
            "clockRate": 90000,
            "parameters": { "z": 1, "a": "b", "m": 1.5, "b": -2 }
        }"#,
    )
    .unwrap();

    assert_eq!(
        codec.parameters.0,
        [
            ("z".to_owned(), Number(1)),
            ("a".to_owned(), String("b".into())),
            ("m".to_owned(), Double(1.5)),
            ("b".to_owned(), Number(-2)),
        ]
    );
}

#[test]
fn payloads_are_not_in_json() {
    let notification = |json| OwnerMessageBody::Notification(from_value(json).unwrap());
    let mut messages = [
        OwnerMessageBody::Request {
            id: 1,
            body: from_value(json!({ "method": "dataConsumer.send", "data": { "ppid": 51 } }))
                .unwrap(),
        },
        notification(json!({ "event": "transport.sendRtcp", "data": {} })),
        notification(json!({ "event": "producer.send", "data": {} })),
        notification(json!({ "event": "dataProducer.send", "data": { "ppid": 51 } })),
        notification(json!({ "event": "worker.close" })),
    ];

    for message in &mut messages {
        message.set_payload(vec![1, 2]);
    }

    let data = vec![1, 2];

    assert_eq!(
        messages,
        [
            OwnerMessageBody::Request {
                id: 1,
                body: RequestBody::DataConsumerSend(DataConsumerSendRequest {
                    ppid: 51,
                    data: data.clone(),
                }),
            },
            OwnerMessageBody::Notification(OwnerNotification::TransportSendRtcp {
                data: data.clone(),
            }),
            OwnerMessageBody::Notification(OwnerNotification::ProducerSend { data: data.clone() }),
            OwnerMessageBody::Notification(OwnerNotification::DataProducerSend(
                DataProducerSendNotification {
                    ppid: 51,
                    data: data.clone(),
                    ..Default::default()
                },
            )),
            OwnerMessageBody::Notification(OwnerNotification::WorkerClose),
        ]
    );

    let message = WorkerNotification::DataConsumerMessage { ppid: 51, data };

    assert_eq!(message.payload(), Some(&[1, 2][..]));
    assert_eq!(
        to_value(&message).unwrap(),
        json!({ "event": "dataConsumer.message", "data": { "ppid": 51 } })
    );
    assert_eq!(WorkerNotification::ConsumerProducerPause.payload(), None);
}

#[test]
fn notifications_and_responses_to_json() {
    for (notification, expected) in [
        (
            WorkerNotification::WorkerRunning,
            json!({ "event": "worker.running" }),
        ),
        (
            WorkerNotification::TransportSctpStateChange {
                sctp_state: SctpState::Connected,
            },
            json!({ "event": "transport.sctpStateChange", "data": { "sctpState": "connected" } }),
        ),
        (
            WorkerNotification::ConsumerLayersChange { layers: None },
            json!({ "event": "consumer.layersChange", "data": {} }),
        ),
        (
            WorkerNotification::ConsumerScore(ConsumerScore {
                score: 10,
                producer_score: 9,
                producer_scores: vec![9, 0],
            }),
            json!({
                "event": "consumer.score",
                "data": { "score": 10, "producerScore": 9, "producerScores": [9, 0] }
            }),
        ),
    ] {
        assert_eq!(to_value(&notification).unwrap(), expected);
    }

    for (response, expected) in [
        (ResponseData::Empty, json!(null)),
        (
            ResponseData::WebRtcTransportConnect {
                dtls_local_role: DtlsRole::Client,
            },
            json!({ "dtlsLocalRole": "client" }),
        ),
        (ResponseData::ConsumerPreferredLayers(None), json!(null)),
        (ResponseData::DataConsumerBufferedAmount(3), json!(3)),
        (
            ResponseData::DataConsumerSubchannels(vec![1, 2]),
            json!([1, 2]),
        ),
    ] {
        assert_eq!(to_value(&response).unwrap(), expected);
    }
}
