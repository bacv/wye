use std::{
    io,
    io::{Read, Write},
    mem,
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use crate::{
    channel::{AcceptError, Channel, Closer, Hail, Writer},
    code,
    code::Code,
    control::PeerInfo,
    message::Mode,
    secure,
    secure::{FirstMessage, Matched},
    session::{Departure, Role, Session},
};

/// How long a peer may be away before it is forgotten.
const AWAY_LIMIT: Duration = Duration::from_mins(10);

/// The codes and peers of one session.
#[derive(Default)]
pub struct Guests {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    invitations: Vec<Invitation>,
    peers: Vec<Peer>,
    last_number: u32,
    last_connection: u64,
}

struct Invitation {
    code: Code,
    mode: Mode,
    expires: Option<Instant>,
}

struct Peer {
    number: u32,
    addr: Ipv4Addr,
    mode: Mode,
    /// The codes this peer may come back with: the newest, and the one it
    /// came with until the newest connection was heard from.
    comebacks: Vec<Code>,
    since: Instant,
    connection: Option<Connection>,
}

struct Connection {
    id: u64,
    seat: u64,
    closer: Closer,
}

/// Who a matching first message comes from.
#[derive(Clone, Copy)]
enum Admission {
    Invited(Mode),
    Returning { number: u32, mode: Mode, code: Code },
}

/// Calls `heard` once something came.
struct Heard<R, F> {
    inner: R,
    heard: Option<F>,
}

/// Closes the channel when dropped, which is once the session sent its last
/// message.
struct PeerWriter {
    writer: Writer,
    closer: Closer,
}

#[derive(Debug, thiserror::Error)]
enum OpenError {
    #[error(transparent)]
    Accept(#[from] AcceptError),
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl Invitation {
    fn is_expired(&self, now: Instant) -> bool {
        self.expires.is_some_and(|expires| now >= expires)
    }
}

impl Peer {
    fn info(&self) -> PeerInfo {
        PeerInfo {
            number: self.number,
            addr: self.addr,
            mode: self.mode,
            connected: self.connection.is_some(),
            since: self.since.elapsed(),
        }
    }

    fn is_on(&self, connection: u64) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|held| held.id == connection)
    }

    fn is_forgotten(&self, now: Instant) -> bool {
        self.connection.is_none() && now.duration_since(self.since) >= AWAY_LIMIT
    }
}

impl Admission {
    const fn mode(self) -> Mode {
        match self {
            Self::Invited(mode) | Self::Returning { mode, .. } => mode,
        }
    }
}

impl State {
    fn tidy(&mut self) {
        let now = Instant::now();
        self.invitations
            .retain(|invitation| !invitation.is_expired(now));
        self.peers.retain(|peer| !peer.is_forgotten(now));
    }

    /// Finds the code the first message was made with. An invitation is used
    /// up by this.
    fn admit(&mut self, first: &FirstMessage) -> Option<(Matched, Admission)> {
        self.tidy();
        let invited = self
            .invitations
            .iter()
            .enumerate()
            .find_map(|(index, invitation)| {
                Some((index, secure::matches(&invitation.code, first)?))
            });
        if let Some((index, matched)) = invited {
            let invitation = self.invitations.remove(index);

            return Some((matched, Admission::Invited(invitation.mode)));
        }

        self.peers.iter().find_map(|peer| {
            peer.comebacks.iter().find_map(|code| {
                let matched = secure::matches(code, first)?;

                Some((
                    matched,
                    Admission::Returning {
                        number: peer.number,
                        mode: peer.mode,
                        code: *code,
                    },
                ))
            })
        })
    }

    fn peer_on(&mut self, number: u32, connection: u64) -> Option<&mut Peer> {
        self.peers
            .iter_mut()
            .find(|peer| peer.number == number && peer.is_on(connection))
    }

    fn remove_peer(&mut self, number: u32) -> Option<Peer> {
        let index = self.peers.iter().position(|peer| peer.number == number)?;

        Some(self.peers.remove(index))
    }

    /// Takes the new connection of a peer, or of a new peer, in.
    fn welcome(
        &mut self,
        number: u32,
        admission: Admission,
        addr: Ipv4Addr,
        comeback: Code,
        connection: Connection,
    ) {
        let since = Instant::now();
        let Admission::Returning { code, .. } = admission else {
            self.peers.push(Peer {
                number,
                addr,
                mode: admission.mode(),
                comebacks: vec![comeback],
                since,
                connection: Some(connection),
            });

            return;
        };
        let Some(peer) = self.peers.iter_mut().find(|peer| peer.number == number) else {
            return connection.hang_up();
        };
        peer.addr = addr;
        peer.comebacks = vec![code, comeback];
        peer.since = since;
        if let Some(replaced) = peer.connection.replace(connection) {
            replaced.hang_up();
        }
    }

    const fn next_connection(&mut self) -> u64 {
        self.last_connection += 1;

        self.last_connection
    }

    const fn next_number(&mut self) -> u32 {
        self.last_number += 1;

        self.last_number
    }
}

impl Connection {
    fn hang_up(&self) {
        self.closer.close();
    }
}

impl Guests {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// A new code that works once. `None` never expires.
    pub fn invite(&self, mode: Mode, expire: Option<Duration>) -> Code {
        let code = code::generate();
        self.lock().invitations.push(Invitation {
            code,
            mode,
            expires: expire.and_then(|lifetime| Instant::now().checked_add(lifetime)),
        });

        code
    }

    /// Makes the unused codes stop working, and says how many there were.
    pub fn revoke(&self) -> u32 {
        let mut state = self.lock();
        state.tidy();

        count(mem::take(&mut state.invitations).len())
    }

    pub fn unused(&self) -> u32 {
        let mut state = self.lock();
        state.tidy();

        count(state.invitations.len())
    }

    pub fn peer_count(&self) -> u32 {
        let mut state = self.lock();
        state.tidy();

        count(state.peers.len())
    }

    pub fn peers(&self) -> Vec<PeerInfo> {
        let mut state = self.lock();
        state.tidy();

        state.peers.iter().map(Peer::info).collect()
    }

    /// Forgets codes that expired and peers away for too long, and says
    /// whether anyone can still come in.
    pub fn tidy(&self) -> bool {
        let mut state = self.lock();
        state.tidy();

        !state.invitations.is_empty() || !state.peers.is_empty()
    }

    pub fn forget_peers(&self) {
        self.lock().peers.clear();
    }

    /// Every code stops working and every peer is forgotten.
    pub fn close(&self) {
        let mut state = self.lock();
        state.invitations.clear();
        state.peers.clear();
    }

    fn confirm(&self, number: u32, connection: u64, comeback: Code) {
        if let Some(peer) = self.lock().peer_on(number, connection) {
            peer.comebacks = vec![comeback];
        }
    }

    fn depart(&self, number: u32, connection: u64, departure: Departure) {
        let mut state = self.lock();
        let Some(peer) = state.peer_on(number, connection) else {
            return;
        };
        match departure {
            Departure::Left => drop(state.remove_peer(number)),
            Departure::Lost => {
                peer.connection = None;
                peer.since = Instant::now();
            }
        }
    }
}

impl<R: Read, F: FnOnce()> Read for Heard<R, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        if read > 0
            && let Some(heard) = self.heard.take()
        {
            heard();
        }

        Ok(read)
    }
}

impl Write for PeerWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl Drop for PeerWriter {
    fn drop(&mut self) {
        self.closer.close();
    }
}

fn count(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

/// Hands the first message to the session whose code it was made with.
/// Whoever has no code gets no answer at all.
pub fn welcome(sessions: &[Arc<Session>], mut hail: Hail<'_>) {
    for session in sessions {
        match admit(session, hail) {
            Ok(()) => return,
            Err(unanswered) => hail = unanswered,
        }
    }
}

/// Seats the peer in the session if its first message was made with one of
/// the session's codes. Otherwise gives the hail back unanswered.
fn admit<'a>(session: &Arc<Session>, hail: Hail<'a>) -> Result<(), Hail<'a>> {
    let mut state = session.guests.lock();
    let Some((matched, admission)) = state.admit(hail.first()) else {
        drop(state);

        return Err(hail);
    };
    if let Err(err) = open(session, &mut state, hail, matched, admission) {
        eprintln!("wye: a peer of session {}: {err}", session.number);
    }

    Ok(())
}

/// Completes the handshake, with the comeback code as the answer, and seats
/// the channel. Runs under the lock of the guests, so that a kick or the end
/// of the session cannot slip in between.
fn open(
    session: &Arc<Session>,
    state: &mut State,
    hail: Hail<'_>,
    matched: Matched,
    admission: Admission,
) -> Result<(), OpenError> {
    let IpAddr::V4(addr) = hail.from().ip() else {
        return Err(io::Error::from(io::ErrorKind::Unsupported).into());
    };
    let comeback = code::generate();
    let Channel {
        reader,
        writer,
        closer,
    } = hail.accept(matched, &comeback)?;
    let id = state.next_connection();
    let number = match admission {
        Admission::Invited(_) => state.next_number(),
        Admission::Returning { number, .. } => number,
    };
    let (confirming, departing) = (Arc::clone(session), Arc::clone(session));
    let reader = Heard {
        inner: reader,
        heard: Some(move || confirming.guests.confirm(number, id, comeback)),
    };
    let writer = PeerWriter {
        writer,
        closer: closer.clone(),
    };
    let seat = session.seat(
        reader,
        writer,
        Role::Peer(admission.mode()),
        move |departure| {
            departing.guests.depart(number, id, departure);
        },
    )?;
    let connection = Connection { id, seat, closer };
    state.welcome(number, admission, addr, comeback, connection);

    Ok(())
}

/// Disconnects a peer for good. `false` if there is no such peer.
pub fn kick(session: &Session, number: u32) -> bool {
    let Some(peer) = session.guests.lock().remove_peer(number) else {
        return false;
    };
    if let Some(connection) = peer.connection {
        session.dismiss(connection.seat);
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first_message_of(code: &Code) -> FirstMessage {
        secure::start(code).unwrap().1
    }

    #[test]
    fn invitations_expire_and_can_be_revoked() {
        let guests = Guests::default();
        guests.invite(Mode::Type, Some(Duration::ZERO));
        guests.invite(Mode::Type, None);
        guests.invite(Mode::Watch, Some(Duration::from_secs(60)));
        assert_eq!(guests.unused(), 2);
        assert!(guests.tidy());
        assert_eq!(guests.revoke(), 2);
        assert_eq!(guests.unused(), 0);
        assert!(!guests.tidy());
    }

    #[test]
    fn a_code_is_admitted_once_with_its_mode() {
        let guests = Guests::default();
        let code = guests.invite(Mode::Watch, None);
        let first = first_message_of(&code);
        let mut state = guests.lock();
        assert!(matches!(
            state.admit(&first),
            Some((_, Admission::Invited(Mode::Watch)))
        ));
        assert!(state.admit(&first).is_none());
        drop(state);
    }

    #[test]
    fn an_expired_or_unknown_code_is_not_admitted() {
        let guests = Guests::default();
        let expired = guests.invite(Mode::Type, Some(Duration::ZERO));
        let mut state = guests.lock();
        assert!(state.admit(&first_message_of(&expired)).is_none());
        assert!(state.admit(&first_message_of(&code::generate())).is_none());
        drop(state);
    }

    #[test]
    fn a_peer_away_for_too_long_is_forgotten() {
        let now = Instant::now();
        let away = Peer {
            number: 1,
            addr: Ipv4Addr::LOCALHOST,
            mode: Mode::Type,
            comebacks: Vec::new(),
            since: now,
            connection: None,
        };
        assert!(!away.is_forgotten(now));
        assert!(away.is_forgotten(now + AWAY_LIMIT));
    }
}
