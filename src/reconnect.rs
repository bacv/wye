use std::{
    env,
    ffi::OsString,
    io, thread,
    time::{Duration, Instant},
};

use crate::{
    code::Target,
    message::Hello,
    net,
    net::{JOIN_PATIENCE, JoinError},
    reliable::Limits,
    sys, terminal,
    terminal::{End, TerminalError},
    transport::Transport,
};

const DEFAULT_GIVE_UP: Duration = Duration::from_mins(10);
const GIVE_UP_VAR: &str = "WYE_GIVE_UP_SECS";
const FIRST_RETRY: Duration = Duration::from_millis(100);
const LAST_RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ReconnectError {
    #[error(transparent)]
    Join(#[from] JoinError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Terminal(#[from] TerminalError),
    #[error("no connection for {} seconds, gave up", .0.as_secs())]
    GaveUp(Duration),
    #[error("the terminal hung up")]
    HungUp,
}

/// Makes a new transport to the same session whenever asked, waiting at
/// most `patience` for the other end to answer.
pub trait Dial {
    fn dial(&mut self, patience: Duration) -> Result<Transport, ReconnectError>;
}

/// A session on another machine, reached with a code that is replaced on
/// every connection.
pub struct Remote {
    target: Target,
    limits: Limits,
}

/// A session that a command speaks for on its standard input and output.
pub struct Via {
    command: OsString,
}

impl Remote {
    #[must_use]
    pub fn new(target: Target) -> Self {
        Self {
            target,
            limits: net::limits(),
        }
    }
}

impl Dial for Remote {
    fn dial(&mut self, patience: Duration) -> Result<Transport, ReconnectError> {
        let link = net::join(&self.target, patience, self.limits)?;
        self.target.code = link.comeback;

        Ok(Transport::channel(link.channel))
    }
}

impl Via {
    #[must_use]
    pub const fn new(command: OsString) -> Self {
        Self { command }
    }
}

impl Dial for Via {
    fn dial(&mut self, _patience: Duration) -> Result<Transport, ReconnectError> {
        Ok(Transport::command(&self.command)?)
    }
}

/// Shows the session in this terminal and connects again whenever the
/// connection is lost. The first connection is not tried again.
pub fn show(dial: &mut impl Dial) -> Result<(Hello, End), ReconnectError> {
    let (hello, mut transport) = connect(dial, JOIN_PATIENCE)?;
    let mut mode = hello.mode;
    let give_up = give_up();
    loop {
        let end = terminal::show(mode, transport)?;
        if end != End::ConnectionLost {
            return Ok((hello, end));
        }
        eprintln!(
            "[lost the connection to session {}, reconnecting]",
            hello.session
        );
        let (back, again) = reconnect(dial, give_up)?;
        (mode, transport) = (back.mode, again);
    }
}

fn give_up() -> Duration {
    env::var(GIVE_UP_VAR)
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map_or(DEFAULT_GIVE_UP, Duration::from_secs)
}

fn connect(dial: &mut impl Dial, patience: Duration) -> Result<(Hello, Transport), ReconnectError> {
    let mut transport = dial.dial(patience)?;
    let hello = terminal::greet(&mut transport.reader)?;

    Ok((hello, transport))
}

/// A host that no longer accepts this terminal does not answer, so it cannot
/// be told from one that is away and is tried until giving up as well.
fn reconnect(
    dial: &mut impl Dial,
    give_up: Duration,
) -> Result<(Hello, Transport), ReconnectError> {
    let lost_at = Instant::now();
    let mut delay = FIRST_RETRY;
    loop {
        if sys::hung_up() {
            return Err(ReconnectError::HungUp);
        }
        let left = give_up.saturating_sub(lost_at.elapsed());
        if let Ok(connected) = connect(dial, JOIN_PATIENCE.min(left)) {
            return Ok(connected);
        }
        let left = give_up.saturating_sub(lost_at.elapsed());
        if left.is_zero() {
            return Err(ReconnectError::GaveUp(give_up));
        }
        thread::sleep(delay.min(left));
        delay = (delay * 2).min(LAST_RETRY);
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    /// Fails `failures` times, then runs a command that shows nothing.
    struct Flaky {
        failures: u32,
        dialed: u32,
    }

    impl Dial for Flaky {
        fn dial(&mut self, _patience: Duration) -> Result<Transport, ReconnectError> {
            self.dialed += 1;
            if self.dialed <= self.failures {
                return Err(io::Error::from(io::ErrorKind::ConnectionRefused).into());
            }

            Ok(Transport::command(OsStr::new("true"))?)
        }
    }

    #[test]
    fn failures_are_tried_again_until_the_time_is_up() {
        let mut dial = Flaky {
            failures: u32::MAX,
            dialed: 0,
        };
        let started = Instant::now();
        assert!(matches!(
            reconnect(&mut dial, Duration::from_millis(250)),
            Err(ReconnectError::GaveUp(_))
        ));
        assert!(started.elapsed() >= Duration::from_millis(250));
        assert!(dial.dialed >= 2);
    }

    #[test]
    fn a_command_that_shows_no_session_is_a_failed_try() {
        let mut dial = Flaky {
            failures: 1,
            dialed: 0,
        };
        assert!(matches!(
            connect(&mut dial, JOIN_PATIENCE),
            Err(ReconnectError::Io(_))
        ));
        assert!(matches!(
            connect(&mut dial, JOIN_PATIENCE),
            Err(ReconnectError::Terminal(TerminalError::NoHello))
        ));
    }
}
