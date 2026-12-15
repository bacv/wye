use std::{
    fs::File,
    io,
    io::{IsTerminal as _, PipeReader, PipeWriter, Read, Write},
    os::fd::AsFd as _,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use crate::{
    message::{Hello, Message, MessageError, Mode, Size},
    predict::Predictor,
    sys,
    sys::{RawMode, ResizeNotices},
    transport::Transport,
};

const INPUT_CHUNK: usize = 4096;
const CTRL_C: u8 = 0x03;
/// How long a terminal that leaves waits for the other end to close in turn.
const LEAVE_WAIT: Duration = Duration::from_secs(2);

/// Why showing a session in this terminal stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    SessionEnded,
    Detached,
    Kicked,
    ConnectionLost,
    /// The terminal closed, or the user of a watching terminal pressed
    /// Ctrl-C.
    Left,
}

#[derive(Debug, thiserror::Error)]
pub enum TerminalError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Message(#[from] MessageError),
    #[error("standard input is not a terminal")]
    NotATerminal,
    #[error("the other end shows no session")]
    NoHello,
}

/// Reads the hello that every attached session starts with.
pub fn greet(reader: &mut impl Read) -> Result<Hello, TerminalError> {
    match Message::read_from(reader) {
        Ok(Message::Hello(hello)) => Ok(hello),
        Ok(_) | Err(MessageError::Frame(_) | MessageError::Malformed) => {
            Err(TerminalError::NoHello)
        }
        Err(err) => Err(err.into()),
    }
}

/// Shows the session after its hello in this terminal.
///
/// The terminal is in raw mode meanwhile. Keys go to the session unless the
/// terminal only watches, and so does its size, which the session ignores
/// from a terminal that watches. Typed keys may show before the session
/// shows them. The transport is cut before this returns, and keys that
/// showed early and that the session has not shown are taken back.
pub fn show(mode: Mode, transport: Transport) -> Result<End, TerminalError> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return Err(TerminalError::NotATerminal);
    }
    let Transport {
        reader,
        mut writer,
        cut,
    } = transport;
    let (wake_reader, wake_writer) = io::pipe()?;
    sys::set_nonblocking(wake_reader.as_fd())?;
    sys::set_nonblocking(wake_writer.as_fd())?;
    let raw_mode = RawMode::enable(stdin.as_fd())?;
    let resize_notices = ResizeNotices::start(wake_writer.as_fd());
    let ending = Arc::new(Mutex::new(None));
    let predictor = Arc::new(Mutex::new(Predictor::default()));
    let output_ending = Arc::clone(&ending);
    let output_predictor = Arc::clone(&predictor);
    let output_wake = wake_writer.try_clone()?;
    let output = thread::Builder::new()
        .name("wye-terminal-output".into())
        .spawn(move || show_output(reader, &output_predictor, &output_ending, output_wake))?;
    let end = forward_input(mode, &mut writer, &predictor, &wake_reader, &ending);
    if matches!(end, Ok(End::Left)) {
        leave(&mut writer, &wake_reader, &ending);
    }
    drop(cut);
    drop(output.join());
    drop(write_screen(&predictor, Predictor::take_back));
    drop(resize_notices);
    drop(raw_mode);
    drop(wake_writer);

    end
}

/// Tells the input side how the session ended, through `ending` and `wake`.
fn show_output(
    mut reader: impl Read,
    predictor: &Mutex<Predictor>,
    ending: &Mutex<Option<End>>,
    mut wake: PipeWriter,
) {
    let end = loop {
        match Message::read_from(&mut reader) {
            Ok(Message::Output(bytes)) => {
                let shown = |predictor: &mut Predictor| predictor.shown(&bytes, Instant::now());
                if write_screen(predictor, shown).is_err() {
                    break End::Left;
                }
            }
            Ok(Message::Ended) => break End::SessionEnded,
            Ok(Message::Detached) => break End::Detached,
            Ok(Message::Kicked) => break End::Kicked,
            Ok(_) => {}
            Err(_) => break End::ConnectionLost,
        }
    };
    *ending.lock().unwrap() = Some(end);
    drop(wake.write_all(&[0]));
}

/// Passes keys and resizes on until the output side or the terminal ends.
fn forward_input(
    mode: Mode,
    mut writer: impl Write,
    predictor: &Mutex<Predictor>,
    wake: &PipeReader,
    ending: &Mutex<Option<End>>,
) -> Result<End, TerminalError> {
    let mut stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut buffer = [0u8; INPUT_CHUNK];
    let mut size = None;
    if send_resize(&mut writer, &mut size).is_err() {
        return Ok(End::ConnectionLost);
    }
    loop {
        let ready = sys::wait_readable(&[stdin.as_fd(), wake.as_fd()], None)?;
        if ready[1] {
            drain(wake);
            let end = ending.lock().unwrap().take();
            if let Some(end) = end {
                return Ok(end);
            }
            if send_resize(&mut writer, &mut size).is_err() {
                return Ok(End::ConnectionLost);
            }
        }
        if ready[0] {
            let read = stdin.read(&mut buffer).unwrap_or(0);
            let keys = &buffer[..read];
            if keys.is_empty() || (mode == Mode::Watch && keys.contains(&CTRL_C)) {
                return Ok(End::Left);
            }
            if mode == Mode::Type
                && let Err(end) = type_keys(keys, &mut writer, predictor)
            {
                return Ok(end);
            }
        }
    }
}

/// Says that this terminal leaves, and waits a moment for the other end to
/// close in turn, so that the message is not cut off on its way.
fn leave(writer: &mut impl Write, wake: &PipeReader, ending: &Mutex<Option<End>>) {
    if send(writer, &Message::Leave).is_err() {
        return;
    }
    let deadline = Instant::now() + LEAVE_WAIT;
    while ending.lock().unwrap().is_none() {
        let Some(left) = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
        else {
            return;
        };
        if sys::wait_readable(&[wake.as_fd()], Some(left)).is_err() {
            return;
        }
        drain(wake);
    }
}

/// Shows what the predictor makes of the keys before they are sent, so that
/// their echo cannot overtake it.
fn type_keys(
    keys: &[u8],
    writer: &mut impl Write,
    predictor: &Mutex<Predictor>,
) -> Result<(), End> {
    let typed = |predictor: &mut Predictor| predictor.typed(keys, Instant::now());
    write_screen(predictor, typed).map_err(|_| End::Left)?;

    send(writer, &Message::Input(keys.to_vec())).map_err(|_| End::ConnectionLost)
}

/// Writes what the predictor decides while holding it, so that the screen
/// shows the decisions of the input and the output side in their order.
fn write_screen(
    predictor: &Mutex<Predictor>,
    decide: impl FnOnce(&mut Predictor) -> Vec<u8>,
) -> io::Result<()> {
    let mut predictor = predictor.lock().unwrap();
    let mut stdout = io::stdout().lock();
    stdout.write_all(&decide(&mut predictor))?;

    stdout.flush()
}

/// Sends the size of the terminal if it is not what was sent last.
fn send_resize(writer: &mut impl Write, last: &mut Option<Size>) -> io::Result<()> {
    let Some(size) = sys::terminal_size(io::stdin().as_fd()) else {
        return Ok(());
    };
    if *last == Some(size) {
        return Ok(());
    }
    *last = Some(size);

    send(writer, &Message::Resize(size))
}

fn send(writer: &mut impl Write, message: &Message) -> io::Result<()> {
    message.write_to(writer)?;

    writer.flush()
}

fn drain(mut wake: &PipeReader) {
    let mut buffer = [0u8; 64];
    while matches!(wake.read(&mut buffer), Ok(1..)) {}
}
