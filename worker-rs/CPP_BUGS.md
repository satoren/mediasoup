# Bugs found in the C++ worker

Bugs of the C++ worker (`worker/`) noticed while porting it and while comparing both workers. Lines refer to the sources in this repository. Nothing in `worker/` has been changed because of them.

- **Reproduced**: seen with the C++ worker running.
- **By reading**: deduced from the code, not triggered.

| # | Bug | Evidence | Rust worker |
| --- | --- | --- | --- |
| 1 | [Buffered packets are sent with the MID of another Consumer](#1-buffered-packets-are-sent-with-the-mid-of-another-consumer) | Reproduced | Fixed |
| 2 | [The available bitrate stays low once the limit is gone](#2-the-available-bitrate-stays-low-once-the-limit-is-gone) | Reproduced | Same |
| 3 | [Late packets may not be stored around a timestamp wrap](#3-late-packets-may-not-be-stored-around-a-timestamp-wrap) | By reading | Same |
| 4 | [An unnegotiated FORWARD-TSN aborts the peer but not the association](#4-an-unnegotiated-forward-tsn-aborts-the-peer-but-not-the-association) | By reading | Same |
| 5 | [`Shutdown()` during the SCTP handshake may stall](#5-shutdown-during-the-sctp-handshake-may-stall) | By reading | Same |

## 1. Buffered packets are sent with the MID of another Consumer

- **Where**: `Consumer::SendRtpPacket()`, in the loop over `targetLayerRetransmissionBuffer` (`src/RTC/Consumer.cpp`).
- **What**: `Router::OnTransportProducerRtpPacketReceived()` writes the MID of each Consumer in the packet before giving it to that Consumer. Packets that arrive before the first one of the key frame that a Consumer waits for are stored in `targetLayerRetransmissionBuffer` as a clone shared by all the Consumers of the Producer. The clone keeps the MID of the Consumer that made it, and it is not updated when the packet is finally sent.
- **Trigger**: a Producer with several Consumers, and packets of a key frame that arrive out of order while more than one Consumer waits for it (resume, layer switch).
- **Consequence**: those packets carry a wrong MID. A receiver that uses BUNDLE and looks at the MID first may give them to another m-section or drop them.
- **Possible fix**: update the MID also in that loop.

## 2. The available bitrate stays low once the limit is gone

- **Where**: bandwidth estimation. Already reported as [versatica/mediasoup#2045](https://github.com/versatica/mediasoup/issues/2045).
- **What**: after a congestion, `availableOutgoingBitrate` may remain far below what the network allows.
- **Trigger**: seen with Chromium behind a relay limited to 900 kbps. In some of the runs the estimation stayed at around 300 kbps, with both workers alike.
- **Consequence**: Consumers get lower layers than they could.

## 3. Late packets may not be stored around a timestamp wrap

- **Where**: `RetransmissionBuffer::Insert()`, last branch ("in between oldest and newest packets"), `src/RTC/RTP/RetransmissionBuffer.cpp`.
- **What**: the timestamp of the packet is compared with the ones of its neighbours with the plain `>=` and `<=` operators, while the rest of the method uses `Utils::Number::IsHigherThan()` and `IsLowerThan()`, which consider the wrap.
- **Trigger**: a packet that arrives late and fills a gap just when the 32 bits RTP timestamp wraps (once every 13 hours at 90 kHz, starting at a random value).
- **Consequence**: minor. That packet cannot be retransmitted.

## 4. An unnegotiated FORWARD-TSN aborts the peer but not the association

- **Where**: `Association::HandleReceivedAnyForwardTsnChunk()`, `src/RTC/SCTP/association/Association.cpp`.
- **What**: it sends an ABORT chunk and notifies the error, but the local association remains open.
- **Trigger**: a peer that violates the protocol.
- **Consequence**: minor. The association remains until its retransmissions fail.

## 5. `Shutdown()` during the SCTP handshake may stall

- **Where**: `Association::Shutdown()`, `src/RTC/SCTP/association/Association.cpp`.
- **What**: if there is a TCB but the handshake has not finished, it stops the T1 timers and moves to SHUTDOWN_PENDING, so a lost COOKIE-ECHO or COOKIE-ACK chunk is not sent again.
- **Consequence**: none in practice, since Transports use `Close()`.
