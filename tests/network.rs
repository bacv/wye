mod common;

use std::{
    net::UdpSocket,
    time::{Duration, Instant},
};

use common::{Conditions, Relay, Terminal, Wye, listens, port_of, wait_for};
use wye::{code, message::Size, packet, secure};

const SIZE: Size = Size {
    cols: 100,
    rows: 30,
};
const WATCH_SIZE: Size = Size {
    cols: 120,
    rows: 40,
};
const ONE_WAY: Duration = Duration::from_millis(250);
const SILENCE: Duration = Duration::from_secs(2);
const SHORT_LIVENESS: f64 = 1.0;
/// How long a key may take to reach the session over a lossy link.
const LOSSY_KEY_LIMIT: Duration = Duration::from_secs(2);

/// A server with one session that shows `earlier`.
fn hosting(label: &str) -> Wye {
    with_session(Wye::new(label))
}

/// The same, with connections lost after a short silence.
fn hosting_losing_connections(label: &str) -> Wye {
    with_session(Wye::new(label).losing_connections_after(SHORT_LIVENESS))
}

fn with_session(host: Wye) -> Wye {
    host.ok(&["new", "-d", "sh"]);
    host.send("1", "echo ear\"\"lier\n");
    host.wait_for_kept("1", "earlier");

    host
}

fn target(line: &str) -> String {
    format!("127.0.0.1:{line}")
}

/// What the terminal shows after the last prompt.
fn after_prompt(terminal: &Terminal) -> String {
    terminal.shown().rsplit("$ ").next().unwrap().to_owned()
}

fn peers(host: &Wye) -> String {
    host.ok(&["peers"])
}

#[test]
fn an_invited_peer_types_and_sees_the_session() {
    let host = hosting("net-invite");
    let line = host.ok(&["invite"]);
    assert!(host.ok(&["list"]).contains("  0 peers  1 unused code  "));

    let guest = Wye::new("net-invite-guest");
    let mut peer = guest.attach(&["attach", &target(&line)], SIZE);
    peer.wait_for("earlier");
    peer.type_keys("echo from\"\"peer; stty size\r");
    host.wait_for_kept("1", "frompeer");
    host.wait_for_kept("1", "30 100");
    assert!(
        host.ok(&["list"])
            .contains("  0 terminals  1 peer  0 unused codes  ")
    );
    let listed = peers(&host);
    assert!(
        listed.starts_with("1  127.0.0.1  types  connected  "),
        "{listed}"
    );
    assert!(!guest.running(), "a peer needs no server of its own");
}

#[test]
fn a_watching_peer_cannot_type_and_leaves_with_ctrl_c() {
    let host = hosting("net-watch");
    let line = host.ok(&["i", "--watch"]);
    let guest = Wye::new("net-watch-guest");
    let mut peer = guest.attach(&["a", &target(&line)], WATCH_SIZE);
    peer.wait_for("earlier");
    peer.type_keys("echo wat\"\"ched\r");
    host.send("1", "echo se\"\"nt; stty size\n");
    peer.wait_for("sent");
    assert!(!host.kept("1").contains("watched"));
    assert!(!host.kept("1").contains("40 120"));
    assert!(peers(&host).contains("  watches  connected  "));

    peer.type_keys("\x03");
    assert_eq!(peer.wait_for_exit(), 0);
    wait_for("the peer to be forgotten", || peers(&host).is_empty());
}

#[test]
fn a_code_works_once() {
    let host = hosting("net-once");
    let line = host.ok(&["invite"]);
    let guest = Wye::new("net-once-guest");
    let first = guest.attach(&["attach", &target(&line)], SIZE);
    first.wait_for("earlier");

    let mut second = guest.attach(&["attach", &target(&line)], SIZE);
    assert_eq!(second.wait_for_exit(), 1);
    second.wait_for("the host did not answer");
    assert_eq!(peers(&host).lines().count(), 1);
}

#[test]
fn a_wrong_code_gets_silence() {
    let host = hosting("net-wrong");
    let port = port_of(&host.ok(&["invite"]));
    let wrong = format!("127.0.0.1:{port}:{}", code::encode(&code::generate()));
    let guest = Wye::new("net-wrong-guest");
    let mut peer = guest.attach(&["attach", &wrong], SIZE);
    assert_eq!(peer.wait_for_exit(), 1);
    peer.wait_for("the host did not answer");

    let (_, first) = secure::start(&code::generate()).unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.set_read_timeout(Some(SILENCE)).unwrap();
    for junk in [
        &packet::initiation(1, &first)[..],
        b"GET / HTTP/1.0\r\n\r\n",
    ] {
        socket.send_to(junk, ("127.0.0.1", port)).unwrap();
    }
    assert!(
        socket.recv(&mut [0; 2048]).is_err(),
        "the host answered something"
    );
    assert!(host.ok(&["list"]).contains("  1 unused code  "));
}

#[test]
fn revoked_codes_stop_working() {
    let host = hosting("net-revoke");
    let line = host.ok(&["invite"]);
    host.ok(&["invite", "--expire", "0"]);
    assert_eq!(host.ok(&["r"]), "2 unused codes revoked");
    assert!(host.ok(&["list"]).contains("  0 unused codes  "));
    assert_eq!(host.ok(&["revoke"]), "0 unused codes revoked");

    let guest = Wye::new("net-revoke-guest");
    let mut peer = guest.attach(&["attach", &target(&line)], SIZE);
    assert_eq!(peer.wait_for_exit(), 1);
}

#[test]
fn codes_expire_as_asked() {
    let host = hosting("net-expire");
    host.ok(&["invite", "--expire", "0"]);
    host.ok(&["invite", "--expire", "5"]);
    assert!(host.ok(&["list"]).contains("  2 unused codes  "));
    let bad = host.run(&["invite", "--expire", "soon"]);
    assert_eq!(bad.code, 2);
    assert!(bad.err.contains("--expire takes a number of minutes"));
}

#[test]
fn a_kicked_peer_returns_and_cannot_come_back() {
    let host = hosting("net-kick");
    let line = host.ok(&["invite"]);
    let guest = Wye::new("net-kick-guest");
    let mut peer = guest.attach(&["attach", &target(&line)], SIZE);
    peer.wait_for("earlier");

    host.ok(&["k", "1"]);
    assert_eq!(peer.wait_for_exit(), 0);
    peer.wait_for("[kicked from session 1]");
    assert_eq!(peers(&host), "");
    let again = host.run(&["kick", "1", "1"]);
    assert_eq!(again.code, 1);
    assert_eq!(again.err, "wye: there is no peer 1; see wye peers");
    assert_eq!(host.run(&["kick"]).code, 2);
}

#[test]
fn the_end_of_the_session_ends_its_peers_and_codes() {
    let host = hosting("net-end");
    host.ok(&["new", "-d", "sh"]);
    let line = host.ok(&["invite", "1"]);
    let unused = host.ok(&["invite", "1"]);
    host.ok(&["invite", "2"]);
    let guest = Wye::new("net-end-guest");
    let mut peer = guest.attach(&["attach", &target(&line)], SIZE);
    peer.wait_for("earlier");

    host.ok(&["kill", "1"]);
    assert_eq!(peer.wait_for_exit(), 0);
    peer.wait_for("[session 1 ended]");
    let mut late = guest.attach(&["attach", &target(&unused)], SIZE);
    assert_eq!(late.wait_for_exit(), 1);
    late.wait_for("the host did not answer");
}

#[test]
fn detach_returns_peers_and_terminals() {
    let host = hosting("net-detach");
    let line = host.ok(&["invite"]);
    let guest = Wye::new("net-detach-guest");
    let mut peer = guest.attach(&["attach", &target(&line)], SIZE);
    let mut local = host.attach(&["attach"], SIZE);
    peer.wait_for("earlier");
    local.wait_for("earlier");

    host.ok(&["detach"]);
    for terminal in [&mut peer, &mut local] {
        assert_eq!(terminal.wait_for_exit(), 0);
        terminal.wait_for("[detached from session 1]");
    }
    assert_eq!(peers(&host), "");
}

#[test]
fn the_port_is_open_only_while_a_code_or_a_peer_needs_it() {
    let host = hosting("net-listen");
    let line = host.ok(&["invite"]);
    let port = port_of(&line);
    assert!((50_000..60_000).contains(&port));
    assert!(listens(port));
    host.ok(&["revoke"]);
    wait_for("the port to close", || !listens(port));

    let line = host.ok(&["invite"]);
    let port = port_of(&line);
    let guest = Wye::new("net-listen-guest");
    let mut peer = guest.attach(&["attach", &target(&line)], SIZE);
    peer.wait_for("earlier");
    assert!(host.ok(&["list"]).contains("  1 peer  0 unused codes  "));
    assert!(listens(port));
    host.ok(&["kick", "1"]);
    assert_eq!(peer.wait_for_exit(), 0);
    wait_for("the port to close", || !listens(port));
}

#[test]
fn another_port_or_address_fails_while_listening() {
    let host = hosting("net-port");
    let port = port_of(&host.ok(&["invite"]));
    let other = if port == 59_999 { 50_000 } else { port + 1 };
    let refused = host.run(&["invite", "-p", &other.to_string()]);
    assert_eq!(refused.code, 1);
    assert_eq!(
        refused.err,
        format!("wye: already listening on 0.0.0.0:{port}")
    );
    let refused = host.run(&["invite", "-b", "127.0.0.1"]);
    assert_eq!(refused.code, 1);
    assert_eq!(
        port_of(&host.ok(&["invite", "-p", &port.to_string()])),
        port
    );
}

#[test]
fn a_lost_connection_comes_back_with_the_kept_output() {
    let host = hosting_losing_connections("net-back");
    let line = host.ok(&["invite"]);
    let relay = Relay::new(port_of(&line), 1, Conditions::default());
    let guest = Wye::new("net-back-guest").losing_connections_after(SHORT_LIVENESS);
    let mut peer = guest.attach(&["attach", &relay.target(&line)], SIZE);
    peer.wait_for("earlier");

    for round in 1..=2 {
        relay.cut();
        wait_for("the peer to notice", || {
            peer.shown().matches("reconnecting").count() == round
        });
        relay.mend();
        wait_for("the kept output to show again", || {
            peer.shown().matches("earlier").count() > round
        });
        peer.type_keys(&format!("echo back{round}\"\"again\r"));
        host.wait_for_kept("1", &format!("back{round}again"));
    }
    let listed = peers(&host);
    assert!(
        listed.starts_with("1  127.0.0.1  types  connected  "),
        "{listed}"
    );
    assert_eq!(listed.lines().count(), 1);
}

#[test]
fn a_peer_gives_up_without_a_connection() {
    let host = hosting_losing_connections("net-give-up");
    let line = host.ok(&["invite"]);
    let relay = Relay::new(port_of(&line), 2, Conditions::default());
    let guest = Wye::new("net-give-up-guest").losing_connections_after(SHORT_LIVENESS);
    let target = relay.target(&line);
    let mut peer = guest.attach_with_env(&["attach", &target], SIZE, &[("WYE_GIVE_UP_SECS", "1")]);
    peer.wait_for("earlier");

    relay.cut();
    assert_eq!(peer.wait_for_exit(), 1);
    peer.wait_for("no connection for 1 seconds, gave up");
    wait_for("the peer to be away", || peers(&host).contains("  away  "));
}

#[test]
fn a_resent_first_message_uses_one_code() {
    let host = hosting("net-resent");
    let line = host.ok(&["invite"]);
    host.ok(&["invite"]);
    let lost_answer = Conditions {
        lose_first_down: 1,
        ..Conditions::default()
    };
    let relay = Relay::new(port_of(&line), 3, lost_answer);
    let guest = Wye::new("net-resent-guest");
    let peer = guest.attach(&["attach", &relay.target(&line)], SIZE);
    peer.wait_for("earlier");

    assert!(host.ok(&["list"]).contains("  1 peer  1 unused code  "));
    assert_eq!(peers(&host).lines().count(), 1);
}

#[test]
fn typing_stays_usable_through_heavy_loss() {
    let host = hosting("net-loss");
    let line = host.ok(&["invite"]);
    let lossy = Conditions {
        loss: 0.5,
        ..Conditions::default()
    };
    let relay = Relay::new(port_of(&line), 4, lossy);
    let guest = Wye::new("net-loss-guest");
    let mut peer = guest.attach(&["attach", &relay.target(&line)], SIZE);
    peer.wait_for("earlier");
    wait_for("a prompt", || host.kept("1").ends_with('$'));

    let mut typed = String::new();
    for key in "echo lo\"\"ssy".chars() {
        typed.push(key);
        let typed_at = Instant::now();
        peer.type_keys(&key.to_string());
        wait_for("the key to reach the session", || {
            host.kept("1").ends_with(format!("$ {typed}").trim_end())
        });
        assert!(
            typed_at.elapsed() < LOSSY_KEY_LIMIT,
            "{:?}",
            typed_at.elapsed()
        );
    }
    peer.type_keys("\r");
    peer.wait_for("lossy\r\n");
}

#[test]
fn a_peer_that_leaves_through_heavy_loss_is_forgotten() {
    let host = hosting("net-loss-leave");
    let line = host.ok(&["invite", "--watch"]);
    let lossy = Conditions {
        loss: 0.5,
        ..Conditions::default()
    };
    let relay = Relay::new(port_of(&line), 8, lossy);
    let guest = Wye::new("net-loss-leave-guest");
    let mut peer = guest.attach(&["attach", &relay.target(&line)], WATCH_SIZE);
    peer.wait_for("earlier");

    peer.type_keys("\x03");
    assert_eq!(peer.wait_for_exit(), 0);
    wait_for("the peer to be forgotten", || peers(&host).is_empty());
}

#[test]
fn a_peer_that_moves_stays_attached() {
    let host = hosting("net-roam");
    let line = host.ok(&["invite"]);
    let relay = Relay::new(port_of(&line), 5, Conditions::default());
    let guest = Wye::new("net-roam-guest");
    let mut peer = guest.attach(&["attach", &relay.target(&line)], SIZE);
    peer.wait_for("earlier");

    relay.roam();
    peer.type_keys("echo ro\"\"amed\r");
    peer.wait_for("roamed\r\n");
    assert!(!peer.shown().contains("reconnecting"));
    let listed = peers(&host);
    assert!(listed.contains("  types  connected  "), "{listed}");
    assert_eq!(listed.lines().count(), 1);
}

#[test]
fn typed_keys_show_before_a_slow_session_shows_them() {
    let host = hosting("net-predict");
    let line = host.ok(&["invite"]);
    let late = Conditions {
        delay: ONE_WAY,
        ..Conditions::default()
    };
    let relay = Relay::new(port_of(&line), 6, late);
    let guest = Wye::new("net-predict-guest");
    let mut peer = guest.attach(&["attach", &relay.target(&line)], SIZE);
    peer.wait_for("earlier");
    wait_for("a prompt", || peer.shown().ends_with("$ "));

    for (key, shown) in [("e", "e"), ("c", "ec")] {
        peer.type_keys(key);
        wait_for("the session to show a key", || after_prompt(&peer) == shown);
    }
    let typed_at = Instant::now();
    peer.type_keys("h");
    wait_for("h to show early", || after_prompt(&peer) == "ech");
    assert!(typed_at.elapsed() < ONE_WAY, "{:?}", typed_at.elapsed());

    peer.type_keys("o one\r");
    peer.wait_for("one\r\n");
    wait_for("a prompt", || peer.shown().ends_with("$ "));
    peer.type_keys("x");
    wait_for("the session to show x", || host.kept("1").ends_with("$ x"));
    assert_eq!(after_prompt(&peer), "", "a key after enter showed early");

    peer.type_keys("\r");
    host.wait_for_kept("1", "not found");
    wait_for("the peer to show what the session shows", || {
        peer.shown().trim() == host.kept("1")
    });
}
