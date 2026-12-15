use std::{
    collections::BTreeMap,
    fs,
    fs::{File, OpenOptions},
    io,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, Instant},
};

use crate::{
    channel::Hail,
    control,
    control::{Answer, ControlError, Invitation, Listen, Refusal, Request, Start},
    host,
    listener::PeerListener,
    message::Mode,
    net,
    reliable::Limits,
    session::{Role, Session},
    sys,
};

const POLL: Duration = Duration::from_millis(50);
/// How long the server waits for a first command, and stays after the last
/// session.
const LINGER: Duration = Duration::from_secs(1);
const LOCK_TRIES: u32 = 20;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_NUMBER: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

struct Server {
    dir: PathBuf,
    sessions: Mutex<BTreeMap<u32, Arc<Session>>>,
    /// Open while a session has a code that works or a peer.
    listener: Mutex<Option<PeerListener>>,
    limits: Limits,
    activity: Mutex<Activity>,
}

struct Activity {
    commands: usize,
    since: Instant,
}

/// Returns at once if this user's server is already running.
pub fn run() -> Result<(), ServerError> {
    let dir = control::dir()?;
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(control::LOCK))?;
    if !take_lock(&lock) {
        return Ok(());
    }
    sys::catch_termination();
    let socket = dir.join(control::SOCKET);
    let listener = bind_control(&socket)?;
    let server = Arc::new(Server::new(dir));
    serve_commands(&server, &listener);
    drop(fs::remove_file(&socket));
    server.kill_all();

    Ok(())
}

fn take_lock(file: &File) -> bool {
    (0..LOCK_TRIES).any(|attempt| {
        if attempt > 0 {
            thread::sleep(POLL);
        }

        sys::lock(file)
    })
}

fn bind_control(socket: &Path) -> io::Result<UnixListener> {
    match fs::remove_file(socket) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let listener = UnixListener::bind(socket)?;
    listener.set_nonblocking(true)?;

    Ok(listener)
}

/// Accepting is polled, so that a signal, an empty server or a listener
/// that nobody needs any more is noticed.
fn serve_commands(server: &Arc<Server>, listener: &UnixListener) {
    while !sys::terminated() && !server.may_exit() {
        match listener.accept() {
            Ok((stream, _)) => server.start_command(stream),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                server.tidy();
                thread::sleep(POLL);
            }
            Err(err) => {
                eprintln!("wye: control socket: {err}");
                thread::sleep(POLL);
            }
        }
    }
}

fn reply(mut stream: UnixStream, answer: Result<Answer, Refusal>) {
    let answer = answer.unwrap_or_else(Answer::Refused);
    drop(answer.write_to(&mut stream));
}

fn lowest_free<T>(taken: &BTreeMap<u32, T>) -> u32 {
    (FIRST_NUMBER..=u32::MAX)
        .find(|number| !taken.contains_key(number))
        .unwrap_or(FIRST_NUMBER)
}

fn pick(
    sessions: &BTreeMap<u32, Arc<Session>>,
    session: Option<u32>,
) -> Result<Arc<Session>, Refusal> {
    if let Some(number) = session {
        return sessions
            .get(&number)
            .cloned()
            .ok_or(Refusal::NoSuchSession(number));
    }
    let mut all = sessions.values();

    match (all.next(), all.next()) {
        (Some(only), None) => Ok(Arc::clone(only)),
        (None, _) => Err(Refusal::NoSessions),
        (Some(_), Some(_)) => Err(Refusal::SeveralSessions),
    }
}

fn welcome_peer(server: &Weak<Server>, hail: Hail<'_>) {
    if let Some(server) = server.upgrade() {
        let sessions: Vec<_> = server.sessions.lock().unwrap().values().cloned().collect();
        host::welcome(&sessions, hail);
    }
}

/// Hands `stream` to `session` after `answer`, so that it carries attach
/// messages from then on.
fn seat(mut stream: UnixStream, session: &Arc<Session>, role: Role, answer: &Answer) {
    let seated = answer
        .write_to(&mut stream)
        .and_then(|()| stream.try_clone())
        .and_then(|reader| session.seat(reader, stream, role, drop));
    if let Err(err) = seated {
        eprintln!("wye: attaching to session {}: {err}", session.number);
    }
}

impl Server {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            sessions: Mutex::default(),
            listener: Mutex::default(),
            limits: net::limits(),
            activity: Mutex::new(Activity {
                commands: 0,
                since: Instant::now(),
            }),
        }
    }

    fn may_exit(&self) -> bool {
        let activity = self.activity.lock().unwrap();
        let idle = activity.commands == 0 && activity.since.elapsed() >= LINGER;
        drop(activity);

        idle && self.sessions.lock().unwrap().is_empty()
    }

    fn touch(&self) {
        self.activity.lock().unwrap().since = Instant::now();
    }

    fn start_command(self: &Arc<Self>, stream: UnixStream) {
        self.activity.lock().unwrap().commands += 1;
        let server = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("wye-command".into())
            .spawn(move || {
                server.answer(stream);
                server.command_done();
            });
        if let Err(err) = spawned {
            eprintln!("wye: cannot start a thread: {err}");
            self.command_done();
        }
    }

    fn command_done(&self) {
        let mut activity = self.activity.lock().unwrap();
        activity.commands -= 1;
        activity.since = Instant::now();
    }

    fn answer(self: &Arc<Self>, mut stream: UnixStream) {
        if stream.set_nonblocking(false).is_err()
            || stream.set_read_timeout(Some(REQUEST_TIMEOUT)).is_err()
        {
            return;
        }
        let Ok(request) = Request::read_from(&mut stream) else {
            return;
        };
        if stream.set_read_timeout(None).is_err() {
            return;
        }
        match request {
            Request::List => reply(stream, Ok(self.list())),
            Request::Start { start, attach } => self.start(stream, &start, attach),
            Request::Attach { session, mode } => self.attach(stream, session, Role::Terminal(mode)),
            Request::Tap { session } => self.attach(stream, session, Role::Tap),
            Request::Kept { session } => reply(stream, self.kept(session)),
            Request::Detach { session } => reply(stream, self.detach(session)),
            Request::Send { session } => self.send(stream, session),
            Request::Kill { session } => reply(stream, self.kill(session)),
            Request::KillAll => {
                self.kill_all();
                reply(stream, Ok(Answer::Done));
            }
            Request::Invite {
                session,
                mode,
                expire,
                listen,
            } => reply(stream, self.invite(session, mode, expire, listen)),
            Request::Peers { session } => reply(stream, self.peers(session)),
            Request::Kick { session, peer } => reply(stream, self.kick(session, peer)),
            Request::Revoke { session } => {
                reply(
                    stream,
                    self.find(session)
                        .map(|found| Answer::Revoked(found.guests.revoke())),
                );
            }
        }
    }

    fn list(&self) -> Answer {
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();

        Answer::Sessions(sessions.iter().map(|session| session.info()).collect())
    }

    /// The lock on the sessions is held while the program starts, so that no
    /// other program starts with this one's terminal open.
    fn start(self: &Arc<Self>, stream: UnixStream, start: &Start, attach: bool) {
        let mut sessions = self.sessions.lock().unwrap();
        let number = start.number.unwrap_or_else(|| lowest_free(&sessions));
        if sessions.contains_key(&number) {
            drop(sessions);

            return reply(stream, Err(Refusal::NumberTaken(number)));
        }
        let fifo = self.dir.join(number.to_string());
        let session = match Session::start(number, start, &fifo) {
            Ok(session) => Arc::new(session),
            Err(refusal) => {
                drop(sessions);

                return reply(stream, Err(refusal));
            }
        };
        sessions.insert(number, Arc::clone(&session));
        drop(sessions);
        if attach {
            seat(
                stream,
                &session,
                Role::Terminal(Mode::Type),
                &Answer::Started(number),
            );
        } else {
            reply(stream, Ok(Answer::Started(number)));
        }
        let server = Arc::clone(self);
        let forgotten = Arc::clone(&session);
        if let Err(err) = session.run(move || server.forget(&forgotten)) {
            eprintln!("wye: running session {number}: {err}");
        }
    }

    fn attach(&self, stream: UnixStream, session: Option<u32>, role: Role) {
        match self.find(session) {
            Ok(found) => seat(stream, &found, role, &Answer::Done),
            Err(refusal) => reply(stream, Err(refusal)),
        }
    }

    /// Takes the input once the session is found, and answers again once it
    /// was all typed.
    fn send(&self, mut stream: UnixStream, session: Option<u32>) {
        let found = match self.find(session) {
            Ok(found) => found,
            Err(refusal) => return reply(stream, Err(refusal)),
        };
        if Answer::Done.write_to(&mut stream).is_err() {
            return;
        }
        found.type_all(&mut stream);
        reply(stream, Ok(Answer::Done));
    }

    fn kept(&self, session: Option<u32>) -> Result<Answer, Refusal> {
        Ok(Answer::Kept(self.find(session)?.kept()))
    }

    fn detach(&self, session: Option<u32>) -> Result<Answer, Refusal> {
        self.find(session)?.detach();

        Ok(Answer::Done)
    }

    fn kill(&self, session: Option<u32>) -> Result<Answer, Refusal> {
        self.find(session)?.kill();

        Ok(Answer::Done)
    }

    /// The code is made while the listener is held, so that tidying up
    /// cannot close it in between.
    fn invite(
        self: &Arc<Self>,
        session: Option<u32>,
        mode: Mode,
        expire: Option<Duration>,
        listen: Listen,
    ) -> Result<Answer, Refusal> {
        let found = self.find(session)?;
        let mut listener = self.listener.lock().unwrap();
        let port = self.listen(&mut listener, listen)?;
        let code = found.guests.invite(mode, expire);
        drop(listener);

        Ok(Answer::Invited(Invitation { port, code }))
    }

    /// The port that peers reach every session on, opened if need be.
    fn listen(
        self: &Arc<Self>,
        listener: &mut Option<PeerListener>,
        listen: Listen,
    ) -> Result<u16, Refusal> {
        if let Some(open) = listener {
            if !listen.accepts(open.addr) {
                return Err(Refusal::AlreadyListens(open.addr));
            }

            return Ok(open.addr.port());
        }
        let server = Arc::downgrade(self);
        let admit = Box::new(move |hail: Hail<'_>| welcome_peer(&server, hail));
        let opened = PeerListener::open(listen, self.limits, admit)
            .map_err(|err| Refusal::CannotListen(err.raw_os_error().unwrap_or(libc::EINVAL)))?;
        let port = opened.addr.port();
        *listener = Some(opened);

        Ok(port)
    }

    fn peers(&self, session: Option<u32>) -> Result<Answer, Refusal> {
        Ok(Answer::Peers(self.find(session)?.guests.peers()))
    }

    fn kick(&self, session: Option<u32>, peer: u32) -> Result<Answer, Refusal> {
        if !host::kick(&*self.find(session)?, peer) {
            return Err(Refusal::NoSuchPeer(peer));
        }

        Ok(Answer::Done)
    }

    /// Closes the listener once no session has a code that works or a peer.
    fn tidy(&self) {
        let mut listener = self.listener.lock().unwrap();
        if listener.is_none() {
            return;
        }
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        let needing = sessions
            .iter()
            .filter(|session| session.guests.tidy())
            .count();
        if needing == 0
            && let Some(closed) = listener.take()
        {
            closed.close();
        }
    }

    fn kill_all(&self) {
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for session in sessions {
            session.kill();
        }
    }

    fn forget(&self, session: &Arc<Session>) {
        let mut sessions = self.sessions.lock().unwrap();
        if sessions
            .get(&session.number)
            .is_some_and(|held| Arc::ptr_eq(held, session))
        {
            sessions.remove(&session.number);
        }
        drop(sessions);
        self.touch();
    }

    /// The session given by number, or else the only one.
    fn find(&self, session: Option<u32>) -> Result<Arc<Session>, Refusal> {
        let sessions = self.sessions.lock().unwrap();
        let found = pick(&sessions, session);
        drop(sessions);

        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lowest_free_number_is_chosen() {
        let taken = |numbers: &[u32]| numbers.iter().map(|number| (*number, ())).collect();
        assert_eq!(lowest_free(&taken(&[])), 1);
        assert_eq!(lowest_free(&taken(&[1, 2, 4])), 3);
        assert_eq!(lowest_free(&taken(&[2, 7])), 1);
    }
}
