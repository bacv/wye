use std::collections::VecDeque;

pub const KEPT_BYTES: usize = 64 * 1024;

/// The last output of a session, so that a terminal that attaches does not
/// start with an empty screen.
pub struct Backlog {
    bytes: VecDeque<u8>,
    limit: usize,
}

impl Backlog {
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::with_capacity(limit),
            limit,
        }
    }

    pub fn push(&mut self, output: &[u8]) {
        let kept = &output[output.len().saturating_sub(self.limit)..];
        let overflow = (self.bytes.len() + kept.len()).saturating_sub(self.limit);
        self.bytes.drain(..overflow);
        self.bytes.extend(kept);
    }

    #[must_use]
    pub fn contents(&self) -> Vec<u8> {
        self.bytes.iter().copied().collect()
    }
}

impl Default for Backlog {
    fn default() -> Self {
        Self::new(KEPT_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_everything_up_to_the_limit() {
        let mut backlog = Backlog::new(8);
        backlog.push(b"abc");
        backlog.push(b"def");
        assert_eq!(backlog.contents(), b"abcdef");
    }

    #[test]
    fn drops_the_oldest_bytes_beyond_the_limit() {
        let mut backlog = Backlog::new(8);
        backlog.push(b"abcdef");
        backlog.push(b"ghij");
        assert_eq!(backlog.contents(), b"cdefghij");
    }

    #[test]
    fn a_push_longer_than_the_limit_keeps_its_end() {
        let mut backlog = Backlog::new(4);
        backlog.push(b"ab");
        backlog.push(b"0123456789");
        assert_eq!(backlog.contents(), b"6789");
    }

    #[test]
    fn the_default_keeps_64_kib() {
        let mut backlog = Backlog::default();
        backlog.push(&vec![1; KEPT_BYTES + 10]);
        assert_eq!(backlog.contents().len(), 64 * 1024);
    }
}
