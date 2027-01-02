//! Memory of the packets sent to Consumers.

use crate::rtc::rtp::packet::Packet;

/// Those waiting in the pacers go back to the pool once they are sent, so it must be enough for the ones that
/// wait at the same time, which are about a frame for each Consumer. They take up to about 10 MB, just if so
/// many were ever waiting.
const MAX_PACKETS: usize = 4096;

/// Packets already sent, whose memory is used by the next ones. There is a copy per Consumer that lives
/// until it is encrypted and sent, so this makes all of them use memory that is likely in the CPU cache.
///
/// They are boxed so that they go through the Consumer and the Router, and come back, without being moved
/// in memory.
#[derive(Default)]
pub(crate) struct PacketPool {
    /// Their content is meaningless.
    #[allow(clippy::vec_box)]
    packets: Vec<Box<Packet>>,
}

impl PacketPool {
    pub(crate) fn copy(&mut self, original: &Packet) -> Box<Packet> {
        // NOTE: The last one is the most recently used.
        match self.packets.pop() {
            Some(mut packet) => {
                packet.copy_to_send_from(original);

                packet
            }
            None => Box::new(original.clone_to_send()),
        }
    }

    pub(crate) fn recycle(&mut self, packet: Box<Packet>) {
        if self.packets.len() < MAX_PACKETS {
            self.packets.push(packet);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc::consts::RTX_OVERHEAD;
    use crate::rtc::srtp::GCM_TAG_LEN;

    fn packet(payload_len: usize) -> Box<Packet> {
        let mut packet = Box::new(Packet::new());

        packet.set_ssrc(payload_len as u32);
        assert!(packet.set_payload(&vec![1; payload_len]));

        packet
    }

    #[test]
    fn nothing_remains_of_recycled_packets() {
        let mut pool = PacketPool::default();

        for (recycled_len, len) in [(1000, 10), (10, 1000), (0, 10)] {
            let mut recycled = packet(recycled_len);

            assert!(recycled.rtx_encode(1, 2, 3));
            recycled.set_capture_at_us(4);
            recycled.buffer_mut().fill(0xFF);
            pool.recycle(recycled);

            let original = packet(len);
            let copy = pool.copy(&original);

            assert!(pool.packets.is_empty());
            assert_eq!(format!("{copy:?}"), format!("{original:?}"));
        }
    }

    #[test]
    fn copies_have_room_for_what_sending_adds() {
        let mut pool = PacketPool::default();
        let original = packet(1000);

        // The first one is new, and the other one reuses memory that is shorter than needed.
        for recycled in [None, Some(packet(1000))] {
            if let Some(mut recycled) = recycled {
                recycled.buffer_mut().truncate(20);
                recycled.buffer_mut().shrink_to_fit();
                pool.recycle(recycled);
            }

            let mut copy = pool.copy(&original);
            let capacity = copy.buffer_mut().capacity();
            let len = copy.len();

            assert!(copy.rtx_encode(1, 2, 3));
            assert_eq!(copy.len(), len + RTX_OVERHEAD);
            copy.buffer_mut().extend_from_slice(&[0; GCM_TAG_LEN]);
            assert_eq!(copy.buffer_mut().capacity(), capacity);
        }
    }

    #[test]
    fn it_is_bounded() {
        let mut pool = PacketPool::default();

        for _ in 0..MAX_PACKETS + 5 {
            pool.recycle(packet(1));
        }

        assert_eq!(pool.packets.len(), MAX_PACKETS);
    }
}
