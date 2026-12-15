use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
    time::{Duration, Instant},
};

use crate::{
    packet,
    packet::{Ack, CLOSE_LEN, DATA_HEADER_LEN, Frame, MAX_ACK_RANGES, MAX_PAYLOAD, Malformed},
};

pub const DEFAULT_LIVENESS: Duration = Duration::from_secs(30);
/// What each end may send before it hears the other's own limit.
const INITIAL_PEER_LIMIT: u64 = 256 * 1024;
const KEEPALIVES_PER_LIVENESS: u32 = 16;
const ACK_EVERY: u32 = 8;
const MAX_ACK_DELAY: Duration = Duration::from_millis(5);
/// A packet counts as lost once this many later ones are acknowledged, at
/// first. A packet counted as lost and then acknowledged after all raises it
/// to how far that packet was overtaken.
const REORDER_THRESHOLD: u64 = 3;
/// An ack that was lost can make a packet look overtaken by far more than
/// the path reorders.
const MAX_REORDER_THRESHOLD: u64 = 64;
/// Losses remembered to learn whether they were only overtaken.
const REMEMBERED_LOSSES: usize = 1024;
/// A packet also counts as lost once a later one is acknowledged and a round
/// trip plus this share of it has passed since it was sent.
const REORDER_SHARE: u32 = 8;
const MIN_REORDER_DELAY: Duration = Duration::from_millis(1);
const TRACKED_RANGES: usize = 64;
const INITIAL_RTT: Duration = Duration::from_millis(100);
const INITIAL_RTT_VARIANCE: Duration = Duration::from_millis(50);
const MIN_TIMEOUT: Duration = Duration::from_millis(20);
const MAX_TIMEOUT: Duration = Duration::from_secs(1);
/// Timeouts in a row that keep the timeout as it is. On a path that loses
/// half of all packets a resend is lost as often as not.
const PATIENT_TIMEOUTS: u32 = 2;
/// Each further timeout in a row adds one base timeout to the next, up to
/// this many.
const MAX_BACKOFF: u32 = 4;
const LINGER: Duration = Duration::from_secs(2);
const SMALL_FLIGHT: usize = 8;
const FULL_PACKET: usize = packet::MAX_DATAGRAM;
const INITIAL_WINDOW: usize = 16 * FULL_PACKET;
const MIN_WINDOW: usize = ACK_EVERY as usize * FULL_PACKET;
const MAX_WINDOW: usize = 64 * 1024 * 1024;
const QUEUE_DELAY_FLOOR: Duration = Duration::from_millis(1);
const BASE_RTT_LIFETIME: Duration = Duration::from_secs(10);
/// Rounds with fewer packets say too little about loss.
const LOSS_SAMPLE: usize = 8;
/// Above this recent loss a small packet with nothing else in flight is sent
/// twice, so that one copy likely arrives without waiting for a timeout.
const DOUBLING_LOSS: f64 = 0.1;
const SMALL_DATA: u64 = 256;
const RECENT_LOSS_WEIGHT: f64 = 1.0 / 16.0;
const LOSS_MARGIN: f64 = 0.1;
const LOSS_LEARNING: f64 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Silence for this long loses the connection.
    pub liveness: Duration,
    pub send_buffer: usize,
    pub receive_window: usize,
}

/// The outcome of reading or writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Done(usize),
    /// Nothing to read yet, or no room to write.
    Blocked,
    /// The stream ended in order, or this end closed it.
    Ended,
    Lost,
}

/// Whether an accepted packet is the newest so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    Newest,
    Late,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("a packet that arrived before")]
    Replayed,
    #[error(transparent)]
    Malformed(#[from] Malformed),
}

/// A packet to seal with `number` as the nonce.
#[derive(Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub number: u64,
    pub payload: Vec<u8>,
}

/// One end of a reliable, ordered byte stream over packets that may be lost,
/// duplicated or reordered. Pure: time is passed in, packets come in and go
/// out as bytes.
pub struct Connection {
    limits: Limits,
    sending: Sending,
    receiving: Receiving,
    rtt: Rtt,
    window: Window,
    closing: Closing,
    peer_closed: bool,
    done_at: Option<Instant>,
    finished: bool,
    lost: bool,
    last_heard: Instant,
    last_sent: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Closing {
    Open,
    Requested,
    Sent,
    Acked,
}

/// Sorted, disjoint, non-touching ranges.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct RangeSet(Vec<Range<u64>>);

struct Sent {
    at: Instant,
    size: usize,
    data: Option<Range<u64>>,
    close: bool,
}

struct Sending {
    /// The stream from `start` on; what lies before it is acknowledged.
    buffer: VecDeque<u8>,
    start: u64,
    /// Where data never sent begins.
    next: u64,
    acked: RangeSet,
    lost: RangeSet,
    peer_limit: u64,
    in_flight: BTreeMap<u64, Sent>,
    bytes_in_flight: usize,
    next_number: u64,
    largest_acked: Option<u64>,
    reorder_threshold: u64,
    /// Packets counted as lost, and how many later ones were acknowledged
    /// then.
    overtaken: BTreeMap<u64, u64>,
    timeouts: u32,
}

struct Receiving {
    numbers: RangeSet,
    /// Numbers below this are refused as replays.
    floor: u64,
    largest: Option<(u64, Instant)>,
    unacked: u32,
    ack_at: Option<Instant>,
    ack_now: bool,
    ack_pending: bool,
    ready: VecDeque<u8>,
    /// The stream offset where `ready` ends.
    delivered: u64,
    early: BTreeMap<u64, Vec<u8>>,
    end: Option<u64>,
    advertised: u64,
}

struct Rtt {
    smoothed: Duration,
    latest: Duration,
    variance: Duration,
    base: Option<(Duration, Instant)>,
}

/// Congestion control. Random loss is expected on the links this runs on, so
/// loss alone shrinks the window only when it rises clearly above what the
/// path usually loses; a growing queue (round trip above the base) always
/// does.
struct Window {
    size: usize,
    startup: bool,
    round_end: u64,
    round_min_rtt: Option<Duration>,
    round_acked: usize,
    round_lost: usize,
    round_peak: usize,
    usual_loss: Option<f64>,
    /// The share of recent packets lost, packet by packet.
    recent_loss: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            liveness: DEFAULT_LIVENESS,
            send_buffer: 4 * 1024 * 1024,
            receive_window: 4 * 1024 * 1024,
        }
    }
}

impl Limits {
    fn keepalive(&self) -> Duration {
        self.liveness / KEEPALIVES_PER_LIVENESS
    }
}

impl RangeSet {
    fn insert(&mut self, range: Range<u64>) {
        if range.is_empty() {
            return;
        }
        let first = self.0.partition_point(|kept| kept.end < range.start);
        let last = self.0.partition_point(|kept| kept.start <= range.end);
        let merged = if first < last {
            range.start.min(self.0[first].start)..range.end.max(self.0[last - 1].end)
        } else {
            range
        };
        self.0.splice(first..last, [merged]);
    }

    fn remove(&mut self, cut: Range<u64>) {
        if cut.is_empty() {
            return;
        }
        let first = self.0.partition_point(|kept| kept.end <= cut.start);
        let last = self.0.partition_point(|kept| kept.start < cut.end);
        if first >= last {
            return;
        }
        let head = self.0[first].start..cut.start;
        let tail = cut.end..self.0[last - 1].end;
        let rest = [head, tail].into_iter().filter(|range| !range.is_empty());
        self.0.splice(first..last, rest);
    }

    fn contains(&self, value: u64) -> bool {
        let index = self.0.partition_point(|kept| kept.end <= value);

        self.0.get(index).is_some_and(|kept| kept.start <= value)
    }

    fn overlapping(&self, range: &Range<u64>) -> &[Range<u64>] {
        let first = self.0.partition_point(|kept| kept.end <= range.start);
        let last = self.0.partition_point(|kept| kept.start < range.end);

        &self.0[first..last.max(first)]
    }

    fn first(&self) -> Option<&Range<u64>> {
        self.0.first()
    }

    const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    /// Forgets the oldest ranges beyond `keep`. Returns where what is kept
    /// begins.
    fn trim(&mut self, keep: usize) -> Option<u64> {
        let excess = self
            .0
            .len()
            .checked_sub(keep)
            .filter(|&excess| excess > 0)?;
        self.0.drain(..excess);

        self.0.first().map(|range| range.start)
    }

    fn newest(&self, count: usize) -> Vec<Range<u64>> {
        self.0.iter().rev().take(count).cloned().collect()
    }
}

impl Sending {
    fn new() -> Self {
        Self {
            buffer: VecDeque::new(),
            start: 0,
            next: 0,
            acked: RangeSet::default(),
            lost: RangeSet::default(),
            peer_limit: INITIAL_PEER_LIMIT,
            in_flight: BTreeMap::new(),
            bytes_in_flight: 0,
            next_number: 0,
            largest_acked: None,
            reorder_threshold: REORDER_THRESHOLD,
            overtaken: BTreeMap::new(),
            timeouts: 0,
        }
    }

    fn written(&self) -> u64 {
        self.start + self.buffer.len() as u64
    }

    /// The next range of the stream to send, at most `room` bytes long.
    fn next_range(&self, room: usize) -> Option<Range<u64>> {
        let room = room as u64;
        if let Some(lost) = self.lost.first() {
            return Some(lost.start..lost.end.min(lost.start + room));
        }
        let end = self.written().min(self.peer_limit);

        (self.next < end).then(|| self.next..end.min(self.next + room))
    }

    fn take(&mut self, range: &Range<u64>) {
        self.lost.remove(range.clone());
        self.next = self.next.max(range.end);
    }

    fn copy(&self, range: &Range<u64>, out: &mut Vec<u8>) {
        let from = (range.start - self.start) as usize;
        let to = (range.end - self.start) as usize;
        let (front, back) = self.buffer.as_slices();
        let front_part = &front[from.min(front.len())..to.min(front.len())];
        let back_part = &back[from.saturating_sub(front.len())..to.saturating_sub(front.len())];
        out.extend_from_slice(front_part);
        out.extend_from_slice(back_part);
    }

    /// Queues what is still unacknowledged of `range` to be sent again.
    fn requeue(&mut self, range: Range<u64>) {
        let range = range.start.max(self.start)..range.end;
        self.lost.insert(range.clone());
        for acked in self.acked.overlapping(&range).to_vec() {
            self.lost.remove(acked);
        }
    }

    fn acknowledge(&mut self, range: Range<u64>) {
        let range = range.start.max(self.start)..range.end;
        if range.is_empty() {
            return;
        }
        self.lost.remove(range.clone());
        self.acked.insert(range);
        let Some(first) = self.acked.first() else {
            return;
        };
        if first.contains(&self.start) {
            let done = first.end;
            self.buffer.drain(..(done - self.start) as usize);
            self.acked.remove(self.start..done);
            self.start = done;
        }
    }

    /// Whether a packet in flight carries part of `range`.
    fn carries(&self, range: &Range<u64>) -> bool {
        self.in_flight
            .values()
            .filter_map(|sent| sent.data.as_ref())
            .any(|data| data.start < range.end && range.start < data.end)
    }

    fn has_unsent(&self) -> bool {
        !self.lost.is_empty() || self.next < self.written()
    }

    fn is_blocked_by_peer(&self) -> bool {
        self.lost.is_empty() && self.next < self.written() && self.next >= self.peer_limit
    }

    /// Drops everything not yet acknowledged; the other end reads no more.
    fn abandon(&mut self) {
        self.start = self.written();
        self.buffer.clear();
        self.next = self.start;
        self.acked.clear();
        self.lost.clear();
    }
}

impl Receiving {
    fn new(window: usize) -> Self {
        Self {
            numbers: RangeSet::default(),
            floor: 0,
            largest: None,
            unacked: 0,
            ack_at: None,
            ack_now: false,
            ack_pending: false,
            ready: VecDeque::new(),
            delivered: 0,
            early: BTreeMap::new(),
            end: None,
            advertised: INITIAL_PEER_LIMIT.min(window as u64),
        }
    }

    fn consumed(&self) -> u64 {
        self.delivered - self.ready.len() as u64
    }

    /// Records a packet number. Returns whether it is new and the newest.
    fn note(&mut self, number: u64, now: Instant) -> Result<Arrival, Refusal> {
        if number < self.floor || self.numbers.contains(number) {
            self.ack_now = true;

            return Err(Refusal::Replayed);
        }
        let previous = self.largest.map(|(largest, _)| largest);
        self.numbers.insert(number..number + 1);
        if let Some(start) = self.numbers.trim(TRACKED_RANGES) {
            self.floor = start;
        }
        self.ack_pending = true;
        if previous.is_some_and(|largest| number < largest) {
            return Ok(Arrival::Late);
        }
        self.largest = Some((number, now));

        Ok(Arrival::Newest)
    }

    /// An ack-eliciting packet arrived; `in_order` if it follows the last.
    fn elicit(&mut self, in_order: bool, now: Instant) {
        self.unacked += 1;
        if !in_order || self.unacked >= ACK_EVERY {
            self.ack_now = true;
        } else if self.ack_at.is_none() {
            self.ack_at = Some(now + MAX_ACK_DELAY);
        }
    }

    fn accept_data(&mut self, offset: u64, bytes: &[u8], limit: u64) {
        let end = (offset + bytes.len() as u64).min(limit);
        if end <= self.delivered {
            return;
        }
        let bytes = &bytes[..(end - offset) as usize];
        if offset > self.delivered {
            let longest = self.early.get(&offset).map_or(0, Vec::len);
            if bytes.len() > longest {
                self.early.insert(offset, bytes.to_vec());
            }

            return;
        }
        self.ready
            .extend(&bytes[(self.delivered - offset) as usize..]);
        self.delivered = end;
        self.drain_early();
    }

    fn drain_early(&mut self) {
        while let Some(entry) = self.early.first_entry() {
            if *entry.key() > self.delivered {
                return;
            }
            let (offset, bytes) = entry.remove_entry();
            let end = offset + bytes.len() as u64;
            if end > self.delivered {
                self.ready
                    .extend(&bytes[(self.delivered - offset) as usize..]);
                self.delivered = end;
            }
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> usize {
        let count = buf.len().min(self.ready.len());
        for (slot, byte) in buf.iter_mut().zip(self.ready.drain(..count)) {
            *slot = byte;
        }

        count
    }

    fn is_complete(&self) -> bool {
        self.end.is_some_and(|end| self.delivered >= end)
    }

    fn ack_is_due(&self, now: Instant) -> bool {
        self.ack_now || self.ack_at.is_some_and(|at| now >= at)
    }

    fn ack(&self, now: Instant, limit: u64) -> Ack {
        let delay = self
            .largest
            .map_or(Duration::ZERO, |(_, at)| now.saturating_duration_since(at));

        Ack {
            delay_micros: u32::try_from(delay.as_micros()).unwrap_or(u32::MAX),
            limit,
            ranges: self.numbers.newest(MAX_ACK_RANGES),
        }
    }

    const fn acked(&mut self, limit: u64) {
        self.unacked = 0;
        self.ack_at = None;
        self.ack_now = false;
        self.ack_pending = false;
        self.advertised = limit;
    }
}

impl Rtt {
    const fn new() -> Self {
        Self {
            smoothed: INITIAL_RTT,
            latest: INITIAL_RTT,
            variance: INITIAL_RTT_VARIANCE,
            base: None,
        }
    }

    fn sample(&mut self, rtt: Duration, now: Instant) {
        self.latest = rtt;
        if self.base.is_none() {
            self.smoothed = rtt;
            self.variance = rtt / 2;
        } else {
            let deviation = self.smoothed.abs_diff(rtt);
            self.variance = (self.variance * 3 + deviation) / 4;
            self.smoothed = (self.smoothed * 7 + rtt) / 8;
        }
        let renew = self
            .base
            .is_none_or(|(base, at)| rtt <= base || now.duration_since(at) > BASE_RTT_LIFETIME);
        if renew {
            self.base = Some((rtt, now));
        }
    }

    fn base(&self) -> Duration {
        self.base.map_or(self.smoothed, |(base, _)| base)
    }

    fn loss_delay(&self) -> Duration {
        let rtt = self.smoothed.max(self.latest);

        rtt + (rtt / REORDER_SHARE).max(MIN_REORDER_DELAY)
    }

    fn timeout(&self, timeouts: u32) -> Duration {
        let single =
            (self.smoothed + (self.variance * 4).max(Duration::from_millis(1)) + MAX_ACK_DELAY)
                .max(MIN_TIMEOUT);
        let backoff = timeouts.saturating_sub(PATIENT_TIMEOUTS).min(MAX_BACKOFF);
        let cap = MAX_TIMEOUT.max(self.smoothed * 2);

        (single * (1 + backoff)).min(cap)
    }
}

impl Window {
    const fn new() -> Self {
        Self {
            size: INITIAL_WINDOW,
            startup: true,
            round_end: 0,
            round_min_rtt: None,
            round_acked: 0,
            round_lost: 0,
            round_peak: 0,
            usual_loss: None,
            recent_loss: 0.0,
        }
    }

    fn sent(&mut self, in_flight: usize) {
        self.round_peak = self.round_peak.max(in_flight);
    }

    fn sampled(&mut self, rtt: Duration) {
        self.round_min_rtt = Some(self.round_min_rtt.map_or(rtt, |min| min.min(rtt)));
    }

    /// Ends the round when a packet sent after its start is acknowledged.
    fn acked(&mut self, number: u64, base_rtt: Duration, next_number: u64) {
        self.round_acked += 1;
        self.recent_loss = self
            .recent_loss
            .mul_add(-RECENT_LOSS_WEIGHT, self.recent_loss);
        if number >= self.round_end {
            self.end_round(base_rtt);
            self.round_end = next_number;
        }
    }

    fn lost(&mut self) {
        self.round_lost += 1;
        self.recent_loss = (1.0 - self.recent_loss).mul_add(RECENT_LOSS_WEIGHT, self.recent_loss);
    }

    fn end_round(&mut self, base_rtt: Duration) {
        let target = QUEUE_DELAY_FLOOR.max(base_rtt / 4);
        let queue = self
            .round_min_rtt
            .map_or(Duration::ZERO, |rtt| rtt.saturating_sub(base_rtt));
        let lossy = self.is_lossy();
        if queue > target || lossy {
            self.size = (self.size - self.size / 8).max(MIN_WINDOW);
            self.startup = false;
        } else if queue <= target / 2 && self.round_peak >= self.size / 2 {
            let growth = if self.startup {
                self.size
            } else {
                self.size / 8
            };
            self.size = (self.size + growth.max(FULL_PACKET)).min(MAX_WINDOW);
        }
        self.round_min_rtt = None;
        self.round_acked = 0;
        self.round_lost = 0;
        self.round_peak = 0;
    }

    /// Whether this round lost clearly more than the path usually does, and
    /// learns from it what the path usually loses.
    fn is_lossy(&mut self) -> bool {
        let total = self.round_acked + self.round_lost;
        if total < LOSS_SAMPLE {
            return false;
        }
        let rate = self.round_lost as f64 / total as f64;
        let noise = 1.0 / (total as f64).sqrt();
        let Some(usual) = self.usual_loss else {
            self.usual_loss = Some(rate);

            return false;
        };
        self.usual_loss = Some(usual + (rate - usual) / LOSS_LEARNING);

        rate > usual + LOSS_MARGIN + noise
    }

    /// The path seems broken: start over, with a round that begins now.
    const fn restart(&mut self, next_number: u64) {
        self.size = MIN_WINDOW;
        self.startup = true;
        self.round_end = next_number;
        self.round_min_rtt = None;
        self.round_acked = 0;
        self.round_lost = 0;
        self.round_peak = 0;
    }
}

impl Connection {
    #[must_use]
    pub fn new(limits: Limits, now: Instant) -> Self {
        Self {
            limits,
            sending: Sending::new(),
            receiving: Receiving::new(limits.receive_window),
            rtt: Rtt::new(),
            window: Window::new(),
            closing: Closing::Open,
            peer_closed: false,
            done_at: None,
            finished: false,
            lost: false,
            last_heard: now,
            last_sent: now,
        }
    }

    /// Starts from a round trip measured before the connection existed.
    pub fn assume_round_trip(&mut self, rtt: Duration) {
        self.rtt.sample(rtt, self.last_heard);
    }

    /// Takes as much of `data` as the send buffer has room for.
    pub fn write(&mut self, data: &[u8]) -> Progress {
        if self.lost {
            return Progress::Lost;
        }
        if self.closing != Closing::Open || self.peer_closed {
            return Progress::Ended;
        }
        let room = self
            .limits
            .send_buffer
            .saturating_sub(self.sending.buffer.len());
        if room == 0 {
            return Progress::Blocked;
        }
        let taken = room.min(data.len());
        self.sending.buffer.extend(&data[..taken]);

        Progress::Done(taken)
    }

    pub fn read(&mut self, buf: &mut [u8]) -> Progress {
        if self.closing != Closing::Open {
            return Progress::Ended;
        }
        if !self.receiving.ready.is_empty() {
            return Progress::Done(self.receiving.read(buf));
        }
        if self.lost {
            return Progress::Lost;
        }
        if self.receiving.is_complete() {
            return Progress::Ended;
        }

        Progress::Blocked
    }

    /// Closes both directions: what was written is still delivered, then
    /// the other end hears that the stream ends. Nothing more is read.
    pub fn close(&mut self) {
        if self.closing == Closing::Open {
            self.closing = Closing::Requested;
        }
        self.receiving.ready.clear();
        self.receiving.early.clear();
    }

    /// Gives up at once, as if the other end had gone silent.
    pub const fn abort(&mut self) {
        self.lost = true;
        self.finished = true;
    }

    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.finished
    }

    /// Whether nothing more has to reach the other end: the close was
    /// acknowledged or heard, or the connection is lost.
    #[must_use]
    pub const fn is_settled(&self) -> bool {
        self.finished || self.done_at.is_some()
    }

    /// Whether `read` would not block.
    #[must_use]
    pub fn is_readable(&self) -> bool {
        self.closing != Closing::Open
            || !self.receiving.ready.is_empty()
            || self.lost
            || self.receiving.is_complete()
    }

    /// Whether `write` would not block.
    #[must_use]
    pub fn is_writable(&self) -> bool {
        self.lost
            || self.closing != Closing::Open
            || self.peer_closed
            || self.sending.buffer.len() < self.limits.send_buffer
    }

    /// Takes in the plaintext of a packet that decrypted with `number`.
    pub fn receive(
        &mut self,
        number: u64,
        payload: &[u8],
        now: Instant,
    ) -> Result<Arrival, Refusal> {
        if self.finished {
            return Err(Refusal::Replayed);
        }
        let frames = packet::frames(payload)?;
        let expected = self.receiving.largest.map_or(0, |(largest, _)| largest + 1);
        let arrival = self.receiving.note(number, now)?;
        self.last_heard = now;
        let mut elicits = false;
        for frame in frames {
            elicits |= !matches!(frame, Frame::Ack(_));
            match frame {
                Frame::Ping => {}
                Frame::Ack(ack) => self.on_ack(&ack, now),
                Frame::Data { offset, bytes } => self.on_data(offset, bytes),
                Frame::Close { end } => self.on_close(end),
            }
        }
        if elicits {
            self.receiving.elicit(number == expected, now);
        }
        self.check_done(now);

        Ok(arrival)
    }

    /// The next packet to send now, if any. Call until it returns `None`.
    pub fn transmit(&mut self, now: Instant) -> Option<Outgoing> {
        self.check_timers(now);
        if self.finished {
            return None;
        }
        let mut payload = Vec::with_capacity(MAX_PAYLOAD);
        let limit = self.limit();
        if self.wants_ack(now, limit) {
            self.receiving.ack(now, limit).put(&mut payload);
            self.receiving.acked(limit);
        }
        let unsent = self.sending.next;
        let data = self.put_data(&mut payload);
        let close = self.put_close(&mut payload);
        let mut elicits = data.is_some() || close;
        if !elicits && self.needs_ping(now) {
            packet::put_ping(&mut payload);
            elicits = true;
        }
        if payload.is_empty() {
            return None;
        }
        let number = self.sending.next_number;
        self.sending.next_number += 1;
        self.last_sent = now;
        if elicits {
            self.send_twice_if_lossy(data.as_ref(), unsent);
            self.record(number, now, payload.len(), data, close);
        }

        Some(Outgoing { number, payload })
    }

    /// When `transmit` next has something to do without anything arriving.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        if self.finished {
            return None;
        }
        let liveness = self.last_heard + self.limits.liveness;
        let keepalive = self.last_sent + self.limits.keepalive();
        let retransmit = self.retransmit_at();
        let loss = self.loss_at();
        let ack = self.receiving.ack_at;
        let linger = self.done_at.map(|at| at + LINGER);
        let probe = (self.sending.is_blocked_by_peer() && self.sending.in_flight.is_empty())
            .then(|| self.last_sent + self.rtt.timeout(self.sending.timeouts));

        [
            Some(liveness),
            Some(keepalive),
            retransmit,
            loss,
            ack,
            linger,
            probe,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn limit(&self) -> u64 {
        self.receiving.consumed() + self.limits.receive_window as u64
    }

    fn wants_ack(&self, now: Instant, limit: u64) -> bool {
        let window_opened =
            limit >= self.receiving.advertised + self.limits.receive_window as u64 / 4;
        let piggyback = self.receiving.ack_pending && self.can_send_data();

        self.receiving.ack_is_due(now) || window_opened || piggyback
    }

    fn can_send_data(&self) -> bool {
        !self.peer_closed
            && self.sending.bytes_in_flight + FULL_PACKET <= self.window.size
            && self.sending.next_range(1).is_some()
    }

    fn put_data(&mut self, payload: &mut Vec<u8>) -> Option<Range<u64>> {
        if !self.can_send_data() {
            return None;
        }
        let room = MAX_PAYLOAD.checked_sub(payload.len() + DATA_HEADER_LEN + CLOSE_LEN)?;
        let range = self
            .sending
            .next_range(room)
            .filter(|range| !range.is_empty())?;
        packet::put_data_header(payload, range.start, (range.end - range.start) as u16);
        self.sending.copy(&range, payload);
        self.sending.take(&range);

        Some(range)
    }

    fn put_close(&mut self, payload: &mut Vec<u8>) -> bool {
        let ready = self.closing == Closing::Requested
            && !self.peer_closed
            && !self.sending.has_unsent()
            && payload.len() + CLOSE_LEN <= MAX_PAYLOAD;
        if ready {
            packet::put_close(payload, self.sending.written());
            self.closing = Closing::Sent;
        }

        ready
    }

    /// On a lossy path a small packet sent alone goes out twice, and so does
    /// a repair while few packets are in flight, so that one copy likely
    /// arrives without waiting for a timeout. `unsent` is where data never
    /// sent began.
    fn send_twice_if_lossy(&mut self, data: Option<&Range<u64>>, unsent: u64) {
        let Some(range) = data else {
            return;
        };
        let alone = self.sending.in_flight.is_empty() && range.end - range.start <= SMALL_DATA;
        let repair = range.start < unsent
            && self.sending.in_flight.len() < SMALL_FLIGHT
            && !self.sending.carries(range);
        if (alone || repair) && self.window.recent_loss > DOUBLING_LOSS {
            self.sending.requeue(range.clone());
        }
    }

    fn needs_ping(&self, now: Instant) -> bool {
        let keepalive = now >= self.last_sent + self.limits.keepalive();
        let probe = self.sending.is_blocked_by_peer()
            && self.sending.in_flight.is_empty()
            && now >= self.last_sent + self.rtt.timeout(self.sending.timeouts);

        keepalive || probe
    }

    fn record(
        &mut self,
        number: u64,
        now: Instant,
        len: usize,
        data: Option<Range<u64>>,
        close: bool,
    ) {
        let size = len + packet::SEALED_OVERHEAD;
        self.sending.in_flight.insert(
            number,
            Sent {
                at: now,
                size,
                data,
                close,
            },
        );
        self.sending.bytes_in_flight += size;
        self.window.sent(self.sending.bytes_in_flight);
    }

    /// A timeout after the newest packet in flight.
    fn retransmit_at(&self) -> Option<Instant> {
        let (_, newest) = self.sending.in_flight.last_key_value()?;

        Some(newest.at + self.rtt.timeout(self.sending.timeouts))
    }

    /// When the oldest packet sent before one that was acknowledged counts
    /// as lost.
    fn loss_at(&self) -> Option<Instant> {
        let largest = self.sending.largest_acked?;
        let (_, oldest) = self.sending.in_flight.range(..largest).next()?;

        Some(oldest.at + self.rtt.loss_delay())
    }

    fn check_timers(&mut self, now: Instant) {
        if self.finished {
            return;
        }
        if now >= self.last_heard + self.limits.liveness {
            self.abort();

            return;
        }
        if self.done_at.is_some_and(|at| now >= at + LINGER) {
            self.finished = true;

            return;
        }
        if self.loss_at().is_some_and(|at| now >= at) {
            self.detect_losses(now);
        }
        if self.retransmit_at().is_some_and(|at| now >= at) {
            self.on_timeout(now);
        }
    }

    /// Nothing was acknowledged for a timeout. A large flight may just wait
    /// in a queue that grew, so at first only its oldest packet is sent
    /// again; once that is acknowledged, gaps show what was really lost. A
    /// small flight, or one that stays silent, is sent again whole.
    fn on_timeout(&mut self, now: Instant) {
        let timeout = self.rtt.timeout(self.sending.timeouts);
        let whole = self.sending.timeouts > 0 || self.sending.in_flight.len() <= SMALL_FLIGHT;
        let lost: Vec<u64> = if whole {
            self.sending.in_flight.keys().copied().collect()
        } else {
            self.sending.in_flight.keys().copied().take(1).collect()
        };
        for number in lost {
            self.declare_lost(number);
        }
        self.sending.timeouts += 1;
        let silent = now.saturating_duration_since(self.last_heard) >= timeout;
        if silent && self.sending.timeouts >= 2 {
            self.window.restart(self.sending.next_number);
        }
    }

    fn declare_lost(&mut self, number: u64) {
        let Some(sent) = self.sending.in_flight.remove(&number) else {
            return;
        };
        self.sending.bytes_in_flight -= sent.size;
        self.window.lost();
        if let Some(range) = sent.data {
            self.sending.requeue(range);
        }
        if sent.close && self.closing == Closing::Sent {
            self.closing = Closing::Requested;
        }
    }

    fn on_ack(&mut self, ack: &Ack, now: Instant) {
        self.sending.peer_limit = self.sending.peer_limit.max(ack.limit);
        let Some(largest) = ack.ranges.first().map(|range| range.end - 1) else {
            return;
        };
        let mut newly = Vec::new();
        for range in &ack.ranges {
            newly.extend(
                self.sending
                    .in_flight
                    .range(range.clone())
                    .map(|(&number, _)| number),
            );
        }
        self.learn_reordering(ack);
        if newly.is_empty() {
            return;
        }
        self.sending.timeouts = 0;
        self.sending.largest_acked = Some(
            self.sending
                .largest_acked
                .map_or(largest, |known| known.max(largest)),
        );
        for number in newly {
            self.on_acked(number, largest, ack.delay_micros, now);
        }
        self.detect_losses(now);
    }

    /// A packet counted as lost but acknowledged after all was only
    /// overtaken: later ones may be overtaken as far.
    fn learn_reordering(&mut self, ack: &Ack) {
        for range in &ack.ranges {
            let late: Vec<u64> = self
                .sending
                .overtaken
                .range(range.clone())
                .map(|(&number, _)| number)
                .collect();
            for number in late {
                if let Some(by) = self.sending.overtaken.remove(&number) {
                    let threshold = (by + 1).min(MAX_REORDER_THRESHOLD);
                    self.sending.reorder_threshold = self.sending.reorder_threshold.max(threshold);
                }
            }
        }
    }

    fn on_acked(&mut self, number: u64, largest: u64, delay_micros: u32, now: Instant) {
        let Some(sent) = self.sending.in_flight.remove(&number) else {
            return;
        };
        if number == largest {
            let delay = Duration::from_micros(u64::from(delay_micros)).min(MAX_ACK_DELAY);
            let rtt = now.saturating_duration_since(sent.at);
            let rtt = rtt
                .checked_sub(delay)
                .filter(|rtt| !rtt.is_zero())
                .unwrap_or(rtt);
            self.rtt.sample(rtt, now);
            self.window.sampled(rtt);
        }
        self.sending.bytes_in_flight -= sent.size;
        if let Some(range) = sent.data {
            self.sending.acknowledge(range);
        }
        if sent.close {
            self.closing = Closing::Acked;
        }
        self.window
            .acked(number, self.rtt.base(), self.sending.next_number);
    }

    fn detect_losses(&mut self, now: Instant) {
        let Some(largest) = self.sending.largest_acked else {
            return;
        };
        let delay = self.rtt.loss_delay();
        let threshold = self.sending.reorder_threshold;
        let lost: Vec<u64> = self
            .sending
            .in_flight
            .range(..largest)
            .take_while(|&(&number, sent)| number + threshold <= largest || now >= sent.at + delay)
            .map(|(&number, _)| number)
            .collect();
        for number in lost {
            self.declare_lost(number);
            self.sending.overtaken.insert(number, largest - number);
        }
        while self.sending.overtaken.len() > REMEMBERED_LOSSES {
            self.sending.overtaken.pop_first();
        }
    }

    fn on_data(&mut self, offset: u64, bytes: &[u8]) {
        if self.closing != Closing::Open {
            return;
        }
        let limit = self.limit();
        let limit = self.receiving.end.map_or(limit, |end| limit.min(end));
        self.receiving.accept_data(offset, bytes, limit);
    }

    fn on_close(&mut self, end: u64) {
        if self.peer_closed {
            return;
        }
        self.peer_closed = true;
        self.receiving.end = Some(end);
        self.sending.abandon();
        let unacked: Vec<u64> = self.sending.in_flight.keys().copied().collect();
        for number in unacked {
            if let Some(sent) = self.sending.in_flight.remove(&number) {
                self.sending.bytes_in_flight -= sent.size;
            }
        }
    }

    fn check_done(&mut self, now: Instant) {
        let done = self.closing == Closing::Acked
            || (self.peer_closed
                && (self.receiving.is_complete() || self.closing != Closing::Open));
        if done && self.done_at.is_none() {
            self.done_at = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::iter;

    use super::*;

    const LIMITS: Limits = Limits {
        liveness: DEFAULT_LIVENESS,
        send_buffer: 1024 * 1024,
        receive_window: 1024 * 1024,
    };
    const ONE_WAY: Duration = Duration::from_millis(10);
    const MAX_REORDER: Duration = Duration::from_millis(2);

    #[derive(Clone, Copy, Default)]
    struct Path {
        delay: Duration,
        loss: f64,
        reorder: f64,
        duplicate: f64,
        /// Bytes per second through a bottleneck with an endless queue.
        rate: Option<f64>,
    }

    struct InFlight {
        due: Instant,
        order: usize,
        to: usize,
        outgoing: Outgoing,
    }

    /// Two ends and the packets between them, in simulated time.
    struct Net {
        ends: [Connection; 2],
        now: Instant,
        path: Path,
        queue: Vec<InFlight>,
        busy_until: [Instant; 2],
        random: u64,
        numbers: [Vec<u64>; 2],
        data_sent: [usize; 2],
        sent: usize,
    }

    impl Net {
        fn new(limits: Limits, path: Path) -> Self {
            let now = Instant::now();

            Self {
                ends: [Connection::new(limits, now), Connection::new(limits, now)],
                now,
                path,
                queue: Vec::new(),
                busy_until: [now; 2],
                random: 7,
                numbers: [Vec::new(), Vec::new()],
                data_sent: [0; 2],
                sent: 0,
            }
        }

        fn random(&mut self) -> f64 {
            self.random = self.random.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut mixed = self.random;
            mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            mixed ^= mixed >> 31;

            (mixed >> 11) as f64 / (1u64 << 53) as f64
        }

        fn send_all(&mut self) {
            for from in 0..2 {
                while let Some(outgoing) = self.ends[from].transmit(self.now) {
                    self.numbers[from].push(outgoing.number);
                    self.data_sent[from] += data_len(&outgoing.payload);
                    self.post(1 - from, outgoing);
                }
            }
        }

        fn post(&mut self, to: usize, outgoing: Outgoing) {
            if self.random() < self.path.loss {
                return;
            }
            let mut due = self.leave_bottleneck(to, &outgoing) + self.path.delay;
            if self.random() < self.path.reorder {
                due += MAX_REORDER.mul_f64(self.random());
            }
            if self.random() < self.path.duplicate {
                let copy = Outgoing {
                    number: outgoing.number,
                    payload: outgoing.payload.clone(),
                };
                self.queue.push(InFlight {
                    due: due + ONE_WAY,
                    order: self.sent,
                    to,
                    outgoing: copy,
                });
            }
            self.queue.push(InFlight {
                due,
                order: self.sent,
                to,
                outgoing,
            });
            self.sent += 1;
        }

        /// When the packet is through the bottleneck, if there is one.
        fn leave_bottleneck(&mut self, to: usize, outgoing: &Outgoing) -> Instant {
            let Some(rate) = self.path.rate else {
                return self.now;
            };
            let size = outgoing.payload.len() + packet::SEALED_OVERHEAD;
            let start = self.busy_until[to].max(self.now);
            self.busy_until[to] = start + Duration::from_secs_f64(size as f64 / rate);

            self.busy_until[to]
        }

        /// Sends what is due, moves time to the next event and delivers what
        /// arrives by then. `false` once nothing is left to happen.
        fn step(&mut self) -> bool {
            self.send_all();
            let next = self
                .queue
                .iter()
                .map(|packet| packet.due)
                .chain(self.ends.iter().filter_map(Connection::deadline))
                .min();
            let Some(next) = next else {
                return false;
            };
            self.now = self.now.max(next);
            let mut arrived: Vec<InFlight> = Vec::new();
            let mut index = 0;
            while index < self.queue.len() {
                if self.queue[index].due <= self.now {
                    arrived.push(self.queue.swap_remove(index));
                } else {
                    index += 1;
                }
            }
            arrived.sort_by_key(|packet| (packet.due, packet.order));
            for packet in arrived {
                let outgoing = &packet.outgoing;
                drop(self.ends[packet.to].receive(outgoing.number, &outgoing.payload, self.now));
                self.send_all();
            }

            true
        }

        /// Writes `data` at one end and reads it at the other.
        fn transfer(&mut self, data: &[u8], limit: Duration) -> Vec<u8> {
            let deadline = self.now + limit;
            let mut written = 0;
            let mut received = Vec::new();
            let mut buf = vec![0; 65536];
            while received.len() < data.len() {
                assert!(
                    self.now < deadline,
                    "stalled at {} of {} bytes",
                    received.len(),
                    data.len()
                );
                if let Progress::Done(count) = self.ends[0].write(&data[written..]) {
                    written += count;
                }
                while let Progress::Done(count @ 1..) = self.ends[1].read(&mut buf) {
                    received.extend_from_slice(&buf[..count]);
                }
                assert!(self.step());
            }

            received
        }

        /// Sends `request` one way and `response` back once it arrived.
        /// Returns how long that took.
        fn exchange(&mut self, request: usize, response: usize) -> Duration {
            let started = self.now;
            for (from, len) in [(0, request), (1, response)] {
                assert_eq!(self.ends[from].write(&pattern(len)), Progress::Done(len));
                let mut received = 0;
                let mut buf = vec![0; len];
                while received < len {
                    if let Progress::Done(count) = self.ends[1 - from].read(&mut buf) {
                        received += count;
                    }
                    assert!(self.step());
                }
            }

            self.now - started
        }

        fn run_for(&mut self, time: Duration) {
            let until = self.now + time;
            while self.now < until && self.step() {}
        }
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    fn lossy(loss: f64) -> Path {
        Path {
            delay: ONE_WAY,
            loss,
            ..Path::default()
        }
    }

    fn data_len(payload: &[u8]) -> usize {
        packet::frames(payload)
            .unwrap()
            .into_iter()
            .map(|frame| match frame {
                Frame::Data { bytes, .. } => bytes.len(),
                _ => 0,
            })
            .sum()
    }

    fn data_start(payload: &[u8]) -> Option<u64> {
        packet::frames(payload)
            .unwrap()
            .into_iter()
            .find_map(|frame| match frame {
                Frame::Data { offset, .. } => Some(offset),
                _ => None,
            })
    }

    fn ping() -> Vec<u8> {
        let mut payload = Vec::new();
        packet::put_ping(&mut payload);

        payload
    }

    fn acks_in(payload: &[u8]) -> Vec<Ack> {
        packet::frames(payload)
            .unwrap()
            .into_iter()
            .filter_map(|frame| match frame {
                Frame::Ack(ack) => Some(ack),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn range_sets_merge_and_split() {
        let mut set = RangeSet::default();
        set.insert(5..7);
        set.insert(1..3);
        set.insert(3..4);
        assert_eq!(set.0, [1..4, 5..7]);
        set.insert(4..5);
        assert_eq!(set.0, vec![1..7]);
        set.remove(2..3);
        assert_eq!(set.0, [1..2, 3..7]);
        assert!(set.contains(1) && !set.contains(2) && set.contains(6) && !set.contains(7));
        assert_eq!(set.overlapping(&(0..4)), [1..2, 3..7]);
        assert_eq!(set.trim(1), Some(3));
        assert_eq!(set.newest(4), vec![3..7]);
    }

    #[test]
    fn delivers_in_order() {
        let mut net = Net::new(LIMITS, lossy(0.0));
        let data = pattern(1_000_000);
        assert_eq!(net.transfer(&data, 10 * DEFAULT_LIVENESS), data);
    }

    #[test]
    fn repairs_loss_reordering_and_duplicates() {
        let path = Path {
            delay: ONE_WAY,
            loss: 0.2,
            reorder: 0.2,
            duplicate: 0.1,
            rate: None,
        };
        let mut net = Net::new(LIMITS, path);
        let data = pattern(1_000_000);
        assert_eq!(net.transfer(&data, 10 * DEFAULT_LIVENESS), data);
    }

    #[test]
    fn packet_numbers_never_repeat() {
        let mut net = Net::new(LIMITS, lossy(0.3));
        net.transfer(&pattern(300_000), 10 * DEFAULT_LIVENESS);
        for numbers in &net.numbers {
            assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]));
        }
    }

    #[test]
    fn acks_name_every_range_that_arrived() {
        let now = Instant::now();
        let mut end = Connection::new(LIMITS, now);
        for number in [0, 1, 3, 4, 7] {
            end.receive(number, &ping(), now).unwrap();
        }
        let outgoing = end.transmit(now).unwrap();
        let acks = acks_in(&outgoing.payload);
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0].ranges, [7..8, 3..5, 0..2]);
    }

    #[test]
    fn replays_and_very_late_packets_are_refused() {
        let now = Instant::now();
        let mut end = Connection::new(LIMITS, now);
        end.receive(5, &ping(), now).unwrap();
        assert_eq!(end.receive(5, &ping(), now), Err(Refusal::Replayed));
        for gap in 0..TRACKED_RANGES as u64 {
            end.receive(10 + 2 * gap, &ping(), now).unwrap();
        }
        assert_eq!(end.receive(4, &ping(), now), Err(Refusal::Replayed));
        assert_eq!(end.receive(11, &ping(), now), Ok(Arrival::Late));
        assert_eq!(
            end.receive(1000, &[99], now),
            Err(Refusal::Malformed(Malformed))
        );
    }

    #[test]
    fn a_lost_packet_is_sent_again_soon_and_without_long_backoff() {
        let now = Instant::now();
        let mut end = Connection::new(LIMITS, now);
        assert_eq!(end.write(b"request"), Progress::Done(7));
        let first = end.transmit(now).unwrap();
        let mut sent_at = vec![now];
        let mut numbers = vec![first.number];
        while sent_at.len() < 8 {
            let at = end.deadline().unwrap();
            if let Some(again) = end.transmit(at) {
                sent_at.push(at);
                numbers.push(again.number);
            }
        }
        let gaps: Vec<Duration> = sent_at.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert!(gaps.windows(2).all(|pair| pair[0] <= pair[1]), "{gaps:?}");
        assert!(gaps[..3].iter().all(|gap| *gap == gaps[0]), "{gaps:?}");
        assert!(gaps[3] > gaps[2], "{gaps:?}");
        assert!(gaps.iter().all(|gap| *gap <= MAX_TIMEOUT), "{gaps:?}");
        assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn a_lone_small_packet_goes_twice_only_on_a_lossy_path() {
        let mut net = Net::new(LIMITS, lossy(0.0));
        net.transfer(&pattern(100_000), DEFAULT_LIVENESS);
        let copies = |net: &mut Net| {
            let now = net.now;
            assert_eq!(net.ends[0].write(b"request"), Progress::Done(7));
            let sent: Vec<Outgoing> = iter::from_fn(|| net.ends[0].transmit(now)).collect();
            for outgoing in &sent {
                assert!(outgoing.payload.ends_with(b"request"));
            }
            net.run_for(Duration::from_secs(1));

            sent.len()
        };
        assert_eq!(copies(&mut net), 1);
        net.path = lossy(0.5);
        net.transfer(&pattern(200_000), DEFAULT_LIVENESS);
        net.run_for(Duration::from_secs(1));
        net.path = lossy(0.0);
        assert_eq!(copies(&mut net), 2);
    }

    #[test]
    fn the_timeout_follows_the_round_trip() {
        let mut net = Net::new(LIMITS, lossy(0.0));
        net.transfer(&pattern(200_000), DEFAULT_LIVENESS);
        let timeout = net.ends[0].rtt.timeout(0);
        assert!(
            timeout >= 2 * ONE_WAY && timeout < 5 * ONE_WAY,
            "{timeout:?}"
        );
    }

    #[test]
    fn a_gap_is_repaired_before_the_timeout() {
        let mut net = Net::new(LIMITS, lossy(0.0));
        net.transfer(&pattern(100_000), DEFAULT_LIVENESS);
        let [sender, receiver] = &mut net.ends;
        let now = net.now;
        assert_eq!(
            sender.write(&pattern(10 * MAX_PAYLOAD)),
            Progress::Done(10 * MAX_PAYLOAD)
        );
        let packets: Vec<Outgoing> = iter::from_fn(|| sender.transmit(now)).collect();
        assert!(packets.len() >= 10);
        let arrive = now + ONE_WAY;
        for outgoing in packets
            .iter()
            .filter(|outgoing| outgoing.number != packets[2].number)
        {
            drop(receiver.receive(outgoing.number, &outgoing.payload, arrive));
        }
        let acks: Vec<Outgoing> = iter::from_fn(|| receiver.transmit(arrive)).collect();
        let back = arrive + ONE_WAY;
        for ack in &acks {
            sender.receive(ack.number, &ack.payload, back).unwrap();
        }
        let resent = sender.transmit(back).expect("the gap is filled at once");
        assert!(resent.number > packets[packets.len() - 1].number);
        assert!(back - now < sender.rtt.timeout(0));
    }

    #[test]
    fn reordering_alone_sends_almost_nothing_twice() {
        let path = Path {
            delay: ONE_WAY,
            reorder: 0.5,
            rate: Some(10_000_000.0),
            ..Path::default()
        };
        let mut net = Net::new(LIMITS, path);
        let data = pattern(4_000_000);
        assert_eq!(net.transfer(&data, DEFAULT_LIVENESS), data);
        let again = net.data_sent[0] - data.len();
        assert!(again < data.len() / 100, "{again}");
    }

    #[test]
    fn a_short_flight_is_repaired_before_the_timeout() {
        let mut net = Net::new(LIMITS, lossy(0.0));
        net.transfer(&pattern(100_000), DEFAULT_LIVENESS);
        let [sender, receiver] = &mut net.ends;
        let now = net.now;
        assert_eq!(
            sender.write(&pattern(4 * MAX_PAYLOAD)),
            Progress::Done(4 * MAX_PAYLOAD)
        );
        let packets: Vec<Outgoing> = iter::from_fn(|| sender.transmit(now)).collect();
        let lost = &packets[packets.len() - 2];
        let arrive = now + ONE_WAY;
        for outgoing in packets
            .iter()
            .filter(|outgoing| outgoing.number != lost.number)
        {
            drop(receiver.receive(outgoing.number, &outgoing.payload, arrive));
        }
        let back = arrive + ONE_WAY;
        for ack in iter::from_fn(|| receiver.transmit(arrive)) {
            sender.receive(ack.number, &ack.payload, back).unwrap();
        }
        let at = sender.deadline().unwrap();
        assert!(at - now < sender.rtt.timeout(0), "{:?}", at - now);
        let resent = sender.transmit(at).expect("the gap is filled");
        assert_eq!(data_start(&resent.payload), data_start(&lost.payload));
    }

    #[test]
    fn short_exchanges_recover_within_a_few_round_trips() {
        let mut net = Net::new(LIMITS, lossy(0.3));
        net.transfer(&pattern(100_000), DEFAULT_LIVENESS);
        let mut took: Vec<Duration> = iter::repeat_with(|| net.exchange(100, 4096))
            .take(300)
            .collect();
        took.sort();
        let round_trip = 2 * ONE_WAY;
        let median = took[took.len() / 2];
        let p90 = took[took.len() * 9 / 10];
        assert!(median < round_trip * 3, "{median:?}");
        assert!(p90 < round_trip * 5, "{p90:?}");
    }

    #[test]
    fn a_slow_reader_bounds_both_buffers() {
        let limits = Limits {
            send_buffer: 64 * 1024,
            receive_window: 256 * 1024,
            ..LIMITS
        };
        let mut net = Net::new(limits, lossy(0.0));
        let data = pattern(1_000_000);
        let mut written = 0;
        for _ in 0..1000 {
            if let Progress::Done(count) = net.ends[0].write(&data[written..]) {
                written += count;
            }
            net.run_for(ONE_WAY);
        }
        net.run_for(DEFAULT_LIVENESS);
        let receiving = &net.ends[1].receiving;
        let early: usize = receiving.early.values().map(Vec::len).sum();
        assert!(receiving.ready.len() + early <= limits.receive_window);
        assert!(net.ends[0].sending.buffer.len() <= limits.send_buffer);
        assert!(written <= limits.receive_window + limits.send_buffer);
        assert_eq!(net.ends[0].write(b"more"), Progress::Blocked);
        assert!(!net.ends[0].is_finished(), "keepalives hold the connection");

        let mut received = vec![0; written];
        let mut read = 0;
        while read < written {
            if let Progress::Done(count) = net.ends[1].read(&mut received[read..]) {
                read += count;
            }
            assert!(net.step());
        }
        assert_eq!(received, data[..written]);
    }

    #[test]
    fn random_loss_does_not_close_the_window() {
        let mut net = Net::new(LIMITS, lossy(0.5));
        let data = pattern(2_000_000);
        let started = net.now;
        assert_eq!(net.transfer(&data, 10 * DEFAULT_LIVENESS), data);
        let took = net.now - started;
        assert!(took < Duration::from_millis(1500), "{took:?}");
    }

    #[test]
    fn a_growing_queue_shrinks_the_window() {
        let rate = 10_000_000.0;
        let path = Path {
            delay: ONE_WAY,
            rate: Some(rate),
            ..Path::default()
        };
        let mut net = Net::new(LIMITS, path);
        let data = pattern(8_000_000);
        let started = net.now;
        net.transfer(&data, 10 * DEFAULT_LIVENESS);
        let took = (net.now - started).as_secs_f64();
        assert!(took < 1.5 * data.len() as f64 / rate, "{took}");
        let smoothed = net.ends[0].rtt.smoothed;
        assert!(
            smoothed < 4 * ONE_WAY,
            "the queue stays short: {smoothed:?}"
        );
    }

    #[test]
    fn closing_delivers_what_was_written_and_ends_both_ways() {
        let mut net = Net::new(LIMITS, lossy(0.3));
        let data = pattern(50_000);
        assert_eq!(net.ends[0].write(&data), Progress::Done(data.len()));
        net.ends[0].close();
        assert_eq!(net.ends[0].read(&mut [0; 8]), Progress::Ended);
        assert_eq!(net.ends[0].write(b"late"), Progress::Ended);
        let mut received = Vec::new();
        let mut buf = vec![0; 4096];
        loop {
            match net.ends[1].read(&mut buf) {
                Progress::Done(count) => received.extend_from_slice(&buf[..count]),
                Progress::Ended => break,
                Progress::Blocked => assert!(net.step()),
                Progress::Lost => panic!("lost"),
            }
        }
        assert_eq!(received, data);
        assert_eq!(net.ends[1].write(b"reply"), Progress::Ended);
        net.run_for(DEFAULT_LIVENESS);
        assert!(net.ends.iter().all(Connection::is_finished));
        assert!(!net.ends[1].lost, "an orderly end is not a loss");
    }

    #[test]
    fn silence_loses_the_connection_and_keepalives_prevent_it() {
        let mut quiet = Net::new(LIMITS, lossy(1.0));
        quiet.run_for(2 * DEFAULT_LIVENESS);
        let [end, _] = &mut quiet.ends;
        assert!(end.is_finished());
        assert_eq!(end.read(&mut [0; 8]), Progress::Lost);
        assert_eq!(end.write(b"x"), Progress::Lost);

        let mut idle = Net::new(LIMITS, lossy(0.5));
        idle.run_for(4 * DEFAULT_LIVENESS);
        assert!(!idle.ends[0].is_finished() && !idle.ends[1].is_finished());
    }
}
