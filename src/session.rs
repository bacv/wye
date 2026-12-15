use std::{
    ffi::OsString,
    fs,
    fs::{File, OpenOptions},
    io,
    io::{Read, Write},
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{Arc, Condvar, Mutex, MutexGuard, mpsc},
    thread,
    time::{Duration, Instant},
};

use crate::{
    backlog::Backlog,
    client::SESSION_VAR,
    control::{Refusal, SessionInfo, Start},
    host::Guests,
    message::{Hello, Message, Mode, Size},
    sys,
    sys::Signal,
};

const OUTPUT_CHUNK: usize = 16 * 1024;
const INPUT_CHUNK: usize = 16 * 1024;
/// How often a quiet session checks whether its program has exited, in case
/// something else still holds the terminal open.
const EXIT_CHECK: Duration = Duration::from_millis(500);
const KILL_GRACE: Duration = Duration::from_secs(2);

/// How a reader or writer of a session takes part. Terminals are counted,
/// and detached by `wye detach` like peers; taps only watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Terminal(Mode),
    Peer(Mode),
    Tap,
}

/// How a seat stopped taking part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Departure {
    /// It said it leaves for good.
    Left,
    /// Its reader failed or ended without a word.
    Lost,
}

/// A program running in a terminal of its own.
pub struct Session {
    pub number: u32,
    pub command: Vec<OsString>,
    pub dir: PathBuf,
    started: Instant,
    pid: u32,
    master: File,
    /// One writer at a time, so that input from every source arrives whole
    /// and in order.
    input: Mutex<File>,
    fifo_path: PathBuf,
    /// Opened for reading and writing, so that it never sees an end of file
    /// when writers close it.
    fifo: File,
    pub guests: Guests,
    child: Mutex<Child>,
    shared: Mutex<Shared>,
    over: Condvar,
}

#[derive(Default)]
struct Shared {
    backlog: Backlog,
    /// In the order they came.
    seats: Vec<Seat>,
    next_seat: u64,
    is_over: bool,
    /// Over, and forgotten by the server.
    is_gone: bool,
}

struct Seat {
    id: u64,
    role: Role,
    size: Option<Size>,
    outbox: mpsc::Sender<Message>,
}

impl Role {
    #[must_use]
    pub const fn mode(self) -> Mode {
        match self {
            Self::Terminal(mode) | Self::Peer(mode) => mode,
            Self::Tap => Mode::Watch,
        }
    }

    const fn types(self) -> bool {
        matches!(self, Self::Terminal(Mode::Type) | Self::Peer(Mode::Type))
    }

    const fn is_detachable(self) -> bool {
        matches!(self, Self::Terminal(_) | Self::Peer(_))
    }
}

impl Session {
    pub fn start(number: u32, start: &Start, fifo_path: &Path) -> Result<Self, Refusal> {
        let (program, args) = start.command.split_first().ok_or(Refusal::NoCommand)?;
        let cannot_start = |err: io::Error| Refusal::CannotStart {
            program: program.to_string_lossy().into_owned(),
            errno: err.raw_os_error().unwrap_or(libc::EINVAL),
        };
        let pty = sys::open_pty(start.size).map_err(cannot_start)?;
        let master = File::from(pty.master);
        let input = master.try_clone().map_err(cannot_start)?;
        let fifo = open_fifo(fifo_path).map_err(cannot_start)?;
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(&start.dir)
            .env_clear()
            .envs(start.env.iter().map(|(name, value)| (name, value)))
            .env(SESSION_VAR, number.to_string());
        let child = sys::spawn_in_pty(&mut command, &pty.slave).map_err(|err| {
            drop(fs::remove_file(fifo_path));

            cannot_start(err)
        })?;

        Ok(Self {
            number,
            command: start.command.clone(),
            dir: start.dir.clone(),
            started: Instant::now(),
            pid: child.id(),
            master,
            input: Mutex::new(input),
            fifo_path: fifo_path.to_owned(),
            fifo,
            guests: Guests::default(),
            child: Mutex::new(child),
            shared: Mutex::default(),
            over: Condvar::new(),
        })
    }

    /// Starts passing output on and reading the named pipe. `when_over` runs
    /// once the session has ended, before [`Session::kill`] returns.
    pub fn run(self: &Arc<Self>, when_over: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let fifo = self.fifo.try_clone()?;
        let session = Arc::clone(self);
        thread::Builder::new()
            .name("wye-fifo".into())
            .spawn(move || session.read_fifo(fifo))?;
        let session = Arc::clone(self);
        thread::Builder::new()
            .name("wye-output".into())
            .spawn(move || {
                session.pass_output();
                session.end(when_over);
            })?;

        Ok(())
    }

    /// Lets `reader` and `writer` take part in the session, starting with a
    /// hello and the kept output, and returns the seat. The seat is left once
    /// the reader is done, so that what came before a closed writer is still
    /// typed, and then `on_departure` runs.
    pub fn seat<R, W>(
        self: &Arc<Self>,
        reader: R,
        writer: W,
        role: Role,
        on_departure: impl FnOnce(Departure) + Send + 'static,
    ) -> io::Result<u64>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        let (id, inbox) = self.add_seat(role);
        thread::Builder::new()
            .name("wye-seat-out".into())
            .spawn(move || deliver(&inbox, writer))?;
        let session = Arc::clone(self);
        thread::Builder::new()
            .name("wye-seat-in".into())
            .spawn(move || {
                let departure = session.listen(id, reader);
                session.leave(id);
                on_departure(departure);
            })?;

        Ok(id)
    }

    /// Types `bytes` into the program, as if from the keyboard.
    pub fn type_in(&self, bytes: &[u8]) {
        let mut input = self.input.lock().unwrap();
        if let Err(err) = input.write_all(bytes) {
            eprintln!("wye: typing into session {}: {err}", self.number);
        }
    }

    /// Types everything `input` gives until it ends.
    pub fn type_all(&self, input: &mut impl Read) {
        let mut buffer = vec![0u8; INPUT_CHUNK];
        while let Ok(read @ 1..) = input.read(&mut buffer) {
            self.type_in(&buffer[..read]);
        }
    }

    #[must_use]
    pub fn kept(&self) -> Vec<u8> {
        self.lock().backlog.contents()
    }

    /// Takes the session off all its terminals and peers, which are then
    /// forgotten. Taps stay.
    pub fn detach(&self) {
        self.lock().seats.retain(|seat| {
            let is_detachable = seat.role.is_detachable();
            if is_detachable {
                drop(seat.outbox.send(Message::Detached));
            }

            !is_detachable
        });
        self.guests.forget_peers();
    }

    /// Takes one seat off for good.
    pub fn dismiss(&self, seat: u64) {
        self.lock().seats.retain(|held| {
            let is_dismissed = held.id == seat;
            if is_dismissed {
                drop(held.outbox.send(Message::Kicked));
            }

            !is_dismissed
        });
    }

    /// Hangs up on the program, kills it if it stays, and returns once the
    /// session is over.
    pub fn kill(&self) {
        self.signal(Signal::HangUp);
        if !self.wait_until_over(KILL_GRACE) {
            self.signal(Signal::Kill);
            self.wait_until_over(KILL_GRACE);
        }
    }

    #[must_use]
    pub fn info(&self) -> SessionInfo {
        let terminals = self
            .lock()
            .seats
            .iter()
            .filter(|seat| matches!(seat.role, Role::Terminal(_)))
            .count();

        SessionInfo {
            number: self.number,
            command: self.command.clone(),
            dir: self.dir.clone(),
            terminals: u32::try_from(terminals).unwrap_or(u32::MAX),
            peers: self.guests.peer_count(),
            unused_codes: self.guests.unused(),
            up: self.started.elapsed(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    /// The seat's messages start with the hello and the kept output, and end
    /// at once if the session has ended.
    fn add_seat(&self, role: Role) -> (u64, mpsc::Receiver<Message>) {
        let (outbox, inbox) = mpsc::channel();
        let hello = Hello {
            session: self.number,
            mode: role.mode(),
        };
        let mut shared = self.lock();
        let id = shared.next_seat;
        shared.next_seat += 1;
        drop(outbox.send(Message::Hello(hello)));
        drop(outbox.send(Message::Output(shared.backlog.contents())));
        if shared.is_over {
            drop(outbox.send(Message::Ended));
        } else {
            shared.seats.push(Seat {
                id,
                role,
                size: None,
                outbox,
            });
        }
        drop(shared);

        (id, inbox)
    }

    fn pass_output(&self) {
        let mut buffer = vec![0u8; OUTPUT_CHUNK];
        loop {
            let Ok(ready) = sys::wait_readable(&[self.master.as_fd()], Some(EXIT_CHECK)) else {
                return;
            };
            if ready != [true] {
                if self.program_exited() {
                    return;
                }
                continue;
            }
            match (&self.master).read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => self.show(&buffer[..read]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    }

    fn show(&self, output: &[u8]) {
        let mut shared = self.lock();
        shared.backlog.push(output);
        for seat in &shared.seats {
            drop(seat.outbox.send(Message::Output(output.to_vec())));
        }
    }

    fn program_exited(&self) -> bool {
        self.child
            .lock()
            .unwrap()
            .try_wait()
            .map_or(true, |status| status.is_some())
    }

    /// Tells everyone, and hangs up on whatever the program left behind.
    fn end(&self, when_over: impl FnOnce()) {
        let mut shared = self.lock();
        shared.is_over = true;
        for seat in shared.seats.drain(..) {
            drop(seat.outbox.send(Message::Ended));
        }
        drop(shared);
        self.guests.close();
        drop(fs::remove_file(&self.fifo_path));
        drop((&self.fifo).write_all(&[0]));
        drop(sys::signal_group(self.pid, Signal::HangUp));
        when_over();
        self.lock().is_gone = true;
        self.over.notify_all();
        drop(self.child.lock().unwrap().wait());
    }

    /// The program is waited for only once the session is gone, so its
    /// process group cannot belong to anyone else before.
    fn signal(&self, signal: Signal) {
        let shared = self.lock();
        if !shared.is_gone {
            drop(sys::signal_group(self.pid, signal));
        }
    }

    fn wait_until_over(&self, limit: Duration) -> bool {
        self.over
            .wait_timeout_while(self.lock(), limit, |shared| !shared.is_gone)
            .unwrap()
            .0
            .is_gone
    }

    /// The byte that [`Session::end`] writes to wake this up is not typed.
    fn read_fifo(&self, mut fifo: File) {
        let mut buffer = vec![0u8; INPUT_CHUNK];
        while let Ok(read @ 1..) = fifo.read(&mut buffer) {
            if self.lock().is_over {
                return;
            }
            self.type_in(&buffer[..read]);
        }
    }

    fn listen(&self, id: u64, mut reader: impl Read) -> Departure {
        loop {
            match Message::read_from(&mut reader) {
                Ok(Message::Input(bytes)) if self.may_type(id) => self.type_in(&bytes),
                Ok(Message::Resize(size)) => self.resize(id, size),
                Ok(Message::Leave) => return Departure::Left,
                Ok(_) => {}
                Err(_) => return Departure::Lost,
            }
        }
    }

    fn may_type(&self, id: u64) -> bool {
        self.lock()
            .seats
            .iter()
            .any(|seat| seat.id == id && seat.role.types())
    }

    fn resize(&self, id: u64, size: Size) {
        let mut shared = self.lock();
        if let Some(seat) = shared
            .seats
            .iter_mut()
            .find(|seat| seat.id == id && seat.role.types())
        {
            seat.size = Some(size);
            self.follow_leader(&shared);
        }
    }

    fn leave(&self, id: u64) {
        let mut shared = self.lock();
        let before = shared.seats.len();
        shared.seats.retain(|seat| seat.id != id);
        if shared.seats.len() != before {
            self.follow_leader(&shared);
        }
    }

    /// The session has the size of the typing terminal that attached last.
    fn follow_leader(&self, shared: &Shared) {
        let leader = shared.seats.iter().rev().find(|seat| seat.role.types());
        if let Some(size) = leader.and_then(|seat| seat.size)
            && let Err(err) = sys::set_terminal_size(self.master.as_fd(), size)
        {
            eprintln!("wye: resizing session {}: {err}", self.number);
        }
    }
}

fn open_fifo(path: &Path) -> io::Result<File> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    sys::make_fifo(path)?;

    OpenOptions::new().read(true).write(true).open(path)
}

/// Writes messages until the session ends, the seat is detached or the
/// other end goes away.
fn deliver(inbox: &mpsc::Receiver<Message>, mut writer: impl Write) {
    for message in inbox {
        if message.write_to(&mut writer).is_err() || writer.flush().is_err() {
            return;
        }
        if message.is_last() {
            return;
        }
    }
}
