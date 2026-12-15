use std::{
    env,
    ffi::OsString,
    fs, io,
    io::{Read, Write},
    iter,
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::{DirBuilderExt as _, MetadataExt as _},
    },
    path::{Path, PathBuf},
    time::Duration,
};

use crate::{
    code::Code,
    frame,
    frame::{Decoder, Encoder, FrameError},
    message::{Mode, Size},
    sys,
};

pub const SOCKET: &str = "sock";
pub const LOG: &str = "log";
pub const LOCK: &str = "lock";

const PRIVATE_MODE: u32 = 0o700;
const PERMISSION_BITS: u32 = 0o777;

const LIST: u8 = b'l';
const START: u8 = b'n';
const ATTACH: u8 = b'a';
const TAP: u8 = b't';
const KEPT: u8 = b'k';
const DETACH: u8 = b'd';
const SEND: u8 = b's';
const KILL: u8 = b'x';
const KILL_ALL: u8 = b'X';
const INVITE: u8 = b'i';
const PEERS: u8 = b'p';
const KICK: u8 = b'K';
const REVOKE: u8 = b'r';

const SESSIONS: u8 = b'L';
const STARTED: u8 = b'N';
const KEPT_OUTPUT: u8 = b'K';
const DONE: u8 = b'.';
const INVITED: u8 = b'I';
const PEER_LIST: u8 = b'P';
const REVOKED: u8 = b'R';
const REFUSED: u8 = b'!';

const NO_SUCH_SESSION: u8 = 1;
const NO_SESSIONS: u8 = 2;
const SEVERAL_SESSIONS: u8 = 3;
const NUMBER_TAKEN: u8 = 4;
const NO_COMMAND: u8 = 5;
const CANNOT_START: u8 = 6;
const NO_SUCH_PEER: u8 = 7;
const ALREADY_LISTENS: u8 = 8;
const CANNOT_LISTEN: u8 = 9;

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("{} must be a directory that only you can open", .0.display())]
    NotPrivate(PathBuf),
    #[error("malformed message on the control socket")]
    Malformed,
}

/// Why the server did not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("there is no session {0}")]
    NoSuchSession(u32),
    #[error("there are no sessions")]
    NoSessions,
    #[error("there are several sessions; give a number, see wye list")]
    SeveralSessions,
    #[error("session {0} exists already")]
    NumberTaken(u32),
    #[error("nothing to run")]
    NoCommand,
    #[error("cannot start {program}: {}", io::Error::from_raw_os_error(*.errno))]
    CannotStart { program: String, errno: i32 },
    #[error("there is no peer {0}; see wye peers")]
    NoSuchPeer(u32),
    #[error("already listening on {0}")]
    AlreadyListens(SocketAddrV4),
    #[error("cannot listen for peers: {}", io::Error::from_raw_os_error(*.0))]
    CannotListen(i32),
}

/// How to start a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    /// The lowest free number unless given.
    pub number: Option<u32>,
    pub command: Vec<OsString>,
    pub dir: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub size: Size,
}

/// One line of `wye list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub number: u32,
    pub command: Vec<OsString>,
    pub dir: PathBuf,
    pub terminals: u32,
    pub peers: u32,
    pub unused_codes: u32,
    pub up: Duration,
}

/// One line of `wye peers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub number: u32,
    pub addr: Ipv4Addr,
    pub mode: Mode,
    pub connected: bool,
    /// Since it connected, or since it went away.
    pub since: Duration,
}

/// Where to listen for peers; `None` leaves the choice to the server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Listen {
    pub ip: Option<Ipv4Addr>,
    pub port: Option<u16>,
}

/// A code for one peer, and the port to reach it on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Invitation {
    pub port: u16,
    pub code: Code,
}

/// A session given by number, or `None` for the only one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    List,
    Start {
        start: Start,
        attach: bool,
    },
    Attach {
        session: Option<u32>,
        mode: Mode,
    },
    Tap {
        session: Option<u32>,
    },
    Kept {
        session: Option<u32>,
    },
    Detach {
        session: Option<u32>,
    },
    /// Raw input follows until the client stops writing.
    Send {
        session: Option<u32>,
    },
    Kill {
        session: Option<u32>,
    },
    KillAll,
    /// `expire` of `None` never expires.
    Invite {
        session: Option<u32>,
        mode: Mode,
        expire: Option<Duration>,
        listen: Listen,
    },
    Peers {
        session: Option<u32>,
    },
    Kick {
        session: Option<u32>,
        peer: u32,
    },
    Revoke {
        session: Option<u32>,
    },
}

/// After `Done` to an attach or tap, and after `Started` to a start that
/// attaches, the stream carries attach messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Sessions(Vec<SessionInfo>),
    Started(u32),
    Kept(Vec<u8>),
    Done,
    Invited(Invitation),
    Peers(Vec<PeerInfo>),
    Revoked(u32),
    Refused(Refusal),
}

impl Listen {
    /// Whether a listener at `addr` is what was asked for. Port 0 asks for
    /// any.
    #[must_use]
    pub fn accepts(self, addr: SocketAddrV4) -> bool {
        self.ip.is_none_or(|ip| ip == *addr.ip())
            && self
                .port
                .is_none_or(|port| port == 0 || port == addr.port())
    }
}

fn non_empty_var(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn chosen_dir() -> PathBuf {
    non_empty_var("WYE_DIR")
        .or_else(|| non_empty_var("XDG_RUNTIME_DIR").map(|runtime| runtime.join("wye")))
        .unwrap_or_else(|| Path::new("/tmp").join(format!("wye-{}", sys::uid())))
}

fn create_private(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(PRIVATE_MODE).create(path) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

fn is_private(metadata: &fs::Metadata) -> bool {
    metadata.is_dir()
        && metadata.uid() == sys::uid()
        && metadata.mode() & PERMISSION_BITS == PRIVATE_MODE
}

/// Where the server's socket, lock, log and named pipes are.
pub fn dir() -> Result<PathBuf, ControlError> {
    let path = chosen_dir();
    create_private(&path)?;
    let metadata = fs::symlink_metadata(&path)?;
    if !is_private(&metadata) {
        return Err(ControlError::NotPrivate(path));
    }

    Ok(path)
}

fn session_field(encoder: Encoder, session: Option<u32>) -> Encoder {
    match session {
        Some(number) => encoder.u8(1).u32(number),
        None => encoder.u8(0),
    }
}

fn take_session(decoder: &mut Decoder<'_>) -> Result<Option<u32>, ControlError> {
    match decoder.u8()? {
        0 => Ok(None),
        1 => Ok(Some(decoder.u32()?)),
        _ => Err(ControlError::Malformed),
    }
}

fn optional_field(encoder: Encoder, value: Option<u64>) -> Encoder {
    match value {
        Some(value) => encoder.u8(1).u64(value),
        None => encoder.u8(0),
    }
}

fn take_optional(decoder: &mut Decoder<'_>) -> Result<Option<u64>, ControlError> {
    match decoder.u8()? {
        0 => Ok(None),
        1 => Ok(Some(decoder.u64()?)),
        _ => Err(ControlError::Malformed),
    }
}

fn take_mode(decoder: &mut Decoder<'_>) -> Result<Mode, ControlError> {
    Mode::from_byte(decoder.u8()?).ok_or(ControlError::Malformed)
}

fn encode_invite(
    session: Option<u32>,
    mode: Mode,
    expire: Option<Duration>,
    listen: Listen,
) -> Vec<u8> {
    let encoder = session_field(Encoder::default(), session).u8(mode.to_byte());
    let encoder = optional_field(encoder, expire.map(|lifetime| lifetime.as_secs()));
    let encoder = optional_field(encoder, listen.ip.map(|ip| u64::from(ip.to_bits())));

    optional_field(encoder, listen.port.map(u64::from)).finish()
}

fn decode_invite(decoder: &mut Decoder<'_>) -> Result<Request, ControlError> {
    let session = take_session(decoder)?;
    let mode = take_mode(decoder)?;
    let expire = take_optional(decoder)?.map(Duration::from_secs);
    let ip = take_optional(decoder)?
        .map(|bits| u32::try_from(bits).map(Ipv4Addr::from_bits))
        .transpose()
        .map_err(|_| ControlError::Malformed)?;
    let port = take_optional(decoder)?
        .map(u16::try_from)
        .transpose()
        .map_err(|_| ControlError::Malformed)?;

    Ok(Request::Invite {
        session,
        mode,
        expire,
        listen: Listen { ip, port },
    })
}

fn decode_kick(decoder: &mut Decoder<'_>) -> Result<Request, ControlError> {
    Ok(Request::Kick {
        session: take_session(decoder)?,
        peer: decoder.u32()?,
    })
}

fn encode_peer_info(encoder: Encoder, info: &PeerInfo) -> Encoder {
    encoder
        .u32(info.number)
        .u32(info.addr.to_bits())
        .u8(info.mode.to_byte())
        .u8(u8::from(info.connected))
        .u64(info.since.as_secs())
}

fn decode_peer_info(decoder: &mut Decoder<'_>) -> Result<PeerInfo, ControlError> {
    Ok(PeerInfo {
        number: decoder.u32()?,
        addr: Ipv4Addr::from_bits(decoder.u32()?),
        mode: take_mode(decoder)?,
        connected: decoder.u8()? != 0,
        since: Duration::from_secs(decoder.u64()?),
    })
}

fn decode_invitation(decoder: &mut Decoder<'_>) -> Result<Invitation, ControlError> {
    let port = u16::try_from(decoder.u32()?).map_err(|_| ControlError::Malformed)?;
    let code = Code::try_from(decoder.bytes()?).map_err(|_| ControlError::Malformed)?;

    Ok(Invitation { port, code })
}

fn words_field(encoder: Encoder, words: &[OsString]) -> Encoder {
    let count = u32::try_from(words.len()).unwrap_or(u32::MAX);

    words.iter().fold(encoder.u32(count), |encoder, word| {
        encoder.bytes(word.as_bytes())
    })
}

fn take_words(decoder: &mut Decoder<'_>) -> Result<Vec<OsString>, FrameError> {
    let count = decoder.u32()? as usize;

    iter::repeat_with(|| take_word(decoder))
        .take(count)
        .collect()
}

fn take_word(decoder: &mut Decoder<'_>) -> Result<OsString, FrameError> {
    Ok(OsString::from_vec(decoder.bytes()?.to_vec()))
}

fn encode_start(start: &Start, attach: bool) -> Vec<u8> {
    let encoder = session_field(Encoder::default(), start.number);
    let encoder = words_field(encoder, &start.command).bytes(start.dir.as_os_str().as_bytes());
    let pairs: Vec<OsString> = start
        .env
        .iter()
        .flat_map(|(name, value)| [name.clone(), value.clone()])
        .collect();

    words_field(encoder, &pairs)
        .u32(u32::from(start.size.cols))
        .u32(u32::from(start.size.rows))
        .u8(u8::from(attach))
        .finish()
}

fn take_dimension(decoder: &mut Decoder<'_>) -> Result<u16, ControlError> {
    u16::try_from(decoder.u32()?).map_err(|_| ControlError::Malformed)
}

fn decode_start(decoder: &mut Decoder<'_>) -> Result<Request, ControlError> {
    let number = take_session(decoder)?;
    let command = take_words(decoder)?;
    let dir = PathBuf::from(take_word(decoder)?);
    let pairs = take_words(decoder)?;
    let env = pairs
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[name, value]| (name.clone(), value.clone()))
        .collect();
    let cols = take_dimension(decoder)?;
    let rows = take_dimension(decoder)?;
    let attach = decoder.u8()? != 0;
    let start = Start {
        number,
        command,
        dir,
        env,
        size: Size { cols, rows },
    };

    Ok(Request::Start { start, attach })
}

fn all_taken<T>(decoder: &Decoder<'_>, decoded: T) -> Result<T, ControlError> {
    if !decoder.is_done() {
        return Err(ControlError::Malformed);
    }

    Ok(decoded)
}

fn encode_session_info(encoder: Encoder, info: &SessionInfo) -> Encoder {
    let encoder = words_field(encoder.u32(info.number), &info.command);

    encoder
        .bytes(info.dir.as_os_str().as_bytes())
        .u32(info.terminals)
        .u32(info.peers)
        .u32(info.unused_codes)
        .u64(info.up.as_secs())
}

fn decode_session_info(decoder: &mut Decoder<'_>) -> Result<SessionInfo, FrameError> {
    Ok(SessionInfo {
        number: decoder.u32()?,
        command: take_words(decoder)?,
        dir: PathBuf::from(take_word(decoder)?),
        terminals: decoder.u32()?,
        peers: decoder.u32()?,
        unused_codes: decoder.u32()?,
        up: Duration::from_secs(decoder.u64()?),
    })
}

fn encode_refusal(refusal: &Refusal) -> Vec<u8> {
    let encoder = Encoder::default();
    let encoder = match refusal {
        Refusal::NoSuchSession(number) => encoder.u8(NO_SUCH_SESSION).u32(*number),
        Refusal::NoSessions => encoder.u8(NO_SESSIONS),
        Refusal::SeveralSessions => encoder.u8(SEVERAL_SESSIONS),
        Refusal::NumberTaken(number) => encoder.u8(NUMBER_TAKEN).u32(*number),
        Refusal::NoCommand => encoder.u8(NO_COMMAND),
        Refusal::CannotStart { program, errno } => encoder
            .u8(CANNOT_START)
            .bytes(program.as_bytes())
            .u32(errno.cast_unsigned()),
        Refusal::NoSuchPeer(number) => encoder.u8(NO_SUCH_PEER).u32(*number),
        Refusal::AlreadyListens(addr) => encoder
            .u8(ALREADY_LISTENS)
            .u32(addr.ip().to_bits())
            .u32(u32::from(addr.port())),
        Refusal::CannotListen(errno) => encoder.u8(CANNOT_LISTEN).u32(errno.cast_unsigned()),
    };

    encoder.finish()
}

fn decode_refusal(decoder: &mut Decoder<'_>) -> Result<Refusal, ControlError> {
    match decoder.u8()? {
        NO_SUCH_SESSION => Ok(Refusal::NoSuchSession(decoder.u32()?)),
        NO_SESSIONS => Ok(Refusal::NoSessions),
        SEVERAL_SESSIONS => Ok(Refusal::SeveralSessions),
        NUMBER_TAKEN => Ok(Refusal::NumberTaken(decoder.u32()?)),
        NO_COMMAND => Ok(Refusal::NoCommand),
        CANNOT_START => Ok(Refusal::CannotStart {
            program: String::from_utf8_lossy(decoder.bytes()?).into_owned(),
            errno: decoder.u32()?.cast_signed(),
        }),
        NO_SUCH_PEER => Ok(Refusal::NoSuchPeer(decoder.u32()?)),
        ALREADY_LISTENS => {
            let ip = Ipv4Addr::from_bits(decoder.u32()?);
            let port = u16::try_from(decoder.u32()?).map_err(|_| ControlError::Malformed)?;

            Ok(Refusal::AlreadyListens(SocketAddrV4::new(ip, port)))
        }
        CANNOT_LISTEN => Ok(Refusal::CannotListen(decoder.u32()?.cast_signed())),
        _ => Err(ControlError::Malformed),
    }
}

impl Request {
    pub fn write_to(&self, stream: &mut impl Write) -> io::Result<()> {
        let with_session = |session| session_field(Encoder::default(), session).finish();
        let (kind, body) = match self {
            Self::List => (LIST, Vec::new()),
            Self::Start { start, attach } => (START, encode_start(start, *attach)),
            Self::Attach { session, mode } => (
                ATTACH,
                session_field(Encoder::default(), *session)
                    .u8(mode.to_byte())
                    .finish(),
            ),
            Self::Tap { session } => (TAP, with_session(*session)),
            Self::Kept { session } => (KEPT, with_session(*session)),
            Self::Detach { session } => (DETACH, with_session(*session)),
            Self::Send { session } => (SEND, with_session(*session)),
            Self::Kill { session } => (KILL, with_session(*session)),
            Self::KillAll => (KILL_ALL, Vec::new()),
            Self::Invite {
                session,
                mode,
                expire,
                listen,
            } => (INVITE, encode_invite(*session, *mode, *expire, *listen)),
            Self::Peers { session } => (PEERS, with_session(*session)),
            Self::Kick { session, peer } => (
                KICK,
                session_field(Encoder::default(), *session)
                    .u32(*peer)
                    .finish(),
            ),
            Self::Revoke { session } => (REVOKE, with_session(*session)),
        };

        frame::write(stream, kind, &body)
    }

    pub fn read_from(stream: &mut impl Read) -> Result<Self, ControlError> {
        let (kind, body) = frame::read(stream)?;
        let mut decoder = Decoder::new(&body);
        let request = match kind {
            LIST => Self::List,
            START => decode_start(&mut decoder)?,
            ATTACH => Self::Attach {
                session: take_session(&mut decoder)?,
                mode: take_mode(&mut decoder)?,
            },
            TAP => Self::Tap {
                session: take_session(&mut decoder)?,
            },
            KEPT => Self::Kept {
                session: take_session(&mut decoder)?,
            },
            DETACH => Self::Detach {
                session: take_session(&mut decoder)?,
            },
            SEND => Self::Send {
                session: take_session(&mut decoder)?,
            },
            KILL => Self::Kill {
                session: take_session(&mut decoder)?,
            },
            KILL_ALL => Self::KillAll,
            INVITE => decode_invite(&mut decoder)?,
            PEERS => Self::Peers {
                session: take_session(&mut decoder)?,
            },
            KICK => decode_kick(&mut decoder)?,
            REVOKE => Self::Revoke {
                session: take_session(&mut decoder)?,
            },
            _ => return Err(ControlError::Malformed),
        };

        all_taken(&decoder, request)
    }
}

impl Answer {
    pub fn write_to(&self, stream: &mut impl Write) -> io::Result<()> {
        let (kind, body) = match self {
            Self::Sessions(sessions) => {
                let count = u32::try_from(sessions.len()).unwrap_or(u32::MAX);
                let encoder = sessions
                    .iter()
                    .fold(Encoder::default().u32(count), encode_session_info);

                (SESSIONS, encoder.finish())
            }
            Self::Started(number) => (STARTED, Encoder::default().u32(*number).finish()),
            Self::Kept(bytes) => (KEPT_OUTPUT, bytes.clone()),
            Self::Done => (DONE, Vec::new()),
            Self::Invited(invitation) => (
                INVITED,
                Encoder::default()
                    .u32(u32::from(invitation.port))
                    .bytes(&invitation.code)
                    .finish(),
            ),
            Self::Peers(peers) => {
                let count = u32::try_from(peers.len()).unwrap_or(u32::MAX);
                let encoder = peers
                    .iter()
                    .fold(Encoder::default().u32(count), encode_peer_info);

                (PEER_LIST, encoder.finish())
            }
            Self::Revoked(count) => (REVOKED, Encoder::default().u32(*count).finish()),
            Self::Refused(refusal) => (REFUSED, encode_refusal(refusal)),
        };

        frame::write(stream, kind, &body)
    }

    pub fn read_from(stream: &mut impl Read) -> Result<Self, ControlError> {
        let (kind, body) = frame::read(stream)?;
        let mut decoder = Decoder::new(&body);
        let answer = match kind {
            SESSIONS => {
                let count = decoder.u32()? as usize;
                let sessions = iter::repeat_with(|| decode_session_info(&mut decoder))
                    .take(count)
                    .collect::<Result<_, _>>()?;

                Self::Sessions(sessions)
            }
            STARTED => Self::Started(decoder.u32()?),
            KEPT_OUTPUT => return Ok(Self::Kept(body)),
            DONE => Self::Done,
            INVITED => Self::Invited(decode_invitation(&mut decoder)?),
            PEER_LIST => {
                let count = decoder.u32()? as usize;
                let peers = iter::repeat_with(|| decode_peer_info(&mut decoder))
                    .take(count)
                    .collect::<Result<_, _>>()?;

                Self::Peers(peers)
            }
            REVOKED => Self::Revoked(decoder.u32()?),
            REFUSED => Self::Refused(decode_refusal(&mut decoder)?),
            _ => return Err(ControlError::Malformed),
        };

        all_taken(&decoder, answer)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::code::CODE_LEN;

    fn request_round_trip(request: &Request) -> Request {
        let mut stream = Vec::new();
        request.write_to(&mut stream).unwrap();

        Request::read_from(&mut Cursor::new(stream)).unwrap()
    }

    fn answer_round_trip(answer: &Answer) -> Answer {
        let mut stream = Vec::new();
        answer.write_to(&mut stream).unwrap();

        Answer::read_from(&mut Cursor::new(stream)).unwrap()
    }

    #[test]
    fn every_request_round_trips() {
        let start = Start {
            number: Some(4),
            command: vec![OsString::from("ls"), OsString::from_vec(vec![0xff])],
            dir: PathBuf::from("/home/me"),
            env: vec![(OsString::from("A"), OsString::from("b=c"))],
            size: Size { cols: 80, rows: 24 },
        };
        let requests = [
            Request::List,
            Request::Start {
                start,
                attach: true,
            },
            Request::Attach {
                session: None,
                mode: Mode::Watch,
            },
            Request::Tap { session: Some(2) },
            Request::Kept { session: None },
            Request::Detach { session: Some(0) },
            Request::Send { session: Some(9) },
            Request::Kill { session: None },
            Request::KillAll,
            Request::Invite {
                session: Some(2),
                mode: Mode::Watch,
                expire: Some(Duration::from_mins(10)),
                listen: Listen {
                    ip: Some(Ipv4Addr::LOCALHOST),
                    port: Some(50_100),
                },
            },
            Request::Invite {
                session: None,
                mode: Mode::Type,
                expire: None,
                listen: Listen::default(),
            },
            Request::Peers { session: None },
            Request::Kick {
                session: Some(1),
                peer: 3,
            },
            Request::Revoke { session: Some(4) },
        ];
        for request in &requests {
            assert_eq!(&request_round_trip(request), request);
        }
    }

    #[test]
    fn every_answer_round_trips() {
        let info = SessionInfo {
            number: 1,
            command: vec![OsString::from("sh")],
            dir: PathBuf::from("/"),
            terminals: 2,
            peers: 0,
            unused_codes: 0,
            up: Duration::from_secs(61),
        };
        let answers = [
            Answer::Sessions(vec![info.clone(), info]),
            Answer::Sessions(Vec::new()),
            Answer::Started(3),
            Answer::Kept(b"output".to_vec()),
            Answer::Done,
            Answer::Refused(Refusal::NoSuchSession(5)),
            Answer::Refused(Refusal::SeveralSessions),
            Answer::Refused(Refusal::CannotStart {
                program: "nope".to_owned(),
                errno: libc::ENOENT,
            }),
            Answer::Refused(Refusal::NoSuchPeer(2)),
            Answer::Refused(Refusal::AlreadyListens(SocketAddrV4::new(
                Ipv4Addr::UNSPECIFIED,
                50_001,
            ))),
            Answer::Refused(Refusal::CannotListen(libc::EADDRINUSE)),
            Answer::Invited(Invitation {
                port: 50_002,
                code: [7; CODE_LEN],
            }),
            Answer::Peers(vec![PeerInfo {
                number: 1,
                addr: Ipv4Addr::new(10, 0, 0, 2),
                mode: Mode::Watch,
                connected: false,
                since: Duration::from_secs(5),
            }]),
            Answer::Revoked(2),
        ];
        for answer in &answers {
            assert_eq!(&answer_round_trip(answer), answer);
        }
    }

    #[test]
    fn a_listener_matches_what_was_asked() {
        let addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 50_123);
        let listen = |ip, port| Listen { ip, port };
        assert!(listen(None, None).accepts(addr));
        assert!(listen(None, Some(0)).accepts(addr));
        assert!(listen(None, Some(50_123)).accepts(addr));
        assert!(!listen(None, Some(1)).accepts(addr));
        assert!(!listen(Some(Ipv4Addr::LOCALHOST), None).accepts(addr));
    }

    #[test]
    fn trailing_bytes_are_malformed() {
        let mut stream = Vec::new();
        frame::write(&mut stream, LIST, b"x").unwrap();
        assert!(matches!(
            Request::read_from(&mut Cursor::new(stream)),
            Err(ControlError::Malformed)
        ));
    }

    #[test]
    fn refusals_read_as_sentences() {
        let refusal = Refusal::CannotStart {
            program: "nope".to_owned(),
            errno: libc::ENOENT,
        };
        assert!(refusal.to_string().starts_with("cannot start nope: "));
        assert_eq!(
            Refusal::NoSuchSession(3).to_string(),
            "there is no session 3"
        );
    }

    #[test]
    fn only_a_private_directory_of_ours_is_accepted() {
        let base = env::temp_dir().join(format!("wye-control-test-{}", std::process::id()));
        let path = base.join("ctl");
        fs::create_dir_all(&base).unwrap();
        create_private(&path).unwrap();
        create_private(&path).unwrap();
        assert!(is_private(&fs::symlink_metadata(&path).unwrap()));
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o750)).unwrap();
        assert!(!is_private(&fs::symlink_metadata(&path).unwrap()));
        let link = base.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(!is_private(&fs::symlink_metadata(&link).unwrap()));
        fs::remove_dir_all(&base).unwrap();
    }
}
