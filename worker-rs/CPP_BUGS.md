# Bugs found in the C++ worker

Bugs of the original C++ worker noticed while porting it and while comparing both workers. It is no longer in this repository, see its [last version](https://github.com/satoren/mediasoup/tree/f83543703c301a52c3a76d94f11b8b415a79055e/worker). Paths are relative to its `src/` folder.

- **Reproduced**: seen while running the C++ code.
- **By reading**: deduced from the code, not triggered.

The last column tells whether the Rust worker has the same problem.

## Bugs

| # | Bug | Where | Evidence | Rust worker |
| --- | --- | --- | --- | --- |
| 1 | Buffered packets are sent with the MID of another Consumer | `RTC/Consumer.cpp` | Reproduced | Fixed |
| 2 | Nagle's algorithm is not disabled in TCP connections, so the available bitrate is too low | `handles/TcpConnectionHandle.cpp` | Reproduced | Fixed |
| 3 | The available bitrate stays low once the limit is gone | BWE | Reproduced | Fixed except with extreme jitter |
| 4 | An unnegotiated FORWARD-TSN aborts the peer but does not close the association | `RTC/SCTP/association/Association.cpp` | Reproduced | Fixed |
| 5 | `Shutdown()` during the SCTP handshake stalls if COOKIE-ECHO is lost | `RTC/SCTP/association/Association.cpp` | Reproduced, unused by the worker | Fixed |
| 6 | Late packets are not stored around a timestamp wrap | `RTC/RTP/RetransmissionBuffer.cpp` | By reading, reproduced in Rust | Fixed |
| 7 | Closing a Consumer breaks another one with the same SSRC | `RTC/Transport.cpp` | By reading | Fixed |
| 8 | DataConsumer statistics count messages that were never sent | `RTC/DataConsumer.cpp` | By reading | Fixed |
| 9 | Transport statistics count RTP packets that were never sent | `RTC/Transport.cpp` | By reading | Fixed |
| 10 | 'connected' is notified although the sending SRTP session could not be created | `RTC/WebRtcTransport.cpp` | By reading | Fixed |
| 11 | Layers are chosen without taking into account the overhead of the packets ([#2122](https://github.com/versatica/mediasoup/issues/2122)) | `RTC/Transport.cpp` | By reading | Fixed |
| 12 | AudioLevelObserver ignores Producers that send long packets ([#1022](https://github.com/versatica/mediasoup/issues/1022)) | `RTC/AudioLevelObserver.cpp` | By reading | Fixed |
| 13 | A SVC Consumer never sends anything if there is no BWE and a single spatial layer | `RTC/SvcProducerStreamManager.cpp` | Reproduced | Fixed |
| 14 | Retransmissions may keep a full link full | `RTC/RTP/RtpStreamSend.cpp` | By reading, reproduced in Rust | Fixed with transport feedback |
| 15 | Consumers take turns in every distribution of the bitrate | `RTC/BWE/BitrateAllocator.cpp` | By reading, reproduced in Rust | Fixed |
| 16 | Late packets are judged by the layers of long ago | `RTC/RTP/Codecs/PayloadDescriptorHandler.hpp` | By reading, reproduced in Rust | Fixed |
| 17 | The SCTP association is closed if messages of hundreds of streams are abandoned at once | `RTC/SCTP/tx/OutstandingData.cpp` | By reading, reproduced in Rust | Fixed |
| 18 | Resetting hundreds of SCTP streams at once resets none of them | `RTC/SCTP/association/StreamResetHandler.cpp` | By reading, reproduced in Rust | Fixed |
| 19 | The available bitrate is underestimated in a link that is almost full | BWE | By reading, reproduced in Rust | Fixed with transport feedback |
| 20 | Layers that start again are not used for some seconds | `RTC/SimulcastProducerStreamManager.cpp`, `RTC/SvcProducerStreamManager.cpp` | By reading, reproduced in Rust | Fixed |
| 21 | The lowest layer is stopped again and again because of its own key frames | `RTC/BWE/BitrateAllocator.cpp`, `RTC/RTP/RtpStreamRecv.cpp` | By reading, reproduced in Rust | Fixed with transport feedback, except in links with short queues |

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
- **Cause 2, fixed in Rust**: if nothing is sent (video turned off and no audio), neither `AlrDetector` nor the delay based state are ever updated, so there is no probing at all. In Rust the former advances with time and what was measured before a silence of 2 seconds is not taken as congestion. Since periodic probing may then be due soon after the media starts, the desired bitrate is updated before it. Otherwise it may still be 0, which does not limit the bursts.
- **Cause 3, fixed in Rust**: while loss limited, `LossBasedController` does not let the estimation exceed 1.2 or 1.5 times the acknowledged bitrate. An SFU cannot send more unless a higher layer fits, so without a single loss it may remain limited forever. In Rust that limit no longer applies once the hold is over, the estimation was not reduced in 4 seconds and the average loss is 2% at most.
- **Evidence**: in simulations with 5 sets of layers, 3 limits and 10 seeds each, in which the limit lasts 3 minutes, the highest layer was not back 2 minutes after removing it in 35 of 150 runs with just the cause 1 fixed, and in none with all of them fixed. While the limit exists the sent bitrate is similar on average, but in some cases it is lower (from 300 to 236 kbps in the worst one) since it is no longer frozen. Not checked with a real browser.
- **Cause 4, mitigated in Rust**: jitter is taken as congestion. `TrendlineEstimator` keeps its threshold at the minimum even with 30 ms of jitter, and exceeding it for 10 ms is enough. Each false overuse reduces the estimation to 0.85 times the acknowledged bitrate, which in a SFU is what the chosen layers take rather than what the link allows. So a lower layer is chosen, the next false overuse starts from there, and so on. In Rust the threshold must be exceeded for 150 ms, or for 10 ms if the trend is higher than 15, which means that a queue is really growing.
  - In simulations with layers of 190, 440 and 1540 kbps the average sent went from 116 to 1123 kbps with 30 ms of jitter, and from 7 to 1422 kbps with 15 ms of jitter that changes slowly. The latter still fails with 25 ms (13 kbps).
  - The price is a later reaction to a real congestion. When a link of 5 Mbps falls to 300 kbps while 440 kbps are sent, packets wait for more than 200 ms during 0.84 seconds rather than 0.56, and in a link of 800 kbps that is full the 95th percentile of the wait goes from 73 to 79 ms. Not checked with a real network.
- **Discarded for jitter**: not reducing the estimation in ALR (it ignores links that get narrow, with waits of 1 second), a threshold proportional to the measured jitter (the queues it allows are much longer), and comparing the trend with a multiple of the threshold instead of 15 (the threshold grows along with the trend, so it never applies).
- **Discarded**: forgetting the capacity of the link after 30 seconds without congestion, as `WebRTC-Bwe-AimdFastRecovery` does in libwebrtc. In simulations with a fixed desired bitrate the highest layer sometimes took almost a minute to come back once a limit was gone. With Chromium and a relay that limits the bitrate it takes 1 to 3 seconds with or without it, since the desired bitrate changes all the time and each increase probes. Without those probes it takes 3 to 11 seconds, and forgetting the capacity does not improve it either.
- **Discarded**: periodic probing out of ALR while the estimation is lower than the desired bitrate. It helps with jitter, but the bursts reduce what is sent through links that really are limited (up to 20% less, even if the period is doubled each time).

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

### 11. Layers are chosen without taking into account the overhead of the packets

- **What**: reported as [versatica/mediasoup#2122](https://github.com/versatica/mediasoup/issues/2122). The available bitrate includes the overhead of the transport and SRTP, but the bitrates of the layers that it is compared with do not. Neither does the desired bitrate.
- **Consequence**: a layer that does not fit may be chosen. The difference is around 4% in video and much higher in audio.
- **Fix in Rust**: the overhead, along with what the packets gain or lose when their header extensions are replaced, is added according to the packet rate of each layer. The statistics do not change.

### 12. AudioLevelObserver ignores Producers that send long packets

- **What**: reported as [versatica/mediasoup#1022](https://github.com/versatica/mediasoup/issues/1022). It needs 10 packets per interval, which with 30 ms packets do not fit in the minimum interval of 250 ms.
- **Fix in Rust**: it needs 200 ms of audio, or 10 packets if they are shorter than 20 ms.

### 13. A SVC Consumer never sends anything if there is no BWE and a single spatial layer

- **What**: `RecalculateTargetLayers()` ignores the spatial layers whose measured bitrate is 0, which is the case of all of them when the first packet arrives. With several spatial layers, they are chosen again once their activity changes, but with a single one nothing does it.
- **Trigger**: a stream with a single spatial layer and several temporal ones (`L1T3`), a Transport without BWE (a DirectTransport or `enableBwe: false`), and a Consumer created before the first packet.
- **Consequence**: the Consumer sends nothing until something else makes it choose layers, such as being paused and resumed.
- **Possible fix**: do not require bitrate when there is a single spatial layer.

### 14. Retransmissions may keep a full link full

- **What**: the only limit of the retransmissions is 2 packets every 10 ms per stream, almost 2 Mbps, no matter the available bitrate. In a full link they are lost as well, so they are requested again. The available bitrate does not go down because it is never lower than the bitrate that is received, which is the capacity of the link.
- **Trigger**: the capacity of the link drops below what is being sent. Measured with Chromium and an emulated link whose queue holds 300 ms: usually it lasts 1 or 2 seconds, but with 3 videos it once took the whole 30 seconds that were measured, with 12000 packets dropped.
- **Fix in Rust**: video retransmissions take what everything else leaves of the available bitrate, or 10% of it if that is more. Not without transport feedback (just REMB or nothing), since then the available bitrate may be well below the real one. The ones that do not fit are skipped, since they are requested again if they are still needed. With a 10% of random losses in a link that is not full, videos freeze as much as before. With 25% rather than 10%, they were not better.

### 15. Consumers take turns in every distribution of the bitrate

- **What**: in every distribution the order of the Consumers with the same priority is rotated, so that the first one does not always get what remains. If there is not enough for all of them, the one that goes first takes the bitrate of the one that had it. The hysteresis does not avoid it, since it is just a higher price.
- **Consequence**: with 2 videos in a link where just one fits, they were stopped and resumed every 60 ms in turns. Resuming needs a key frame, which did not arrive on time, so none of them was properly seen. The same happens with the higher layers.
- **Fix in Rust**: the ones with a higher current option go first. The others remain stopped, or with lower layers, until there is enough bitrate or those that had it lose it. The order is only rotated among those with the same option.

### 16. Late packets are judged by the layers of long ago

- **What**: `FrameIdList` keeps the latest layer changes to know the layer that applies to a reordered frame, but old ones are only removed when there is another change. Half a cycle of frame ids later (about 9 minutes at 30 fps in VP8 and VP9), they look newer than any frame.
- **Trigger**: a Consumer that got a lower layer and then a higher one, no more changes for that time, and a reordered or retransmitted packet of the higher layer.
- **Consequence**: such packets are dropped for another half a cycle. If it got a higher layer and then a lower one, packets that it cannot decode are sent instead.
- **Fix in Rust**: old changes are removed in every new frame, and all of them when the stream is replaced.

### 17. The SCTP association is closed if messages of hundreds of streams are abandoned at once

- **What**: `AddForwardTsn()` and `AddIForwardTsn()` skip all the abandoned messages in a single chunk, which has an entry per stream, and send nothing if it does not fit in the packet. It is then never sent.
- **Trigger**: a transport with more than about 290 ordered streams (145 with message interleaving) that discard messages at once because of `maxRetransmits` or `maxPacketLifeTime`.
- **Consequence**: the peer never acknowledges those messages, so the association is closed after too many retransmissions.
- **Fix in Rust**: skip just the messages that fit. The others go in the next chunks.

### 18. Resetting hundreds of SCTP streams at once resets none of them

- **What**: `AddStreamResetRequest()` cancels the reset of all the streams if they do not fit in a single request.
- **Trigger**: closing more than 578 DataConsumers of a transport at once.
- **Consequence**: the remote side does not know that those data channels are closed.
- **Fix in Rust**: as many streams as fit go in each request.

### 19. The available bitrate is underestimated in a link that is almost full

- **Cause 1**: `ProbeBitrateEstimator` just counts the packets generated for the burst, but the media sent in the meantime uses the same link, so the result is what the media leaves. It rarely happened since each frame was sent at once, but it does if the media is paced. With a pacer, in a link of 2.5 Mbps more than half of the probes measured less than 2 Mbps. **Fix in Rust**: the media sent during the burst counts for the bitrate, but not to tell whether enough of the burst came back.
- **Cause 2**: an overuse reduces the estimation to 0.85 times the acknowledged bitrate, which is an average of 1 second or more. An overuse is usual right after sending a higher layer, when the average is still the one of the previous layer. **Fix in Rust**: use the bitrate acknowledged during the last 150 ms if it is higher. As in the average, the send rate limits it, since packets held by the network arrive together.
- **Cause 3**: frames are sent at once, so they fill the queue of the link, which is taken as congestion. **Fix in Rust**: video is always paced while transport feedback is received. Before, just if L4S was enabled. Without it the available bitrate is not measured, so packets would wait for up to 250 ms all the time.
- **Evidence**: measured with Chromium, 2 videos and an emulated link, with the previous Rust worker and with the fixed one (average of 8 runs of each). In a link of 2.5 Mbps it receives 1610 rather than 1389 kbps, each video shows 11.0 rather than 10.1 frames per second, and it is frozen during 3.7 rather than 4.4 of 14 seconds. Packets wait for more than 200 ms during 0.1 rather than 1.4 seconds. If the link then falls to 800 kbps they do it during 1.1 of 10 seconds in both cases. With 30 ms of jitter or 10% of losses there is no clear difference.
- **Discarded**: just pacing. Videos freeze less, but because of the cause 1 less is received (1067 rather than 1336 kbps, average of 3 runs).
- **Discarded**: during an overuse, use the bitrate of the last 150 ms even if it is lower than the average (always, if the trend is high or if the overuse lasts 100 or 200 ms), to react sooner if the link gets narrow. The waits were not clearly shorter.

### 20. Layers that start again are not used for some seconds

- **What**: `GetBitrateOptions()` ignores the layers whose measured bitrate is 0. The bitrate is distributed when a stream starts, with its first packet, and nothing was measured yet. It is then not distributed again until the available bitrate is updated, which may be 5 seconds later.
- **Trigger**: a Transport with BWE, and streams or layers that did not send media for longer than the window in which their bitrate is measured (2.5 seconds). For instance, because the endpoint stops those that nobody wants, or because all the Consumers were paused and the endpoint stopped everything.
- **Consequence**: the Consumer keeps a lower layer in the meantime, or gets nothing if all of them stopped.
- **Fix in Rust**: once a stream starts after such a silence, the Consumers that do not have their best layers ask for bitrate every 250 ms until the whole window elapses.
- **Evidence**: a layer stopped for 4 seconds or more comes back in 0.3 rather than 2.0 to 4.8 seconds with Chromium, and in 0.3 rather than 1.4 to 4.6 with Firefox. With Chromium and an emulated link of 1.3 Mbps, in which the layer fits, in 0.3 rather than 1.7 to 3.6 seconds.
- **Side effect**: if the link is too narrow for the layer (700 kbps, and a layer of 800), it is tried for 1 or 2 seconds each time it starts. Before, just in some of them. The frames that are shown are about the same.

### 21. The lowest layer is stopped again and again because of its own key frames

- **What**: a layer that does not fit in the available bitrate is stopped right away, and resuming it takes a key frame, which is what makes it not fit again. It is noticed with a single spatial layer and temporal ones (`L1T3`) whose key frames are big, such as a shared screen: in 1920x1080 they take about 300 KB, as much as 2.5 seconds of the lowest temporal layer.
- **Cause 1**: the bitrate of a layer is measured over the time elapsed since its first packet until the window (2.5 seconds) is filled, so at first it is mostly the one of the key frame. The layer seems not to fit and it does not even start. **Fix in Rust**: key frames count as spread over the whole window once there is something else to measure.
- **Cause 2**: any fall of the available bitrate below the one of the layer stops it, no matter how short it is. So does a key frame, which makes the layer look about twice as big until it leaves the window. **Fix in Rust**: a Consumer that is sending the spatial layer of its lowest option keeps that option if the others, which get the same as always, leave at least half of its bitrate. It is just one Consumer of each Transport, for up to 7 seconds in a row since it does not fit, never while others with more priority are stopped nor above the maximum outgoing bitrate or the one that the receiver asks for (REMB).
- **Cause 3**: the pacer sent key frames as fast as needed not to hold any packet for longer than 250 ms (at once in C++), which is several times faster than the link, so the available bitrate fell. For instance, from 1691 to 494 kbps within 0.3 seconds. **Fix in Rust**: up to twice the available bitrate, unless packets would wait for much longer than 500 ms.
- **Evidence**: measured with Chromium (1920x1080, 15 fps, 2.3 Mbps, `L1T3`, a moving picture) and an emulated link, in runs of 12 seconds. With 1.5 Mbps between 2.4 and 4.1 frames per second are shown (18 runs) rather than 0.1, 0.3 and 0.6, and with 2 Mbps between 4.3 and 6.7 (10 runs) rather than 0.8 and 4.1. In 300 simulated links the screen is frozen for 3.5 rather than 7.6 of 20 seconds, while nothing changes for cameras with simulcast. If the screen shares the link with 2 cameras, it is frozen for between 5.1 and 5.7 (4 measurements) rather than 6.9 seconds, and the cameras for about the same. If the link of a camera falls to 80 kbps, a bit less than its lowest layer, it is frozen for 5.1 rather than 9.8 seconds and the queue of the link is full for 1.7 rather than 1.1.
- **Not fixed**: if the link is about as wide as the lowest layer, that fits but there is no room for its key frames, so nothing is seen as before. Now the queue of the link is also full for longer: in simulated links that fall to 1 and 1.1 Mbps, for 45 and 50 rather than 7 and 10 of 60 seconds. With Chromium and links of 0.95 to 1.05 Mbps the audio loses at most 0.5% of its packets in both cases.
- **Not fixed**: if the queue of a narrow link holds just 100 ms, big key frames lose packets and are replaced by others before they are completed.
- **Not fixed**: a video with a key frame every 0.5 seconds seems to take less until the window is filled, so if it does not fit it may be sent for the first 7 seconds. If each key frame was measured over the time elapsed, a shared screen would seem to take much more whenever several viewers start to watch it one after another, since each of them asks for one.
- **Discarded**: sending at up to 1.5 times the available bitrate, or holding packets for up to 500 ms or 2 seconds no matter the bitrate. Screens freeze a bit less, but the video of cameras is delayed for longer. Raising the limit of 500 ms to 2 seconds does not help screens, and it delays those without temporal layers for 100 ms more.
- **Discarded**: keeping layers that do not fit for just 3 seconds, or for at most 3 of every 6 seconds so that the queue is not full for that long. With Chromium and 1 to 1.5 Mbps layers that fit are stopped.
- **Discarded**: giving nothing else to the other Consumers while a layer is kept, so that its place is still there once the bitrate recovers. The screen that shares the link with 2 cameras is frozen for 4.9 seconds, but the others would have to wait for it to start or to go to a higher layer.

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
- `RTC/NackGenerator.cpp`: a packet is forgotten right after its 10th NACK, so it is ignored if it then arrives by RTX. Same in Rust.
- `RTC/SCTP/association/Association.cpp`: an ABORT chunk that answers our INIT is discarded, since its verification tag is compared with 0 while there is no TCB. The rejection is not noticed and INIT is sent again until the retries run out. Same in Rust, where it was reproduced.

## Other issues reported in the original repository

Checked among the ones open in December 2026.

- [#2119](https://github.com/versatica/mediasoup/issues/2119): Chrome keeps on requesting key frames of the probation stream. Same in Rust. It just wastes some RTCP traffic, and avoiding it requires probing with retransmissions of real packets instead.
- [#1616](https://github.com/versatica/mediasoup/issues/1616): freezes with VP9 SVC and losses. According to the analysis in the issue it is a bug of libwebrtc, so there is nothing to fix here.
- [#1370](https://github.com/versatica/mediasoup/issues/1370): sorted containers with 16 bits sequence numbers as keys. Not in Rust, `NackGenerator` unwraps them.
- [#2117](https://github.com/versatica/mediasoup/issues/2117): short writes with `io_uring` over TCP. Not in Rust, it does not use `io_uring`.
