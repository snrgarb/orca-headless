//! A fixed-capacity byte ring for per-PTY scrollback.
//!
//! Bytes are appended as the PTY produces them; once the buffer is full the
//! oldest bytes are dropped, so `snapshot` always returns the most recent
//! `capacity` bytes. The ring never grows past its capacity.

use std::collections::VecDeque;

/// A fixed-capacity scrollback buffer.
#[derive(Debug)]
pub struct RingBuffer {
    capacity: usize,
    data: VecDeque<u8>,
}

impl RingBuffer {
    /// Create a ring holding at most `capacity` bytes (at least one).
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            data: VecDeque::new(),
        }
    }

    /// Append `bytes`, dropping the oldest data when the ring overflows.
    pub fn push(&mut self, bytes: &[u8]) {
        if bytes.len() >= self.capacity {
            self.data.clear();
            self.data
                .extend(bytes[bytes.len() - self.capacity..].iter().copied());
            return;
        }
        let overflow = self.data.len() + bytes.len();
        if overflow > self.capacity {
            let drop = overflow - self.capacity;
            self.data.drain(..drop);
        }
        self.data.extend(bytes.iter().copied());
    }

    /// The buffered bytes, oldest first.
    pub fn snapshot(&self) -> Vec<u8> {
        self.data.iter().copied().collect()
    }

    /// Number of buffered bytes.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Whether the ring holds no bytes.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// The configured capacity.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Whether data has been dropped to stay within capacity.
    pub fn truncated(&self) -> bool {
        self.data.len() == self.capacity
    }
}

#[cfg(test)]
mod tests {
    use super::RingBuffer;

    #[test]
    fn keeps_everything_under_capacity() {
        let mut ring = RingBuffer::new(8);
        ring.push(b"abc");
        assert_eq!(ring.snapshot(), b"abc");
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn wraps_around_and_keeps_the_tail() {
        let mut ring = RingBuffer::new(4);
        ring.push(b"abcdefg");
        assert_eq!(ring.snapshot(), b"defg");
        ring.push(b"hi");
        assert_eq!(ring.snapshot(), b"fghi");
        assert!(ring.truncated());
    }

    #[test]
    fn a_chunk_larger_than_capacity_keeps_its_tail() {
        let mut ring = RingBuffer::new(3);
        ring.push(b"0123456789");
        assert_eq!(ring.snapshot(), b"789");
    }

    #[test]
    fn empty_push_is_a_no_op() {
        let mut ring = RingBuffer::new(4);
        ring.push(b"");
        assert!(ring.is_empty());
        assert_eq!(ring.capacity(), 4);
    }
}
