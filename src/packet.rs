use std::ops::Range;

use crate::secure::{ANSWER_OVERHEAD, FirstMessage, TAG_LEN};

/// Small enough to pass `WireGuard` and most tunnels inside it unfragmented.
pub const MAX_DATAGRAM: usize = 1200;
pub const SEALED_HEADER_LEN: usize = 1 + ID_LEN + NUMBER_LEN;
/// How much longer a sealed packet is than its payload.
pub const SEALED_OVERHEAD: usize = SEALED_HEADER_LEN + TAG_LEN;
/// The most plaintext one sealed packet carries.
pub const MAX_PAYLOAD: usize = MAX_DATAGRAM - SEALED_OVERHEAD;
pub const MAX_ANSWER_PAYLOAD: usize = MAX_DATAGRAM - ANSWER_HEADER_LEN - ANSWER_OVERHEAD;
pub const MAX_ACK_RANGES: usize = 16;
pub const DATA_HEADER_LEN: usize = 1 + 8 + 2;
pub const CLOSE_LEN: usize = 1 + 8;

const ID_LEN: usize = 4;
const NUMBER_LEN: usize = 8;
const ANSWER_HEADER_LEN: usize = 1 + 2 * ID_LEN;
const ACK_HEADER_LEN: usize = 1 + 4 + 8 + 1;
const RANGE_LEN: usize = 16;

const INITIATION: u8 = 1;
const ANSWER: u8 = 2;
const SEALED: u8 = 3;

const PING: u8 = 1;
const ACK: u8 = 2;
const DATA: u8 = 3;
const CLOSE: u8 = 4;

/// One UDP datagram. Ids name the receiving end's connection, so one port
/// carries any number of them.
#[derive(Debug, PartialEq, Eq)]
pub enum Datagram<'a> {
    /// Padded to `MAX_DATAGRAM`, so that the answer is never longer.
    Initiation { sender: u32, first: FirstMessage },
    Answer {
        receiver: u32,
        sender: u32,
        message: &'a [u8],
    },
    /// The packet number is the nonce.
    Sealed {
        receiver: u32,
        number: u64,
        sealed: &'a [u8],
    },
}

/// Which packets of the other end arrived, newest range first, and how far
/// into the stream the other end may send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ack {
    pub delay_micros: u32,
    pub limit: u64,
    pub ranges: Vec<Range<u64>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    /// Asks for an acknowledgement and nothing else.
    Ping,
    Ack(Ack),
    Data {
        offset: u64,
        bytes: &'a [u8],
    },
    /// The sender's stream ends at `end`; it reads nothing more.
    Close {
        end: u64,
    },
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("a malformed frame")]
pub struct Malformed;

#[must_use]
pub fn parse(bytes: &[u8]) -> Option<Datagram<'_>> {
    let (&kind, rest) = bytes.split_first()?;
    let (receiver, rest) = take_u32(rest)?;

    match kind {
        INITIATION if bytes.len() == MAX_DATAGRAM => Some(Datagram::Initiation {
            sender: receiver,
            first: *rest.first_chunk()?,
        }),
        ANSWER => {
            let (sender, message) = take_u32(rest)?;

            Some(Datagram::Answer {
                receiver,
                sender,
                message,
            })
        }
        SEALED => {
            let (number, sealed) = take_u64(rest)?;

            (sealed.len() >= TAG_LEN).then_some(Datagram::Sealed {
                receiver,
                number,
                sealed,
            })
        }
        _ => None,
    }
}

#[must_use]
pub fn initiation(sender: u32, first: &FirstMessage) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(MAX_DATAGRAM);
    bytes.push(INITIATION);
    bytes.extend_from_slice(&sender.to_be_bytes());
    bytes.extend_from_slice(first);
    bytes.resize(MAX_DATAGRAM, 0);

    bytes
}

#[must_use]
pub fn answer(receiver: u32, sender: u32, message: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(ANSWER_HEADER_LEN + message.len());
    bytes.push(ANSWER);
    bytes.extend_from_slice(&receiver.to_be_bytes());
    bytes.extend_from_slice(&sender.to_be_bytes());
    bytes.extend_from_slice(message);

    bytes
}

/// A buffer that starts with the header of a sealed packet and has room for
/// the sealed payload after it.
#[must_use]
pub fn sealed(receiver: u32, number: u64, payload_len: usize) -> Vec<u8> {
    let mut bytes = vec![0; SEALED_HEADER_LEN + payload_len + TAG_LEN];
    bytes[0] = SEALED;
    bytes[1..=ID_LEN].copy_from_slice(&receiver.to_be_bytes());
    bytes[1 + ID_LEN..SEALED_HEADER_LEN].copy_from_slice(&number.to_be_bytes());

    bytes
}

pub fn frames(mut payload: &[u8]) -> Result<Vec<Frame<'_>>, Malformed> {
    let mut frames = Vec::new();
    while let Some((&kind, rest)) = payload.split_first() {
        let (frame, rest) = frame(kind, rest).ok_or(Malformed)?;
        frames.push(frame);
        payload = rest;
    }

    Ok(frames)
}

pub fn put_ping(out: &mut Vec<u8>) {
    out.push(PING);
}

/// The data itself follows the header.
pub fn put_data_header(out: &mut Vec<u8>, offset: u64, len: u16) {
    out.push(DATA);
    out.extend_from_slice(&offset.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
}

pub fn put_close(out: &mut Vec<u8>, end: u64) {
    out.push(CLOSE);
    out.extend_from_slice(&end.to_be_bytes());
}

fn frame(kind: u8, rest: &[u8]) -> Option<(Frame<'_>, &[u8])> {
    match kind {
        PING => Some((Frame::Ping, rest)),
        ACK => {
            let (ack, rest) = Ack::take(rest)?;

            Some((Frame::Ack(ack), rest))
        }
        DATA => {
            let (offset, rest) = take_u64(rest)?;
            let (len, rest) = take_u16(rest)?;
            let (bytes, rest) = rest.split_at_checked(usize::from(len))?;

            Some((Frame::Data { offset, bytes }, rest))
        }
        CLOSE => {
            let (end, rest) = take_u64(rest)?;

            Some((Frame::Close { end }, rest))
        }
        _ => None,
    }
}

fn take_u16(bytes: &[u8]) -> Option<(u16, &[u8])> {
    let (value, rest) = bytes.split_first_chunk()?;

    Some((u16::from_be_bytes(*value), rest))
}

fn take_u32(bytes: &[u8]) -> Option<(u32, &[u8])> {
    let (value, rest) = bytes.split_first_chunk()?;

    Some((u32::from_be_bytes(*value), rest))
}

fn take_u64(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let (value, rest) = bytes.split_first_chunk()?;

    Some((u64::from_be_bytes(*value), rest))
}

impl Ack {
    #[must_use]
    pub const fn encoded_len(ranges: usize) -> usize {
        ACK_HEADER_LEN + ranges * RANGE_LEN
    }

    pub fn put(&self, out: &mut Vec<u8>) {
        out.push(ACK);
        out.extend_from_slice(&self.delay_micros.to_be_bytes());
        out.extend_from_slice(&self.limit.to_be_bytes());
        out.push(self.ranges.len() as u8);
        for range in &self.ranges {
            out.extend_from_slice(&range.start.to_be_bytes());
            out.extend_from_slice(&range.end.to_be_bytes());
        }
    }

    fn take(bytes: &[u8]) -> Option<(Self, &[u8])> {
        let (delay_micros, rest) = take_u32(bytes)?;
        let (limit, rest) = take_u64(rest)?;
        let (&count, mut rest) = rest.split_first()?;
        let mut ranges = Vec::with_capacity(usize::from(count));
        for _ in 0..count {
            let (start, after_start) = take_u64(rest)?;
            let (end, after_end) = take_u64(after_start)?;
            ranges.push(start..end);
            rest = after_end;
        }
        let ack = Self {
            delay_micros,
            limit,
            ranges,
        };

        ack.is_ordered().then_some((ack, rest))
    }

    /// Ranges are non-empty and newest first, with gaps between them.
    fn is_ordered(&self) -> bool {
        self.ranges.iter().all(|range| range.start < range.end)
            && self
                .ranges
                .windows(2)
                .all(|pair| pair[1].end < pair[0].start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secure::FIRST_MESSAGE_LEN;

    #[test]
    fn datagrams_round_trip() {
        let first = [9; FIRST_MESSAGE_LEN];
        let bytes = initiation(7, &first);
        assert_eq!(bytes.len(), MAX_DATAGRAM);
        assert_eq!(
            parse(&bytes),
            Some(Datagram::Initiation { sender: 7, first })
        );
        assert_eq!(
            parse(&answer(1, 2, b"hi")),
            Some(Datagram::Answer {
                receiver: 1,
                sender: 2,
                message: b"hi"
            })
        );
        let sealed = sealed(3, 1 << 40, 2);
        assert_eq!(
            parse(&sealed),
            Some(Datagram::Sealed {
                receiver: 3,
                number: 1 << 40,
                sealed: &[0; TAG_LEN + 2]
            })
        );
    }

    #[test]
    fn short_or_unknown_datagrams_are_ignored() {
        let first = [9; FIRST_MESSAGE_LEN];
        let padded = initiation(7, &first);
        assert_eq!(parse(&padded[..MAX_DATAGRAM - 1]), None);
        assert_eq!(
            parse(&sealed(3, 1, 0)[..SEALED_HEADER_LEN + TAG_LEN - 1]),
            None
        );
        assert_eq!(parse(&[9, 0, 0, 0, 0, 0]), None);
        assert_eq!(parse(&[]), None);
    }

    #[test]
    fn frames_round_trip() {
        let ack = Ack {
            delay_micros: 250,
            limit: 1 << 20,
            ranges: vec![10..12, 4..8],
        };
        let mut payload = Vec::new();
        ack.put(&mut payload);
        assert_eq!(payload.len(), Ack::encoded_len(2));
        put_data_header(&mut payload, 99, 5);
        payload.extend_from_slice(b"bytes");
        put_ping(&mut payload);
        put_close(&mut payload, 104);
        assert_eq!(
            frames(&payload),
            Ok(vec![
                Frame::Ack(ack),
                Frame::Data {
                    offset: 99,
                    bytes: b"bytes"
                },
                Frame::Ping,
                Frame::Close { end: 104 },
            ])
        );
    }

    #[test]
    fn malformed_frames_are_refused() {
        let mut payload = Vec::new();
        put_data_header(&mut payload, 0, 3);
        payload.extend_from_slice(b"cut");
        assert_eq!(frames(&payload[..payload.len() - 1]), Err(Malformed));
        assert_eq!(frames(&[77]), Err(Malformed));
        let overlapping = Ack {
            delay_micros: 0,
            limit: 0,
            ranges: vec![4..8, 6..10],
        };
        let mut payload = Vec::new();
        overlapping.put(&mut payload);
        assert_eq!(frames(&payload), Err(Malformed));
    }
}
