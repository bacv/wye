use std::{
    env, io,
    net::{SocketAddr, ToSocketAddrs as _},
    time::Duration,
};

use crate::{
    channel,
    channel::{Channel, ConnectError},
    code::{Code, Target},
    reliable::{DEFAULT_LIVENESS, Limits},
};

/// How long a peer resends its first message before it gives up.
pub const JOIN_PATIENCE: Duration = Duration::from_secs(10);
const LIVENESS_VAR: &str = "WYE_LIVENESS_SECS";

/// A connection whose code the host accepted. The host's answer in the
/// handshake is the code that lets this peer, and nobody else, come back.
pub struct Link {
    pub channel: Channel,
    pub comeback: Code,
}

#[derive(Debug, thiserror::Error)]
pub enum JoinError {
    #[error("cannot reach the host: {0}")]
    Unreachable(#[source] io::Error),
    #[error(
        "the host did not answer: the code may be wrong, used, expired or revoked, or the host \
         cannot be reached"
    )]
    NoAnswer,
    #[error("the host runs an incompatible wye")]
    Incompatible,
}

impl From<ConnectError> for JoinError {
    fn from(err: ConnectError) -> Self {
        match err {
            ConnectError::Unreachable(err) => Self::Unreachable(err),
            // A host that does not accept the code stays silent.
            ConnectError::NoAnswer => Self::NoAnswer,
            // Only a host that accepted the code answers, so an answer that
            // does not decrypt speaks another protocol.
            ConnectError::Noise(_) => Self::Incompatible,
        }
    }
}

/// The limits of every connection, with the silence that loses one
/// shortened by a hidden variable for tests.
#[must_use]
pub fn limits() -> Limits {
    let liveness = env::var(LIVENESS_VAR)
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map_or(DEFAULT_LIVENESS, Duration::from_secs_f64);

    Limits {
        liveness,
        ..Limits::default()
    }
}

fn resolve(target: &Target) -> io::Result<SocketAddr> {
    (target.host.as_str(), target.port)
        .to_socket_addrs()?
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| io::ErrorKind::AddrNotAvailable.into())
}

/// Joins a session. The code is used up if the host accepts it.
pub fn join(target: &Target, patience: Duration, limits: Limits) -> Result<Link, JoinError> {
    let addr = resolve(target).map_err(JoinError::Unreachable)?;
    let (channel, answer) = channel::connect(addr, &target.code, patience, limits)?;
    let comeback = Code::try_from(answer.as_slice()).map_err(|_| JoinError::Incompatible)?;

    Ok(Link { channel, comeback })
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, UdpSocket},
        thread,
    };

    use super::*;
    use crate::{channel::Endpoint, code, packet, secure};

    const PATIENCE: Duration = Duration::from_millis(500);

    fn target(port: u16, code: Code) -> Target {
        Target {
            host: "127.0.0.1".into(),
            port,
            code,
        }
    }

    fn join_quickly(target: &Target) -> Result<Link, JoinError> {
        join(target, PATIENCE, Limits::default())
    }

    /// A host on a local port that answers first messages with `message`
    /// if there is one, until it hears nothing for a while.
    fn host(message: Option<Vec<u8>>) -> Target {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_read_timeout(Some(PATIENCE * 2)).unwrap();
        let port = socket.local_addr().unwrap().port();
        thread::spawn(move || answer_first_messages(&socket, message.as_deref()));

        target(port, code::generate())
    }

    fn answer_first_messages(socket: &UdpSocket, message: Option<&[u8]>) {
        let mut buffer = [0; packet::MAX_DATAGRAM];
        while let Ok((_, from)) = socket.recv_from(&mut buffer) {
            let Some(packet::Datagram::Initiation { sender, .. }) = packet::parse(&buffer) else {
                panic!("the first datagram is not a first message");
            };
            if let Some(message) = message {
                socket
                    .send_to(&packet::answer(sender, 1, message), from)
                    .unwrap();
            }
        }
    }

    /// A host that accepts its code and answers with `answer`.
    fn accepting_host(answer: Vec<u8>) -> (Endpoint, Target) {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = socket.local_addr().unwrap().port();
        let code = code::generate();
        let admit = move |hail: channel::Hail<'_>| {
            if let Some(matched) = secure::matches(&code, hail.first()) {
                drop(hail.accept(matched, &answer));
            }
        };
        let endpoint = Endpoint::listen(socket, Limits::default(), Box::new(admit)).unwrap();

        (endpoint, target(port, code))
    }

    #[test]
    fn the_answer_is_the_comeback_code() {
        let comeback = code::generate();
        let (_host, target) = accepting_host(comeback.to_vec());
        let link = join_quickly(&target).unwrap();
        assert_eq!(link.comeback, comeback);
    }

    #[test]
    fn an_answer_that_is_not_a_code_is_incompatible() {
        let (_host, target) = accepting_host(b"hello".to_vec());
        assert!(matches!(
            join_quickly(&target),
            Err(JoinError::Incompatible)
        ));
    }

    #[test]
    fn a_closed_port_is_unreachable() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = socket.local_addr().unwrap().port();
        drop(socket);
        assert!(matches!(
            join_quickly(&target(port, code::generate())),
            Err(JoinError::Unreachable(_))
        ));
    }

    #[test]
    fn a_silent_host_gives_no_answer() {
        assert!(matches!(
            join_quickly(&host(None)),
            Err(JoinError::NoAnswer)
        ));
    }

    #[test]
    fn an_answer_that_does_not_decrypt_is_incompatible() {
        assert!(matches!(
            join_quickly(&host(Some(vec![7; 48]))),
            Err(JoinError::Incompatible)
        ));
    }
}
