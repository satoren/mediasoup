//! Memory of the datagrams that wait to be sent.

/// Enough for any datagram that fits in the MTU of a common network.
const BUFFER_LEN: usize = 1500;

/// Buffers of datagrams already sent, which are used by the next ones.
pub(super) struct BufferPool {
    /// All of them have a capacity of [`BUFFER_LEN`]. Their content is meaningless.
    buffers: Vec<Vec<u8>>,
    max_buffers: usize,
}

impl BufferPool {
    pub(super) fn new(max_buffers: usize) -> Self {
        Self {
            buffers: Vec::new(),
            max_buffers,
        }
    }

    pub(super) fn copy(&mut self, data: &[u8]) -> Vec<u8> {
        // They are not frequent, and keeping them would take much memory.
        if data.len() > BUFFER_LEN {
            return data.to_vec();
        }

        // NOTE: The last one is the most recently used, so it is likely in the CPU cache.
        let mut buffer = self
            .buffers
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(BUFFER_LEN));

        buffer.clear();
        buffer.extend_from_slice(data);

        buffer
    }

    /// Takes any buffer, but only keeps those with the length of the ones of the pool.
    pub(super) fn recycle(&mut self, buffer: Vec<u8>) {
        if buffer.capacity() == BUFFER_LEN && self.buffers.len() < self.max_buffers {
            self.buffers.push(buffer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_reused() {
        let mut pool = BufferPool::new(2);
        let buffer = pool.copy(&[1; BUFFER_LEN]);
        let address = buffer.as_ptr();

        pool.recycle(buffer);

        let buffer = pool.copy(&[2; 3]);

        assert_eq!(buffer, [2; 3]);
        assert_eq!(buffer.as_ptr(), address);
        assert!(pool.buffers.is_empty());

        // The number of them has a limit.
        for buffer in [buffer, pool.copy(b"a"), pool.copy(b"b")] {
            pool.recycle(buffer);
        }

        assert_eq!(pool.buffers.len(), 2);
    }

    #[test]
    fn buffers_of_other_lengths_are_not_kept() {
        let mut pool = BufferPool::new(2);

        pool.recycle(vec![1; 3]);
        assert!(pool.buffers.is_empty());

        let buffer = pool.copy(&[1; BUFFER_LEN + 1]);

        assert_eq!(buffer, [1; BUFFER_LEN + 1]);
        pool.recycle(buffer);
        assert!(pool.buffers.is_empty());
    }
}
