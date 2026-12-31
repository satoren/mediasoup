# Bugs found in the C++ worker

Bugs of the C++ worker (`worker/`) noticed while porting it and while comparing both workers. Paths are relative to `worker/src/`. Nothing in `worker/` has been changed because of them.

- **Reproduced**: seen while running the C++ code.
- **By reading**: deduced from the code, not triggered.

The last column tells whether the Rust worker has the same problem.

## Bugs

| # | Bug | Where | Evidence | Rust worker |
| --- | --- | --- | --- | --- |
| 1 | Buffered packets are sent with the MID of another Consumer | `RTC/Consumer.cpp` | Reproduced | Fixed |
| 2 | Nagle's algorithm is not disabled in TCP connections, so the available bitrate is too low | `handles/TcpConnectionHandle.cpp` | Reproduced | Fixed |
| 3 | The available bitrate stays low once the limit is gone | BWE | Reproduced | Partially fixed |
| 4 | An unnegotiated FORWARD-TSN aborts the peer but does not close the association | `RTC/SCTP/association/Association.cpp` | Reproduced | Fixed |
| 5 | `Shutdown()` during the SCTP handshake stalls if COOKIE-ECHO is lost | `RTC/SCTP/association/Association.cpp` | Reproduced, unused by the worker | Fixed |
| 6 | Late packets are not stored around a timestamp wrap | `RTC/RTP/RetransmissionBuffer.cpp` | By reading, reproduced in Rust | Fixed |
| 7 | Closing a Consumer breaks another one with the same SSRC | `RTC/Transport.cpp` | By reading | Fixed |
| 8 | DataConsumer statistics count messages that were never sent | `RTC/DataConsumer.cpp` | By reading | Fixed |
| 9 | Transport statistics count RTP packets that were never sent | `RTC/Transport.cpp` | By reading | Fixed |
| 10 | 'connected' is notified although the sending SRTP session could not be created | `RTC/WebRtcTransport.cpp` | By reading | Fixed |

### 1. Buffered packets are sent with the MID of another Consumer

- **What**: `Router::OnTransportProducerRtpPacketReceived()` writes the MID of each Consumer in the packet before giving it to that Consumer. Packets that arrive before the first one of the key frame that a Consumer waits for are stored in `targetLayerRetransmissionBuffer` as a clone shared by all the Consumers of the Producer. The clone keeps the MID of the Consumer that made it, and `Consumer::SendRtpPacket()` does not update it when the packet is finally sent.
- **Trigger**: a Producer with several Consumers, and packets of a key frame that arrive out of order while more than one Consumer waits for it (resume, layer switch).
- **Consequence**: those packets carry a wrong MID, so the receiver may give them to another m-section or drop them.
- **Possible fix**: update the MID in the loop that sends the buffered packets.

### 2. Nagle's algorithm is not disabled in TCP connections, so the available bitrate is too low

- **What**: nothing calls `uv_tcp_nodelay()`, so the kernel holds small packets back until the previous data is acknowledged. The BWE takes those delays as congestion.
- **Trigger**: ICE over TCP. Seen in WebKit with a stream of 2 Mbps through a WebRtcServer in the same machine.
- **Consequence**: `availableOutgoingBitrate` was between 0.6 and 2.0 Mbps in most of the runs, below the bitrate of the stream, so the video was turned off after being resumed in more than half of them. The same goes over UDP at 3.2 to 3.9 Mbps without failures.
- **Evidence**: the Rust worker, which sets `TCP_NODELAY`, stays at 3.8 to 4.0 Mbps without failures. Once that option is removed from it, it fails just like the C++ one (0.4 to 3.1 Mbps).
- **Possible fix**: call `uv_tcp_nodelay()` once the connection is accepted.

### 3. The available bitrate stays low once the limit is gone

- **What**: already reported as [versatica/mediasoup#2045](https://github.com/versatica/mediasoup/issues/2045). After a congestion, the estimation may remain far below what the network allows.
- **Trigger**: seen with Chromium behind a relay limited to 900 kbps. In some of the runs it stayed at around 300 kbps, with both workers alike.
- **Consequence**: Consumers get lower layers than they could.
- **Cause 1, fixed in Rust**: `SenderTransportCongestionController::MayNotifyTargetBitrate()` tells `ProbeController` why the bandwidth is limited only if the target bitrate, or something else that is notified, has changed. If the last change happened during the congestion, `ProbeController` keeps on believing that there is congestion and refuses to probe. Without probing the estimation cannot grow beyond 1.5 times what is being sent, so nothing changes any more and it remains there forever. Reproduced in Rust with a simulated link.
- **Cause 2, same in Rust**: periodic probing needs the sender to be in ALR, that is, to use less than 65% of the estimation. The estimation stops growing at around 1.5 times what is being sent, which is about the same point, so with some layer bitrates it takes tens of seconds to probe, or it never happens.
- **Evidence**: in simulations with 5 sets of layers, 3 limits and 20 seeds each, the highest layer was not back 2 minutes after removing the limit in 117 of 300 runs, and in 66 once the cause 1 is fixed.
- **Discarded fix for the cause 2**: probing every 5 seconds while the estimation is lower than the desired bitrate, in ALR or not. It recovers in a few seconds, but while the limit exists the bursts congest the link and the sent bitrate gets much lower (from 700 to 237 kbps with a layer of 700 kbps and a limit of 900 kbps).

### 4. An unnegotiated FORWARD-TSN aborts the peer but does not close the association

- **What**: `HandleReceivedAnyForwardTsnChunk()` sends an ABORT chunk and notifies the error, but it does not call `InternalClose()`.
- **Trigger**: a peer that sends FORWARD-TSN without having negotiated partial reliability.
- **Consequence**: the association remains as connected until its timers give up.

### 5. `Shutdown()` during the SCTP handshake stalls if COOKIE-ECHO is lost

- **What**: `Shutdown()` stops the T1-cookie timer but keeps the remote state cookie, and `TransmissionControlBlock::OnT3RtxTimer()` does nothing while there is a cookie, since it relies on T1-cookie.
- **Consequence**: nothing is retransmitted and the association may never close. No effect today, since Transports use `Close()`.

### 6. Late packets are not stored around a timestamp wrap

- **What**: `RetransmissionBuffer::Insert()` compares the timestamp of a packet that fills a gap with the ones of its neighbours by using plain `>=` and `<=`, while the rest of the method considers the wrap.
- **Trigger**: a packet arrives late and its neighbours are on both sides of the wrap of the 32 bits timestamp (every 13 hours at 90 kHz, starting at a random value).
- **Consequence**: minor. That packet cannot be retransmitted.

### 7. Closing a Consumer breaks another one with the same SSRC

- **What**: `mapSsrcConsumer.erase(ssrc)` and `mapRtxSsrcConsumer.erase(ssrc)` do not check whether the entry belongs to the Consumer being closed.
- **Trigger**: two Consumers with the same SSRC in a Transport. Unlikely, since the libraries generate them.
- **Consequence**: the other Consumer gets no more NACK, PLI or Receiver Reports.

### 8. DataConsumer statistics count messages that were never sent

- **What**: `messagesSent` and `bytesSent` are increased before knowing whether the message was accepted, for example with a full send buffer.

### 9. Transport statistics count RTP packets that were never sent

- **What**: `OnConsumerSendRtpPacket()` updates `sendRtpTransmission` whatever the result of the send is (not connected, encryption failure).

### 10. 'connected' is notified although the sending SRTP session could not be created

- **What**: `OnDtlsTransportConnected()` just logs the failure of the sending session and goes on.
- **Consequence**: media is never sent and the application is not told. Very unlikely.

## Suspected or minor

By reading unless told otherwise.

- `RTC/Router.cpp`: a Consumer without MID (such as a pipe one) sends the MID of the previous Consumer. Reproduced, harmless if SSRCs are signaled. The Rust worker sends zeros.
- `RTC/ActiveSpeakerObserver.cpp`, `TimeoutIdleLevels()`: a speaker idle for more than an hour becomes `paused` and new audio does not clear it. Fixed in Rust.
- `RTC/ActiveSpeakerObserver.cpp`, `RemoveProducer()`: the dominant speaker may be notified while the observer is paused. Fixed in Rust, it is notified once resumed.
- `RTC/RTP/Codecs/VP9.cpp`: a temporal layer upgrade may exceed the target one for a few frames. Fixed in Rust.
- `RTC/Consumer.cpp`, `GetWorstRemoteFractionLost()`: it ignores the given SSRC, so in simulcast the loss in a layer is reported for all of them. Fixed in Rust.
- `RTC/SCTP/association/Association.cpp`: an INIT-ACK chunk with Initiate Tag 0 is accepted, against RFC 9260 section 3.3.3. Fixed in Rust.
- `Utils/IP.cpp`, `NormalizeIp()`: it drops the zone of a link-local IPv6 address, so listening on it probably fails. Fixed in Rust.
- `Utils/String.cpp`: Base64 decoding accepts some malformed inputs. Harmless, same in Rust.
