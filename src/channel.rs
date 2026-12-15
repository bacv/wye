use std::{
    collections::HashMap,
    io,
    io::{Read, Write},
    iter,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    code::Code,
    packet,
    packet::{Datagram, MAX_ANSWER_PAYLOAD, MAX_DATAGRAM, SEALED_HEADER_LEN},
    reliable::{Arrival, Connection, Limits, Outgoing, Progress},
    secure,
    secure::{FirstMessage, Keys, Matched},
    sys,
};

/// How often a blocked receive looks up from the socket to see whether to
/// stop.
const POLL: Duration = Duration::from_millis(100);
const FIRST_RESEND: Duration = Duration::from_millis(100);
const LAST_RESEND: Duration = Duration::from_millis(500);
/// How long closing an endpoint waits for its connections to end in order.
const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// Larger than any datagram this sends, so that a larger one is noticed.
const RECEIVE_BUFFER: usize = 2048;
/// Room for bursts in the system's socket buffers, where it allows that much.
const SOCKET_BUFFER: usize = 4 << 20;

/// Decides about a joining peer's first message; it stays unanswered unless
/// [`Hail::accept`] is called.
pub type Admit = Box<dyn Fn(Hail<'_>) + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("cannot reach the other end: {0}")]
    Unreachable(#[source] io::Error),
    #[error("no answer")]
    NoAnswer,
    #[error("the handshake failed: {0}")]
    Noise(#[source] snow::Error),
}

#[derive(Debug, thiserror::Error)]
pub enum AcceptError {
    #[error("the answer is too long for one datagram")]
    TooLong,
    #[error("the handshake failed: {0}")]
    Noise(#[from] snow::Error),
    #[error("cannot start a thread: {0}")]
    Thread(#[source] io::Error),
}

/// A UDP socket and the connections it carries.
pub struct Endpoint {
    shared: Arc<Shared>,
}

/// A joining peer's first message, waiting to be accepted or ignored.
pub struct Hail<'a> {
    shared: &'a Arc<Shared>,
    first: FirstMessage,
    sender: u32,
    from: SocketAddr,
}

/// An established connection: an ordered, reliable byte stream each way.
/// It closes when the last of its parts is dropped.
pub struct Channel {
    pub reader: Reader,
    pub writer: Writer,
    pub closer: Closer,
}

pub struct Reader(Arc<Handle>);

pub struct Writer(Arc<Handle>);

/// Closes the channel from any thread.
#[derive(Clone)]
pub struct Closer(Arc<Handle>);

struct Handle(Arc<Link>);

struct Shared {
    socket: Arc<UdpSocket>,
    limits: Limits,
    links: Mutex<Links>,
    settled: Condvar,
    admit: Mutex<Option<Admit>>,
    /// A joining peer's endpoint carries its one connection only.
    joined: bool,
    stopped: AtomicBool,
}

#[derive(Default)]
struct Links {
    by_id: HashMap<u32, Arc<Link>>,
    by_first: HashMap<FirstMessage, u32>,
}

struct Link {
    socket: Arc<UdpSocket>,
    /// A connected socket must send with `send`; macOS refuses `send_to`.
    connected: bool,
    remote_id: u32,
    keys: Keys,
    state: Mutex<LinkState>,
    readable: Condvar,
    writable: Condvar,
    timer: Condvar,
    /// Keeps packets on the wire in the order of their numbers.
    sending: Mutex<()>,
}

struct LinkState {
    connection: Connection,
    addr: SocketAddr,
    /// Sent again for a repeated first message until the peer is heard.
    answer: Option<Vec<u8>>,
    waiting: Waiting,
}

/// Who sleeps on the link, so that only they are woken.
#[derive(Default)]
struct Waiting {
    reader: bool,
    writer: bool,
    timer_until: Option<Instant>,
}

/// Joins the endpoint at `addr` with `code`. Returns the channel and the
/// payload of the answer.
pub fn connect(
    addr: SocketAddr,
    code: &Code,
    patience: Duration,
    limits: Limits,
) -> Result<(Channel, Vec<u8>), ConnectError> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(ConnectError::Unreachable)?;
    socket.connect(addr).map_err(ConnectError::Unreachable)?;
    let id = random_id();
    let (initiator, first) = secure::start(code).map_err(ConnectError::Noise)?;
    let initiation = packet::initiation(id, &first);
    let (remote_id, message, rtt) = handshake(&socket, &initiation, id, patience)?;
    let (keys, payload) = initiator.finish(&message).map_err(ConnectError::Noise)?;
    let shared = Arc::new(Shared::new(socket, limits, None, true));
    let link = Arc::new(shared.link(remote_id, keys, addr, None));
    link.lock().connection.assume_round_trip(rtt);
    shared.links().by_id.insert(id, Arc::clone(&link));
    let channel = Arc::clone(&shared)
        .start(id, link)
        .and_then(|channel| shared.start_receiving().map(|()| channel))
        .map_err(ConnectError::Unreachable)?;

    Ok((channel, payload))
}

/// Sends the first message until the answer comes. Returns the other end's
/// id, the answer and how long it took since the last first message.
fn handshake(
    socket: &UdpSocket,
    initiation: &[u8],
    id: u32,
    patience: Duration,
) -> Result<(u32, Vec<u8>, Duration), ConnectError> {
    let deadline = Instant::now() + patience;
    let mut wait = FIRST_RESEND;
    let mut buffer = [0; RECEIVE_BUFFER];

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(ConnectError::NoAnswer);
        }
        socket.send(initiation).map_err(ConnectError::Unreachable)?;
        let resend_at = (now + wait).min(deadline);
        if let Some((remote_id, answer)) = receive_answer(socket, id, resend_at, &mut buffer)? {
            return Ok((remote_id, answer, now.elapsed()));
        }
        wait = (wait * 3 / 2).min(LAST_RESEND);
    }
}

fn receive_answer(
    socket: &UdpSocket,
    id: u32,
    until: Instant,
    buffer: &mut [u8],
) -> Result<Option<(u32, Vec<u8>)>, ConnectError> {
    while let Some(left) = until
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
    {
        socket
            .set_read_timeout(Some(left))
            .map_err(ConnectError::Unreachable)?;
        match socket.recv(buffer) {
            Ok(len) => {
                if let Some(Datagram::Answer {
                    receiver,
                    sender,
                    message,
                }) = packet::parse(&buffer[..len])
                    && receiver == id
                {
                    return Ok(Some((sender, message.to_vec())));
                }
            }
            Err(err) if is_transient(&err) => {}
            Err(err) => return Err(ConnectError::Unreachable(err)),
        }
    }

    Ok(None)
}

fn is_transient(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

fn random_id() -> u32 {
    let mut bytes = [0; 4];
    getrandom::fill(&mut bytes).expect("the operating system provides random bytes");

    u32::from_le_bytes(bytes)
}

fn receive_datagrams(shared: &Arc<Shared>) {
    let mut buffer = vec![0; RECEIVE_BUFFER];
    let mut plaintext = vec![0; MAX_DATAGRAM];
    while !shared.is_done() {
        if let Ok((len, from)) = shared.socket.recv_from(&mut buffer) {
            shared.dispatch(&buffer[..len], from, &mut plaintext);
        }
    }
}

/// Runs the timers of one connection until it is finished.
fn drive(shared: &Shared, link: &Link, id: u32) {
    while link.wait_for_deadline() {
        link.send_due();
    }
    shared.forget(id);
}

fn lost() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "the connection is lost")
}

impl Endpoint {
    /// Serves joining peers on `socket`; `admit` decides about each.
    pub fn listen(socket: UdpSocket, limits: Limits, admit: Admit) -> io::Result<Self> {
        let shared = Arc::new(Shared::new(socket, limits, Some(admit), false));
        shared.start_receiving()?;

        Ok(Self { shared })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.shared.socket.local_addr()
    }

    /// Takes no new connections, gives the open ones a moment to end in
    /// order, cuts the rest and lets go of the port.
    pub fn close(&self) {
        drop(self.shared.admit.lock().unwrap().take());
        for link in self.shared.wait_until_settled(CLOSE_WAIT) {
            link.abort();
        }
        self.shared.stopped.store(true, Ordering::SeqCst);
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.close();
    }
}

impl Hail<'_> {
    #[must_use]
    pub const fn first(&self) -> &FirstMessage {
        &self.first
    }

    #[must_use]
    pub const fn from(&self) -> SocketAddr {
        self.from
    }

    /// Answers with `payload`, which completes the handshake.
    pub fn accept(self, matched: Matched, payload: &[u8]) -> Result<Channel, AcceptError> {
        if payload.len() > MAX_ANSWER_PAYLOAD {
            return Err(AcceptError::TooLong);
        }
        let (keys, message) = secure::answer(matched, payload)?;
        let mut links = self.shared.links();
        let id = iter::repeat_with(random_id)
            .find(|id| !links.by_id.contains_key(id))
            .expect("an endless supply of ids has a free one");
        let answer = packet::answer(self.sender, id, &message);
        let link = Arc::new(
            self.shared
                .link(self.sender, keys, self.from, Some(answer.clone())),
        );
        links.by_id.insert(id, Arc::clone(&link));
        links.by_first.insert(self.first, id);
        drop(links);
        link.send_to(&answer, self.from);

        Arc::clone(self.shared)
            .start(id, link)
            .map_err(AcceptError::Thread)
    }
}

impl Channel {
    fn new(link: Arc<Link>) -> Self {
        let handle = Arc::new(Handle(link));

        Self {
            reader: Reader(Arc::clone(&handle)),
            writer: Writer(Arc::clone(&handle)),
            closer: Closer(handle),
        }
    }
}

impl Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.0.read(buf)
    }
}

impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.0.write(buf)
    }

    /// Everything written is on its way already.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Closer {
    pub fn close(&self) {
        self.0.0.close();
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Shared {
    fn new(socket: UdpSocket, limits: Limits, admit: Option<Admit>, joined: bool) -> Self {
        sys::enlarge_buffers(&socket, SOCKET_BUFFER);

        Self {
            socket: Arc::new(socket),
            limits,
            links: Mutex::default(),
            settled: Condvar::new(),
            admit: Mutex::new(admit),
            joined,
            stopped: AtomicBool::new(false),
        }
    }

    fn links(&self) -> MutexGuard<'_, Links> {
        self.links.lock().unwrap()
    }

    fn start_receiving(self: &Arc<Self>) -> io::Result<()> {
        self.socket.set_read_timeout(Some(POLL))?;
        let shared = Arc::clone(self);
        thread::Builder::new()
            .name("channel-receive".into())
            .spawn(move || receive_datagrams(&shared))?;

        Ok(())
    }

    fn link(&self, remote_id: u32, keys: Keys, addr: SocketAddr, answer: Option<Vec<u8>>) -> Link {
        let state = LinkState {
            connection: Connection::new(self.limits, Instant::now()),
            addr,
            answer,
            waiting: Waiting::default(),
        };

        Link {
            socket: Arc::clone(&self.socket),
            connected: self.joined,
            remote_id,
            keys,
            state: Mutex::new(state),
            readable: Condvar::new(),
            writable: Condvar::new(),
            timer: Condvar::new(),
            sending: Mutex::new(()),
        }
    }

    /// Starts the timers of a link that is in the table already.
    fn start(self: Arc<Self>, id: u32, link: Arc<Link>) -> io::Result<Channel> {
        let driven = Arc::clone(&link);
        let spawned = thread::Builder::new()
            .name("channel-timer".into())
            .spawn(move || drive(&self, &driven, id));
        if let Err(err) = spawned {
            link.abort();

            return Err(err);
        }
        link.send_due();

        Ok(Channel::new(link))
    }

    fn is_done(&self) -> bool {
        self.stopped.load(Ordering::SeqCst) || (self.joined && self.links().by_id.is_empty())
    }

    /// Waits until every link is settled, at most for `limit`. Returns the
    /// links.
    fn wait_until_settled(&self, limit: Duration) -> Vec<Arc<Link>> {
        let (links, _) = self
            .settled
            .wait_timeout_while(self.links(), limit, |links| {
                !links.by_id.values().all(|link| link.is_settled())
            })
            .unwrap();
        let remaining = links.by_id.values().cloned().collect();
        drop(links);

        remaining
    }

    fn forget(&self, id: u32) {
        let mut links = self.links();
        links.by_id.remove(&id);
        links.by_first.retain(|_, known| *known != id);
        drop(links);
        self.settled.notify_all();
    }

    fn dispatch(self: &Arc<Self>, bytes: &[u8], from: SocketAddr, plaintext: &mut [u8]) {
        match packet::parse(bytes) {
            Some(Datagram::Sealed {
                receiver,
                number,
                sealed,
            }) => {
                let link = self.links().by_id.get(&receiver).cloned();
                if let Some(link) = link {
                    link.receive(number, sealed, from, plaintext);
                    if link.is_settled() {
                        self.settled.notify_all();
                    }
                }
            }
            Some(Datagram::Initiation { sender, first }) => self.hailed(sender, first, from),
            Some(Datagram::Answer { .. }) | None => {}
        }
    }

    /// A repeated first message gets the same answer, and is not admitted
    /// again.
    fn hailed(self: &Arc<Self>, sender: u32, first: FirstMessage, from: SocketAddr) {
        let links = self.links();
        let known = links
            .by_first
            .get(&first)
            .and_then(|id| links.by_id.get(id))
            .cloned();
        drop(links);
        if let Some(link) = known {
            link.answer_again(from);

            return;
        }
        let admit = self.admit.lock().unwrap();
        if let Some(admit) = admit.as_ref() {
            admit(Hail {
                shared: self,
                first,
                sender,
                from,
            });
        }
    }
}

impl Link {
    fn lock(&self) -> MutexGuard<'_, LinkState> {
        self.state.lock().unwrap()
    }

    fn receive(&self, number: u64, sealed: &[u8], from: SocketAddr, plaintext: &mut [u8]) {
        let Ok(len) = self.keys.open(number, sealed, plaintext) else {
            return;
        };
        let mut state = self.lock();
        let arrival = state
            .connection
            .receive(number, &plaintext[..len], Instant::now());
        if arrival == Ok(Arrival::Newest) {
            state.addr = from;
        }
        if arrival.is_ok() {
            state.answer = None;
        }
        drop(state);
        self.send_due();
    }

    fn is_settled(&self) -> bool {
        self.lock().connection.is_settled()
    }

    fn answer_again(&self, to: SocketAddr) {
        let answer = self.lock().answer.clone();
        if let Some(answer) = answer {
            self.send_to(&answer, to);
        }
    }

    /// Sends what the connection has to send now, and wakes whoever waits
    /// on it.
    fn send_due(&self) {
        let sending = self.sending.lock().unwrap();
        let mut state = self.lock();
        let now = Instant::now();
        let packets: Vec<Outgoing> = iter::from_fn(|| state.connection.transmit(now)).collect();
        let addr = state.addr;
        self.wake(&state);
        drop(state);
        for outgoing in packets {
            self.seal_and_send(&outgoing, addr);
        }
        drop(sending);
    }

    /// Wakes whoever sleeps on the link and now has something to do.
    fn wake(&self, state: &LinkState) {
        let connection = &state.connection;
        if state.waiting.reader && connection.is_readable() {
            self.readable.notify_all();
        }
        if state.waiting.writer && connection.is_writable() {
            self.writable.notify_all();
        }
        let timer_is_late = state
            .waiting
            .timer_until
            .is_some_and(|until| connection.deadline().is_none_or(|at| at < until));
        if timer_is_late {
            self.timer.notify_all();
        }
    }

    fn seal_and_send(&self, outgoing: &Outgoing, addr: SocketAddr) {
        let mut bytes = packet::sealed(self.remote_id, outgoing.number, outgoing.payload.len());
        let sealed = self.keys.seal(
            outgoing.number,
            &outgoing.payload,
            &mut bytes[SEALED_HEADER_LEN..],
        );
        if sealed.is_ok() {
            self.send_to(&bytes, addr);
        }
    }

    /// A datagram that cannot be sent counts as lost on the way.
    fn send_to(&self, bytes: &[u8], addr: SocketAddr) {
        drop(if self.connected {
            self.socket.send(bytes)
        } else {
            self.socket.send_to(bytes, addr)
        });
    }

    /// Waits until the connection has something to do on its own. `false`
    /// once it is finished.
    fn wait_for_deadline(&self) -> bool {
        let mut state = self.lock();

        loop {
            let now = Instant::now();
            let Some(at) = state.connection.deadline() else {
                return false;
            };
            if at <= now {
                return true;
            }
            state.waiting.timer_until = Some(at);
            state = self.timer.wait_timeout(state, at - now).unwrap().0;
            state.waiting.timer_until = None;
        }
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = self.lock();

        loop {
            match state.connection.read(buf) {
                Progress::Done(count) => {
                    drop(state);
                    self.send_due();

                    return Ok(count);
                }
                Progress::Blocked => {
                    state.waiting.reader = true;
                    state = self.readable.wait(state).unwrap();
                    state.waiting.reader = false;
                }
                Progress::Ended => return Ok(0),
                Progress::Lost => return Err(lost()),
            }
        }
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.lock();

        loop {
            match state.connection.write(buf) {
                Progress::Done(count) => {
                    drop(state);
                    self.send_due();

                    return Ok(count);
                }
                Progress::Blocked => {
                    state.waiting.writer = true;
                    state = self.writable.wait(state).unwrap();
                    state.waiting.writer = false;
                }
                Progress::Ended => return Err(io::ErrorKind::BrokenPipe.into()),
                Progress::Lost => return Err(lost()),
            }
        }
    }

    fn close(&self) {
        self.lock().connection.close();
        self.send_due();
    }

    fn abort(&self) {
        let mut state = self.lock();
        state.connection.abort();
        self.wake(&state);
        drop(state);
    }
}
