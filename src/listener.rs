use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
};

use crate::{
    channel::{Admit, Endpoint},
    code,
    control::Listen,
    reliable::Limits,
};

const FIRST_RANDOM_PORT: u16 = 50_000;
const RANDOM_PORTS: u16 = 10_000;
const PORT_TRIES: usize = 32;

/// The UDP port that peers reach every session on, open until closed.
pub struct PeerListener {
    pub addr: SocketAddrV4,
    endpoint: Endpoint,
}

impl PeerListener {
    /// Hands the first message of every joining peer to `admit`.
    pub fn open(listen: Listen, limits: Limits, admit: Admit) -> io::Result<Self> {
        let socket = bind(listen)?;
        let addr = bound_addr(&socket)?;
        let endpoint = Endpoint::listen(socket, limits, admit)?;

        Ok(Self { addr, endpoint })
    }

    /// Takes no new peers, gives the open connections a moment to end in
    /// order and lets go of the port.
    pub fn close(&self) {
        self.endpoint.close();
    }
}

fn bind(listen: Listen) -> io::Result<UdpSocket> {
    let ip = listen.ip.unwrap_or(Ipv4Addr::UNSPECIFIED);
    if let Some(port) = listen.port {
        return UdpSocket::bind(SocketAddrV4::new(ip, port));
    }
    let mut last = io::Error::from(io::ErrorKind::AddrInUse);
    for _ in 0..PORT_TRIES {
        match UdpSocket::bind(SocketAddrV4::new(ip, random_port())) {
            Ok(socket) => return Ok(socket),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => last = err,
            Err(err) => return Err(err),
        }
    }

    Err(last)
}

fn random_port() -> u16 {
    let [low, high, ..] = code::generate();

    FIRST_RANDOM_PORT + u16::from_le_bytes([low, high]) % RANDOM_PORTS
}

fn bound_addr(socket: &UdpSocket) -> io::Result<SocketAddrV4> {
    match socket.local_addr()? {
        SocketAddr::V4(addr) => Ok(addr),
        SocketAddr::V6(_) => Err(io::ErrorKind::Unsupported.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        thread,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::channel::Hail;

    #[test]
    fn random_ports_are_in_the_50k_range() {
        for _ in 0..100 {
            assert!((50_000..60_000).contains(&random_port()));
        }
    }

    #[test]
    fn a_closed_listener_lets_go_of_its_port() {
        let listen = Listen {
            ip: Some(Ipv4Addr::LOCALHOST),
            port: None,
        };
        let admit = Box::new(|_: Hail<'_>| {});
        let listener = PeerListener::open(listen, Limits::default(), admit).unwrap();
        let addr = listener.addr;
        assert!(UdpSocket::bind(addr).is_err());
        listener.close();
        drop(listener);
        let deadline = Instant::now() + Duration::from_secs(5);
        while UdpSocket::bind(addr).is_err() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }
}
