use std::{
    env,
    fs::OpenOptions,
    io,
    io::Read,
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::{
    control,
    control::{
        Answer, ControlError, Invitation, Listen, PeerInfo, Refusal, Request, SessionInfo, Start,
    },
    frame::FrameError,
    message::Mode,
    sys,
};

/// Holds the session number in the environment of the program it runs.
pub const SESSION_VAR: &str = "WYE";
pub const SERVER_ARG: &str = "__server";

const SERVER_START_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_START_POLL: Duration = Duration::from_millis(20);
const BINARY_NAME: &str = "wye";

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Control(#[from] ControlError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Refused(#[from] Refusal),
    #[error("the wye server did not start; its log is {}", .0.display())]
    ServerDidNotStart(PathBuf),
    #[error("the wye server went away before answering")]
    NoAnswer,
    #[error("the wye server gave an answer that does not fit the question")]
    UnexpectedAnswer,
}

/// The two ends of an attached session. The serving end speaks first, with
/// [`crate::message::Message::Hello`].
pub struct Ends {
    pub reader: UnixStream,
    pub writer: UnixStream,
}

/// The session this program runs in, if any.
#[must_use]
pub fn current() -> Option<u32> {
    env::var(SESSION_VAR).ok()?.parse().ok()
}

pub fn list() -> Result<Vec<SessionInfo>, ClientError> {
    match ask(&Request::List) {
        Ok((Answer::Sessions(sessions), _)) => Ok(sessions),
        Ok((answer, _)) => Err(unexpected(answer)),
        Err(ClientError::Refused(Refusal::NoSessions)) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

/// Starts a session and returns its number.
pub fn start(start: &Start) -> Result<u32, ClientError> {
    let request = Request::Start {
        start: start.clone(),
        attach: false,
    };

    match ask(&request)? {
        (Answer::Started(number), _) => Ok(number),
        (answer, _) => Err(unexpected(answer)),
    }
}

/// Starts a session and attaches to it before its program can end.
pub fn start_attached(start: &Start) -> Result<(u32, Ends), ClientError> {
    let request = Request::Start {
        start: start.clone(),
        attach: true,
    };

    match ask(&request)? {
        (Answer::Started(number), stream) => Ok((number, ends(stream)?)),
        (answer, _) => Err(unexpected(answer)),
    }
}

/// `None` is the current session, or else the only one, here and below.
pub fn attach(session: Option<u32>, mode: Mode) -> Result<Ends, ClientError> {
    let session = session.or_else(current);
    let stream = ask_done(&Request::Attach { session, mode })?;

    ends(stream)
}

/// Like [`attach`] to watch, but not counted as a terminal and not detached.
pub fn tap(session: Option<u32>) -> Result<Ends, ClientError> {
    let session = session.or_else(current);

    ends(ask_done(&Request::Tap { session })?)
}

/// The output the session keeps.
pub fn kept(session: Option<u32>) -> Result<Vec<u8>, ClientError> {
    let session = session.or_else(current);

    match ask(&Request::Kept { session })? {
        (Answer::Kept(bytes), _) => Ok(bytes),
        (answer, _) => Err(unexpected(answer)),
    }
}

pub fn detach(session: Option<u32>) -> Result<(), ClientError> {
    let session = session.or_else(current);
    ask_done(&Request::Detach { session })?;

    Ok(())
}

/// Types everything `input` gives into the session, until it ends.
pub fn send(session: Option<u32>, input: &mut impl Read) -> Result<(), ClientError> {
    let session = session.or_else(current);
    let mut stream = ask_done(&Request::Send { session })?;
    io::copy(input, &mut stream)?;
    stream.shutdown(Shutdown::Write)?;

    expect_done(Answer::read_from(&mut stream)?)
}

/// Ends the session and returns once it is gone.
pub fn kill(session: Option<u32>) -> Result<(), ClientError> {
    let session = session.or_else(current);
    ask_done(&Request::Kill { session })?;

    Ok(())
}

/// A code for one peer of the session, which works once and, unless
/// `expire` is `None`, for that long. The server listens for peers as
/// `listen` asks, and fails if it listens elsewhere already.
pub fn invite(
    session: Option<u32>,
    mode: Mode,
    expire: Option<Duration>,
    listen: Listen,
) -> Result<Invitation, ClientError> {
    let session = session.or_else(current);
    let request = Request::Invite {
        session,
        mode,
        expire,
        listen,
    };

    match ask(&request)? {
        (Answer::Invited(invitation), _) => Ok(invitation),
        (answer, _) => Err(unexpected(answer)),
    }
}

pub fn peers(session: Option<u32>) -> Result<Vec<PeerInfo>, ClientError> {
    let session = session.or_else(current);

    match ask(&Request::Peers { session })? {
        (Answer::Peers(peers), _) => Ok(peers),
        (answer, _) => Err(unexpected(answer)),
    }
}

/// Disconnects a peer for good.
pub fn kick(session: Option<u32>, peer: u32) -> Result<(), ClientError> {
    let session = session.or_else(current);
    ask_done(&Request::Kick { session, peer })?;

    Ok(())
}

/// Makes the unused codes of the session stop working, and says how many
/// there were.
pub fn revoke(session: Option<u32>) -> Result<u32, ClientError> {
    let session = session.or_else(current);

    match ask(&Request::Revoke { session })? {
        (Answer::Revoked(count), _) => Ok(count),
        (answer, _) => Err(unexpected(answer)),
    }
}

/// Ends every session. The server then exits.
pub fn kill_all() -> Result<(), ClientError> {
    match ask_done(&Request::KillAll) {
        Err(ClientError::Refused(Refusal::NoSessions)) => Ok(()),
        result => result.map(drop),
    }
}

fn ends(stream: UnixStream) -> Result<Ends, ClientError> {
    Ok(Ends {
        reader: stream.try_clone()?,
        writer: stream,
    })
}

fn unexpected(answer: Answer) -> ClientError {
    match answer {
        Answer::Refused(refusal) => refusal.into(),
        _ => ClientError::UnexpectedAnswer,
    }
}

fn expect_done(answer: Answer) -> Result<(), ClientError> {
    match answer {
        Answer::Done => Ok(()),
        other => Err(unexpected(other)),
    }
}

fn ask_done(request: &Request) -> Result<UnixStream, ClientError> {
    let (answer, stream) = ask(request)?;
    expect_done(answer)?;

    Ok(stream)
}

/// The answer, and the stream for whatever follows it. A server that exits
/// as idle can close a connection it never took up, so that is tried again.
fn ask(request: &Request) -> Result<(Answer, UnixStream), ClientError> {
    let dir = control::dir()?;

    match ask_once(&dir, request) {
        Err(ClientError::NoAnswer) => ask_once(&dir, request),
        result => result,
    }
}

fn ask_once(dir: &Path, request: &Request) -> Result<(Answer, UnixStream), ClientError> {
    let starts_server = matches!(request, Request::Start { .. });
    let Some(mut stream) = connect(dir, starts_server)? else {
        return Err(without_server(request).into());
    };
    request.write_to(&mut stream).map_err(hang_up)?;
    let answer = Answer::read_from(&mut stream).map_err(|err| match err {
        ControlError::Frame(FrameError::Io(io_err)) => hang_up(io_err),
        other => other.into(),
    })?;

    Ok((answer, stream))
}

fn hang_up(err: io::Error) -> ClientError {
    match err.kind() {
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionReset => ClientError::NoAnswer,
        _ => ClientError::Io(err),
    }
}

/// What a server without sessions would have answered.
const fn without_server(request: &Request) -> Refusal {
    match request {
        Request::Attach {
            session: Some(number),
            ..
        }
        | Request::Tap {
            session: Some(number),
        }
        | Request::Kept {
            session: Some(number),
        }
        | Request::Detach {
            session: Some(number),
        }
        | Request::Send {
            session: Some(number),
        }
        | Request::Kill {
            session: Some(number),
        }
        | Request::Invite {
            session: Some(number),
            ..
        }
        | Request::Peers {
            session: Some(number),
        }
        | Request::Kick {
            session: Some(number),
            ..
        }
        | Request::Revoke {
            session: Some(number),
        } => Refusal::NoSuchSession(*number),
        _ => Refusal::NoSessions,
    }
}

fn connect(dir: &Path, starts_server: bool) -> Result<Option<UnixStream>, ClientError> {
    let socket = dir.join(control::SOCKET);
    if let Ok(stream) = UnixStream::connect(&socket) {
        return Ok(Some(stream));
    }
    if !starts_server {
        return Ok(None);
    }
    let mut server = start_server(dir)?;

    wait_for_server(&mut server, &socket, &dir.join(control::LOG)).map(Some)
}

/// This program if it is wye, or else the wye on the path.
fn server_program() -> PathBuf {
    env::current_exe()
        .ok()
        .filter(|exe| exe.file_name().is_some_and(|name| name == BINARY_NAME))
        .unwrap_or_else(|| PathBuf::from(BINARY_NAME))
}

fn start_server(dir: &Path) -> Result<Child, ClientError> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(control::LOG))?;
    let mut command = Command::new(server_program());
    command
        .arg(SERVER_ARG)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);

    Ok(sys::start_detached(&mut command)?)
}

/// A server that exits at once without failing found another one running,
/// whose socket is then waited for instead.
fn wait_for_server(
    server: &mut Child,
    socket: &Path,
    log: &Path,
) -> Result<UnixStream, ClientError> {
    let deadline = Instant::now() + SERVER_START_TIMEOUT;
    loop {
        if let Ok(stream) = UnixStream::connect(socket) {
            return Ok(stream);
        }
        let has_failed = server.try_wait()?.is_some_and(|status| !status.success());
        if has_failed || Instant::now() >= deadline {
            return Err(ClientError::ServerDidNotStart(log.to_path_buf()));
        }
        thread::sleep(SERVER_START_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_server_there_are_no_sessions() {
        assert_eq!(
            without_server(&Request::Kill { session: Some(4) }),
            Refusal::NoSuchSession(4)
        );
        assert_eq!(
            without_server(&Request::Send { session: None }),
            Refusal::NoSessions
        );
        assert_eq!(without_server(&Request::List), Refusal::NoSessions);
    }
}
