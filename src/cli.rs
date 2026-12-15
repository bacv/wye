use std::{
    env,
    ffi::OsString,
    io,
    io::{IsTerminal as _, Write as _},
    net::Shutdown,
    os::{fd::AsFd as _, unix::net::UnixStream},
    process::ExitCode,
    thread,
    time::Duration,
};

use crate::{
    args::{Args, ArgsError, Flag},
    client,
    client::{ClientError, Ends},
    code,
    code::CodeError,
    control::{Listen, PeerInfo, SessionInfo, Start},
    message::{Message, Mode, Size},
    reconnect,
    reconnect::{Dial, ReconnectError, Remote, Via},
    server, sys,
    terminal::{self, End, TerminalError},
    transport::Transport,
};

const USAGE: &str = "\
Run programs in terminal sessions that keep running, and that the keyboard,
scripts, other programs and invited peers can all type into.

Usage: wye [COMMAND] [ARGS]

  new     n   [-d] [-s SESSION] [PROGRAM [ARGS]]
              start the shell or PROGRAM in a new session and attach to it
  attach  a   [SESSION | HOST:PORT:CODE | --via COMMAND]
              show a session in this terminal
  detach  d   [SESSION]  take a session off all its terminals and peers
  send    s   [SESSION]  type standard input into a session
  tap     t   [SESSION] [-n]  print what a session shows
  list    ls  print all sessions
  invite  i   [SESSION] [--watch] [--expire MINUTES] [-p PORT] [-b ADDRESS]
              print PORT:CODE, which lets one peer attach
  peers   p   [SESSION]  print the peers of a session
  kick    k   PEER [SESSION]  disconnect a peer for good
  revoke  r   [SESSION]  make the unused codes of a session stop working
  serve       [SESSION] [--watch]  speak for a session on standard input
              and output, for wye attach --via
  kill        [SESSION] | --all  end a session, or all of them

  --help  -h  print this
  --version   print the version

wye alone, or with flags only, is wye new. SESSION is a number; without it
commands use the session they run in, or else the only one.
Writing to the named pipe SESSION in $WYE_DIR, $XDG_RUNTIME_DIR/wye or
/tmp/wye-UID types into that session, like wye send.
A peer attaches on another machine with HOST:PORT:CODE, HOST being the
address of this one. A code works once and for 10 minutes unless --expire
says otherwise; 0 never expires. With --watch the peer cannot type.
";

/// Every command by its name and its short form, if it has one.
const COMMANDS: &[(&str, Option<&str>)] = &[
    ("new", Some("n")),
    ("attach", Some("a")),
    ("detach", Some("d")),
    ("send", Some("s")),
    ("tap", Some("t")),
    ("list", Some("ls")),
    ("invite", Some("i")),
    ("peers", Some("p")),
    ("kick", Some("k")),
    ("revoke", Some("r")),
    ("serve", None),
    ("kill", None),
];

const NEW_FLAGS: &[Flag] = &[
    Flag::switch(&["-d", "--detached"]),
    Flag::with_value(&["-s", "--session"]),
];
const TAP_FLAGS: &[Flag] = &[Flag::switch(&["-n", "--kept"])];
const KILL_FLAGS: &[Flag] = &[Flag::switch(&["--all"])];
const ATTACH_FLAGS: &[Flag] = &[Flag::with_value(&["--via"])];
const INVITE_FLAGS: &[Flag] = &[
    Flag::switch(&["--watch"]),
    Flag::with_value(&["--expire"]),
    Flag::with_value(&["-p", "--port"]),
    Flag::with_value(&["-b", "--bind"]),
];
const SERVE_FLAGS: &[Flag] = &[Flag::switch(&["--watch"])];

const FALLBACK_SHELL: &str = "/bin/sh";
const FALLBACK_SIZE: Size = Size { cols: 80, rows: 24 };
const SESSION_NUMBER: &str = "a session number";
const PEER_NUMBER: &str = "a peer number";
const DEFAULT_CODE_LIFETIME: Duration = Duration::from_mins(10);
const FAILURE_EXIT: u8 = 1;
const USAGE_EXIT: u8 = 2;
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error(transparent)]
    Args(#[from] ArgsError),
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error(transparent)]
    Terminal(#[from] TerminalError),
    #[error(transparent)]
    Reconnect(#[from] ReconnectError),
    #[error(transparent)]
    Code(#[from] CodeError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("unknown command {0:?}; see wye --help")]
    UnknownCommand(String),
    #[error("already in session {0}")]
    InsideSession(u32),
    #[error("lost the connection to session {0}")]
    ConnectionLost(u32),
    #[error("kick needs the number of a peer; see wye peers")]
    MissingPeer,
}

#[derive(Debug, PartialEq, Eq)]
enum Request<'a> {
    Help,
    Version,
    Server,
    Command {
        name: &'static str,
        args: &'a [OsString],
    },
}

impl CliError {
    const fn exit_code(&self) -> u8 {
        match self {
            Self::UnknownCommand(_) | Self::Args(_) | Self::MissingPeer => USAGE_EXIT,
            _ => FAILURE_EXIT,
        }
    }
}

fn command_name(word: &str) -> Option<&'static str> {
    COMMANDS
        .iter()
        .find(|(name, short)| *name == word || *short == Some(word))
        .map(|(name, _)| *name)
}

fn parse(words: &[OsString]) -> Result<Request<'_>, CliError> {
    let new = Request::Command {
        name: "new",
        args: words,
    };
    let Some((first, args)) = words.split_first() else {
        return Ok(new);
    };
    let word = first.to_string_lossy();

    match &*word {
        "-h" | "--help" | "help" => Ok(Request::Help),
        "-V" | "--version" => Ok(Request::Version),
        client::SERVER_ARG => Ok(Request::Server),
        flag if flag.starts_with('-') => Ok(new),
        _ => command_name(&word)
            .map(|name| Request::Command { name, args })
            .ok_or_else(|| CliError::UnknownCommand(word.into_owned())),
    }
}

fn run_command(name: &str, args: &[OsString]) -> Result<(), CliError> {
    match name {
        "new" => new(args),
        "attach" => attach(args),
        "detach" => detach(args),
        "send" => send(args),
        "tap" => tap(args),
        "list" => list(args),
        "invite" => invite(args),
        "peers" => peers(args),
        "kick" => kick(args),
        "revoke" => revoke(args),
        "serve" => serve(args),
        "kill" => kill(args),
        _ => Err(CliError::UnknownCommand(name.to_owned())),
    }
}

/// The optional session number of a command that acts on one session.
fn session_arg(args: &[OsString], flags: &[Flag]) -> Result<(Option<u32>, Args), CliError> {
    let args = Args::parse(args, flags, 1)?;

    Ok((args.first(SESSION_NUMBER)?, args))
}

fn mode(args: &Args) -> Mode {
    if args.has("--watch") {
        Mode::Watch
    } else {
        Mode::Type
    }
}

fn refuse_inside_session() -> Result<(), CliError> {
    client::current().map_or(Ok(()), |number| Err(CliError::InsideSession(number)))
}

fn new(args: &[OsString]) -> Result<(), CliError> {
    refuse_inside_session()?;
    let args = Args::parse_command(args, NEW_FLAGS)?;
    let mut command = args.positional.clone();
    if command.is_empty() {
        command.push(env::var_os("SHELL").unwrap_or_else(|| FALLBACK_SHELL.into()));
    }
    let start = Start {
        number: args.value("-s", SESSION_NUMBER)?,
        command,
        dir: env::current_dir()?,
        env: env::vars_os().collect(),
        size: sys::terminal_size(io::stdin().as_fd()).unwrap_or(FALLBACK_SIZE),
    };
    if args.has("-d") {
        println!("{}", client::start(&start)?);

        return Ok(());
    }
    if !io::stdin().is_terminal() {
        return Err(TerminalError::NotATerminal.into());
    }
    let (_, ends) = client::start_attached(&start)?;

    show_local(ends)
}

/// A session of this server by number, one of another machine by
/// `host:port:code`, or the one a command speaks for.
fn attach(args: &[OsString]) -> Result<(), CliError> {
    refuse_inside_session()?;
    let args = Args::parse(args, ATTACH_FLAGS, 1)?;
    if let Some(command) = args.raw("--via") {
        if !args.positional.is_empty() {
            return Err(ArgsError::TooManyArguments.into());
        }

        return show_reconnecting(&mut Via::new(command.clone()));
    }
    let given = args.positional.first().map(|word| word.to_string_lossy());
    if let Some(target) = given.filter(|word| word.contains(':')) {
        return show_reconnecting(&mut Remote::new(code::parse_target(&target)?));
    }

    show_local(client::attach(args.first(SESSION_NUMBER)?, Mode::Type)?)
}

fn show_local(ends: Ends) -> Result<(), CliError> {
    sys::catch_hang_up();
    let mut transport = Transport::local(ends)?;
    let hello = terminal::greet(&mut transport.reader)?;
    let end = terminal::show(hello.mode, transport)?;

    report(hello.session, end)
}

/// The terminal is checked first, so that no code is used up in vain.
fn show_reconnecting(dial: &mut impl Dial) -> Result<(), CliError> {
    if !io::stdin().is_terminal() {
        return Err(TerminalError::NotATerminal.into());
    }
    sys::catch_hang_up();
    let (hello, end) = reconnect::show(dial)?;

    report(hello.session, end)
}

fn report(session: u32, end: End) -> Result<(), CliError> {
    match end {
        End::SessionEnded => eprintln!("[session {session} ended]"),
        End::Detached => eprintln!("[detached from session {session}]"),
        End::Kicked => eprintln!("[kicked from session {session}]"),
        End::Left => {}
        End::ConnectionLost => return Err(CliError::ConnectionLost(session)),
    }

    Ok(())
}

fn detach(args: &[OsString]) -> Result<(), CliError> {
    let (session, _) = session_arg(args, &[])?;

    Ok(client::detach(session)?)
}

fn send(args: &[OsString]) -> Result<(), CliError> {
    let (session, _) = session_arg(args, &[])?;

    Ok(client::send(session, &mut io::stdin())?)
}

fn tap(args: &[OsString]) -> Result<(), CliError> {
    let (session, args) = session_arg(args, TAP_FLAGS)?;
    let mut stdout = io::stdout().lock();
    if args.has("-n") {
        stdout.write_all(&client::kept(session)?)?;

        return Ok(stdout.flush()?);
    }
    let mut ends = client::tap(session)?;
    loop {
        match Message::read_from(&mut ends.reader) {
            Ok(Message::Output(bytes)) => {
                stdout.write_all(&bytes)?;
                stdout.flush()?;
            }
            Ok(Message::Ended) | Err(_) => return Ok(()),
            Ok(_) => {}
        }
    }
}

fn list(args: &[OsString]) -> Result<(), CliError> {
    Args::parse(args, &[], 0)?;
    for session in client::list()? {
        println!("{}", session_line(&session));
    }

    Ok(())
}

fn invite(args: &[OsString]) -> Result<(), CliError> {
    let (session, args) = session_arg(args, INVITE_FLAGS)?;
    let listen = Listen {
        ip: args.value("-b", "an IPv4 address")?,
        port: args.value("-p", "a port number")?,
    };
    let invitation = client::invite(session, mode(&args), code_lifetime(&args)?, listen)?;
    println!("{}:{}", invitation.port, code::encode(&invitation.code));

    Ok(())
}

/// Minutes as u32 keep `Instant::now() + lifetime` far from overflowing.
fn code_lifetime(args: &Args) -> Result<Option<Duration>, ArgsError> {
    let minutes = args.value::<u32>("--expire", "a number of minutes")?;

    Ok(match minutes {
        None => Some(DEFAULT_CODE_LIFETIME),
        Some(0) => None,
        Some(minutes) => Some(Duration::from_mins(u64::from(minutes))),
    })
}

fn peers(args: &[OsString]) -> Result<(), CliError> {
    let (session, _) = session_arg(args, &[])?;
    for peer in client::peers(session)? {
        println!("{}", peer_line(&peer));
    }

    Ok(())
}

fn kick(args: &[OsString]) -> Result<(), CliError> {
    let args = Args::parse(args, &[], 2)?;
    let peer = args.nth(0, PEER_NUMBER)?.ok_or(CliError::MissingPeer)?;

    Ok(client::kick(args.nth(1, SESSION_NUMBER)?, peer)?)
}

fn revoke(args: &[OsString]) -> Result<(), CliError> {
    let (session, _) = session_arg(args, &[])?;
    let revoked = client::revoke(session)?;
    println!("{} revoked", count(revoked, "unused code"));

    Ok(())
}

/// Passes what the session sends to standard output and standard input to
/// the session, byte for byte, until either ends.
fn serve(args: &[OsString]) -> Result<(), CliError> {
    let (session, args) = session_arg(args, SERVE_FLAGS)?;
    let Ends { reader, writer } = client::attach(session, mode(&args))?;
    let output_side = reader.try_clone()?;
    thread::Builder::new()
        .name("wye-serve-input".into())
        .spawn(move || {
            pass_input(writer);
            drop(output_side.shutdown(Shutdown::Both));
        })?;
    pass_output(reader);

    Ok(())
}

fn pass_input(mut writer: UnixStream) {
    drop(io::copy(&mut io::stdin().lock(), &mut writer));
}

/// Messages are passed whole, and up to the last one, after which the
/// server keeps the socket open.
fn pass_output(mut reader: UnixStream) {
    let mut stdout = io::stdout().lock();
    while let Ok(message) = Message::read_from(&mut reader) {
        let passed = message.write_to(&mut stdout).and_then(|()| stdout.flush());
        if passed.is_err() || message.is_last() {
            return;
        }
    }
}

fn kill(args: &[OsString]) -> Result<(), CliError> {
    let (session, args) = session_arg(args, KILL_FLAGS)?;
    if args.has("--all") {
        return Ok(client::kill_all()?);
    }

    Ok(client::kill(session)?)
}

fn session_line(session: &SessionInfo) -> String {
    let command: Vec<_> = session
        .command
        .iter()
        .map(|word| word.to_string_lossy())
        .collect();

    format!(
        "{}  {}  {}  {}  {}  {}  up {}",
        session.number,
        command.join(" "),
        session.dir.display(),
        count(session.terminals, "terminal"),
        count(session.peers, "peer"),
        count(session.unused_codes, "unused code"),
        age(session.up),
    )
}

fn peer_line(peer: &PeerInfo) -> String {
    let state = if peer.connected { "connected" } else { "away" };

    format!(
        "{}  {}  {}  {state}  {}",
        peer.number,
        peer.addr,
        mode_name(peer.mode),
        age(peer.since),
    )
}

const fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Type => "types",
        Mode::Watch => "watches",
    }
}

fn count(number: u32, thing: &str) -> String {
    if number == 1 {
        format!("1 {thing}")
    } else {
        format!("{number} {thing}s")
    }
}

fn age(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();

    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86_400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86_400),
    }
}

fn run_server() -> ExitCode {
    match server::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("wye server: {err}");

            ExitCode::FAILURE
        }
    }
}

fn exit_with(result: Result<(), CliError>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("wye: {err}");

            ExitCode::from(err.exit_code())
        }
    }
}

pub fn main() -> ExitCode {
    let words: Vec<OsString> = env::args_os().skip(1).collect();

    match parse(&words) {
        Ok(Request::Help) => {
            print!("{USAGE}");

            ExitCode::SUCCESS
        }
        Ok(Request::Version) => {
            println!("wye {VERSION}");

            ExitCode::SUCCESS
        }
        Ok(Request::Server) => run_server(),
        Ok(Request::Command { name, args }) => exit_with(run_command(name, args)),
        Err(err) => exit_with(Err(err)),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn words(text: &[&str]) -> Vec<OsString> {
        text.iter().map(OsString::from).collect()
    }

    fn command_of(text: &[&str]) -> Option<&'static str> {
        match parse(&words(text)) {
            Ok(Request::Command { name, .. }) => Some(name),
            _ => None,
        }
    }

    #[test]
    fn short_forms_name_their_commands() {
        assert_eq!(command_of(&["n"]), Some("new"));
        assert_eq!(command_of(&["a", "3"]), Some("attach"));
        assert_eq!(command_of(&["d"]), Some("detach"));
        assert_eq!(command_of(&["s"]), Some("send"));
        assert_eq!(command_of(&["t", "-n"]), Some("tap"));
        assert_eq!(command_of(&["ls"]), Some("list"));
        assert_eq!(command_of(&["kill", "--all"]), Some("kill"));
        assert_eq!(command_of(&["i", "--watch"]), Some("invite"));
        assert_eq!(command_of(&["p"]), Some("peers"));
        assert_eq!(command_of(&["k", "1"]), Some("kick"));
        assert_eq!(command_of(&["r"]), Some("revoke"));
        assert_eq!(command_of(&["serve"]), Some("serve"));
        assert_eq!(command_of(&["x"]), None);
        assert!(matches!(
            parse(&words(&["bogus"])),
            Err(CliError::UnknownCommand(word)) if word == "bogus"
        ));
        assert_eq!(parse(&words(&["--help"])).unwrap(), Request::Help);
        assert_eq!(parse(&words(&["--version"])).unwrap(), Request::Version);
        assert_eq!(
            parse(&words(&[client::SERVER_ARG])).unwrap(),
            Request::Server
        );
    }

    #[test]
    fn wye_alone_or_with_flags_is_new() {
        assert_eq!(command_of(&[]), Some("new"));
        let flags = words(&["-d", "-s", "4"]);
        assert_eq!(
            parse(&flags).unwrap(),
            Request::Command {
                name: "new",
                args: &flags
            }
        );
    }

    #[test]
    fn a_session_reads_as_one_line() {
        let session = SessionInfo {
            number: 3,
            command: words(&["vim", "notes"]),
            dir: PathBuf::from("/home/me"),
            terminals: 1,
            peers: 0,
            unused_codes: 0,
            up: Duration::from_secs(125),
        };
        assert_eq!(
            session_line(&session),
            "3  vim notes  /home/me  1 terminal  0 peers  0 unused codes  up 2m"
        );
    }

    #[test]
    fn a_peer_reads_as_one_line() {
        let peer = PeerInfo {
            number: 2,
            addr: std::net::Ipv4Addr::new(10, 0, 0, 7),
            mode: Mode::Watch,
            connected: false,
            since: Duration::from_secs(30),
        };
        assert_eq!(peer_line(&peer), "2  10.0.0.7  watches  away  30s");
    }

    #[test]
    fn codes_last_10_minutes_unless_told_otherwise() {
        let lifetime =
            |text: &[&str]| code_lifetime(&Args::parse(&words(text), INVITE_FLAGS, 1).unwrap());
        assert_eq!(lifetime(&[]), Ok(Some(Duration::from_mins(10))));
        assert_eq!(
            lifetime(&["--expire", "2"]),
            Ok(Some(Duration::from_mins(2)))
        );
        assert_eq!(lifetime(&["--expire", "0"]), Ok(None));
        assert!(lifetime(&["--expire", "-1"]).is_err());
    }

    #[test]
    fn ages_are_short() {
        assert_eq!(age(Duration::from_secs(2)), "2s");
        assert_eq!(age(Duration::from_secs(600)), "10m");
        assert_eq!(age(Duration::from_secs(7300)), "2h");
        assert_eq!(age(Duration::from_secs(200_000)), "2d");
    }
}
