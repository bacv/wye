#![allow(dead_code, reason = "each test file uses its own part of this")]

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap},
    env, fs,
    fs::File,
    io::{Read as _, Write as _},
    net::{SocketAddr, UdpSocket},
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    process::{self, Child, Command, Output, Stdio},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    thread,
    thread::JoinHandle,
    time::{Duration, Instant},
};

use wye::{message::Size, sys};

pub const WYE: &str = env!("CARGO_BIN_EXE_wye");
const RELAY_POLL: Duration = Duration::from_millis(20);
const RELAY_BUFFER: usize = 4 << 20;

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

/// One user's wye server, apart from any other, with its directory removed
/// when dropped.
pub struct Wye {
    root: PathBuf,
    liveness_secs: Option<f64>,
}

pub struct Answer {
    pub code: i32,
    pub out: String,
    pub err: String,
}

/// What happens to datagrams on their way through a relay, each way.
#[derive(Debug, Clone, Copy, Default)]
pub struct Conditions {
    pub loss: f64,
    pub delay: Duration,
    pub cut: bool,
    /// The first this many datagrams from the host are lost.
    pub lose_first_down: usize,
}

/// Passes UDP datagrams between peers and `upstream` under some
/// conditions, each peer from a port of its own. Stops when dropped.
pub struct Relay {
    pub port: u16,
    shared: Arc<RelayShared>,
    threads: Vec<JoinHandle<()>>,
}

/// A `wye` command running in a terminal of the test's own.
pub struct Terminal {
    child: Child,
    master: File,
    shown: Arc<Mutex<Vec<u8>>>,
}

struct RelayShared {
    near: UdpSocket,
    upstream: SocketAddr,
    /// The socket that speaks to the host for each peer.
    routes: Mutex<HashMap<SocketAddr, Arc<UdpSocket>>>,
    listeners: Mutex<Vec<JoinHandle<()>>>,
    conditions: Mutex<Conditions>,
    random: Mutex<u64>,
    passed: Mutex<[usize; 2]>,
    queue: Mutex<BinaryHeap<Reverse<Scheduled>>>,
    queued: Condvar,
    stopped: AtomicBool,
}

type Queue<'a> = MutexGuard<'a, BinaryHeap<Reverse<Scheduled>>>;

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Scheduled {
    due: Instant,
    order: u64,
    peer: SocketAddr,
    up: bool,
    bytes: Vec<u8>,
}

impl Wye {
    pub fn new(label: &str) -> Self {
        let number = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let root = env::temp_dir().join(format!("wye-{label}-{}-{number}", process::id()));
        drop(fs::remove_dir_all(&root));
        fs::create_dir_all(&root).unwrap();

        Self {
            root: root.canonicalize().unwrap(),
            liveness_secs: None,
        }
    }

    /// Connections of this server and its commands are lost after this much
    /// silence instead of 30 s.
    pub const fn losing_connections_after(mut self, secs: f64) -> Self {
        self.liveness_secs = Some(secs);

        self
    }

    pub fn dir(&self) -> PathBuf {
        self.root.join("ctl")
    }

    /// Where sessions start, unless a test says otherwise.
    pub fn home(&self) -> &Path {
        &self.root
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(WYE);
        command
            .args(args)
            .current_dir(&self.root)
            .env("WYE_DIR", self.dir())
            .env("PS1", "$ ")
            .env_remove("WYE");
        if let Some(secs) = self.liveness_secs {
            command.env("WYE_LIVENESS_SECS", secs.to_string());
        }

        command
    }

    pub fn run(&self, args: &[&str]) -> Answer {
        answer(&self.command(args).stdin(Stdio::null()).output().unwrap())
    }

    pub fn run_with_input(&self, args: &[&str], input: &[u8]) -> Answer {
        run_with_input(&mut self.command(args), input)
    }

    /// Runs a command that must succeed, and returns what it printed.
    pub fn ok(&self, args: &[&str]) -> String {
        let answer = self.run(args);
        assert_eq!(answer.code, 0, "wye {args:?} failed: {}", answer.err);

        answer.out
    }

    pub fn send(&self, session: &str, input: &str) {
        let answer = self.run_with_input(&["send", session], input.as_bytes());
        assert_eq!(answer.code, 0, "wye send failed: {}", answer.err);
    }

    pub fn kept(&self, session: &str) -> String {
        self.ok(&["tap", "-n", session])
    }

    /// Waits until the kept output of a session shows `text`.
    pub fn wait_for_kept(&self, session: &str, text: &str) {
        wait_for(&format!("session {session} to show {text:?}"), || {
            self.kept(session).contains(text)
        });
    }

    pub fn running(&self) -> bool {
        self.dir().join("sock").exists()
    }

    pub fn wait_until_stopped(&self) {
        wait_for("the server to exit", || !self.running());
    }

    pub fn attach(&self, args: &[&str], size: Size) -> Terminal {
        self.attach_with_env(args, size, &[])
    }

    pub fn attach_with_env(&self, args: &[&str], size: Size, env: &[(&str, &str)]) -> Terminal {
        let pty = sys::open_pty(size).unwrap();
        let mut command = self.command(args);
        command.envs(env.iter().copied());
        let child = sys::spawn_in_pty(&mut command, &pty.slave).unwrap();
        let master = File::from(pty.master);
        let shown = Arc::new(Mutex::new(Vec::new()));
        let mut reader = master.try_clone().unwrap();
        let collected = Arc::clone(&shown);
        thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                collected.lock().unwrap().extend_from_slice(&buffer[..read]);
            }
        });

        Terminal {
            child,
            master,
            shown,
        }
    }
}

impl Drop for Wye {
    fn drop(&mut self) {
        self.run(&["kill", "--all"]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        drop(fs::remove_dir_all(&self.root));
    }
}

impl Terminal {
    pub fn shown(&self) -> String {
        String::from_utf8_lossy(&self.shown.lock().unwrap()).into_owned()
    }

    pub fn wait_for(&self, text: &str) {
        wait_for(&format!("the terminal to show {text:?}"), || {
            self.shown().contains(text)
        });
    }

    pub fn type_keys(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }

    pub fn resize(&self, size: Size) {
        sys::set_terminal_size(self.master.as_fd(), size).unwrap();
    }

    /// Waits for the command to return, and gives its exit code.
    pub fn wait_for_exit(&mut self) -> i32 {
        let mut code = None;
        wait_for("the terminal's wye to return", || {
            code = self.child.try_wait().unwrap();

            code.is_some()
        });

        code.unwrap().code().unwrap_or(-1)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

impl Relay {
    pub fn new(upstream: u16, seed: u64, conditions: Conditions) -> Self {
        let near = UdpSocket::bind("127.0.0.1:0").unwrap();
        near.set_read_timeout(Some(RELAY_POLL)).unwrap();
        sys::enlarge_buffers(&near, RELAY_BUFFER);
        let port = near.local_addr().unwrap().port();
        let shared = Arc::new(RelayShared {
            near,
            upstream: SocketAddr::from(([127, 0, 0, 1], upstream)),
            routes: Mutex::default(),
            listeners: Mutex::default(),
            conditions: Mutex::new(conditions),
            random: Mutex::new(seed),
            passed: Mutex::new([0; 2]),
            queue: Mutex::default(),
            queued: Condvar::new(),
            stopped: AtomicBool::new(false),
        });
        let loops: [fn(&Arc<RelayShared>); 2] = [relay_up, deliver];
        let threads = loops
            .into_iter()
            .map(|run| {
                let shared = Arc::clone(&shared);
                thread::spawn(move || run(&shared))
            })
            .collect();

        Self {
            port,
            shared,
            threads,
        }
    }

    /// A `host:port:code` target that reaches the host of `line` through
    /// this relay.
    pub fn target(&self, line: &str) -> String {
        let code = line.split_once(':').unwrap().1;

        format!("127.0.0.1:{}:{code}", self.port)
    }

    pub fn cut(&self) {
        self.shared.conditions.lock().unwrap().cut = true;
    }

    pub fn mend(&self) {
        self.shared.conditions.lock().unwrap().cut = false;
    }

    /// From now on datagrams of every peer reach the host from another port.
    pub fn roam(&self) {
        let peers: Vec<SocketAddr> = self.shared.routes.lock().unwrap().keys().copied().collect();
        for peer in peers {
            self.shared.open_route(peer);
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.shared.queued.notify_all();
        for thread in self.threads.drain(..) {
            thread.join().unwrap();
        }
        let listeners = std::mem::take(&mut *self.shared.listeners.lock().unwrap());
        for listener in listeners {
            listener.join().unwrap();
        }
    }
}

impl RelayShared {
    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn queue(&self) -> Queue<'_> {
        self.queue.lock().unwrap()
    }

    fn route(self: &Arc<Self>, peer: SocketAddr) -> Arc<UdpSocket> {
        let known = self.routes.lock().unwrap().get(&peer).cloned();

        known.unwrap_or_else(|| self.open_route(peer))
    }

    fn open_route(self: &Arc<Self>, peer: SocketAddr) -> Arc<UdpSocket> {
        let far = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        far.set_read_timeout(Some(RELAY_POLL)).unwrap();
        sys::enlarge_buffers(&far, RELAY_BUFFER);
        self.routes.lock().unwrap().insert(peer, Arc::clone(&far));
        let (shared, listening) = (Arc::clone(self), Arc::clone(&far));
        let listener = thread::spawn(move || relay_down(&shared, peer, &listening));
        self.listeners.lock().unwrap().push(listener);

        far
    }

    fn is_route(&self, peer: SocketAddr, far: &Arc<UdpSocket>) -> bool {
        self.routes
            .lock()
            .unwrap()
            .get(&peer)
            .is_some_and(|current| Arc::ptr_eq(current, far))
    }

    /// Splitmix64: a fraction in [0, 1).
    fn random(&self) -> f64 {
        let mut mixed = {
            let mut state = self.random.lock().unwrap();
            *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            *state
        };
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^= mixed >> 31;

        (mixed >> 11) as f64 / (1u64 << 53) as f64
    }

    /// The next datagram that is due, after waiting a little for it.
    fn next_due(&self) -> Option<Scheduled> {
        pop_due(self.wait_for_change(self.queue()))
    }

    /// Waits until the first datagram is due or another one comes.
    fn wait_for_change<'a>(&self, queue: Queue<'a>) -> Queue<'a> {
        let now = Instant::now();
        let wait = queue.peek().map_or(RELAY_POLL, |Reverse(next)| {
            next.due.saturating_duration_since(now)
        });

        self.queued.wait_timeout(queue, wait).unwrap().0
    }

    fn take(&self, peer: SocketAddr, up: bool, bytes: &[u8]) {
        let conditions = *self.conditions.lock().unwrap();
        let count = {
            let mut passed = self.passed.lock().unwrap();
            passed[usize::from(!up)] += 1;
            passed[usize::from(!up)]
        };
        let lost_first = !up && count <= conditions.lose_first_down;
        if conditions.cut || lost_first || self.random() < conditions.loss {
            return;
        }
        self.queue().push(Reverse(Scheduled {
            due: Instant::now() + conditions.delay,
            order: ((count as u64) << 1) | u64::from(up),
            peer,
            up,
            bytes: bytes.to_vec(),
        }));
        self.queued.notify_all();
    }

    fn send(self: &Arc<Self>, scheduled: &Scheduled) {
        if scheduled.up {
            drop(
                self.route(scheduled.peer)
                    .send_to(&scheduled.bytes, self.upstream),
            );
        } else {
            drop(self.near.send_to(&scheduled.bytes, scheduled.peer));
        }
    }
}

fn relay_up(shared: &Arc<RelayShared>) {
    let mut buffer = [0; 2048];
    while !shared.stopped() {
        if let Ok((len, peer)) = shared.near.recv_from(&mut buffer) {
            shared.route(peer);
            shared.take(peer, true, &buffer[..len]);
        }
    }
}

/// Passes what the host sends to `far` down to `peer`, until `far` is no
/// longer the peer's route.
fn relay_down(shared: &RelayShared, peer: SocketAddr, far: &Arc<UdpSocket>) {
    let mut buffer = [0; 2048];
    while !shared.stopped() && shared.is_route(peer, far) {
        if let Ok(len) = far.recv(&mut buffer) {
            shared.take(peer, false, &buffer[..len]);
        }
    }
}

fn pop_due(mut queue: Queue<'_>) -> Option<Scheduled> {
    let is_due = queue
        .peek()
        .is_some_and(|Reverse(next)| next.due <= Instant::now());

    is_due
        .then(|| queue.pop())
        .flatten()
        .map(|Reverse(next)| next)
}

fn deliver(shared: &Arc<RelayShared>) {
    while !shared.stopped() {
        if let Some(next) = shared.next_due() {
            shared.send(&next);
        }
    }
}

/// The port of a `port:code` line.
pub fn port_of(line: &str) -> u16 {
    line.split(':').next().unwrap().parse().unwrap()
}

/// Whether something holds this UDP port of this machine.
pub fn listens(port: u16) -> bool {
    UdpSocket::bind(("0.0.0.0", port)).is_err()
}

pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);

    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn run_with_input(command: &mut Command, input: &[u8]) -> Answer {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A command that fails at once may not read its input.
    drop(child.stdin.take().unwrap().write_all(input));

    answer(&child.wait_with_output().unwrap())
}

fn answer(output: &Output) -> Answer {
    Answer {
        code: output.status.code().unwrap_or(-1),
        out: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        err: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    }
}
