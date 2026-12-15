mod common;

use std::{
    fs,
    io::{Cursor, Read as _},
    process::{Command, Stdio},
};

use common::{WYE, Wye, wait_for};
use wye::message::{Hello, Message, Mode, Size};

const SIZE: Size = Size {
    cols: 100,
    rows: 30,
};

fn hosting(label: &str) -> Wye {
    let host = Wye::new(label);
    host.ok(&["new", "-d", "sh"]);
    host.send("1", "echo ear\"\"lier\n");
    host.wait_for_kept("1", "earlier");

    host
}

fn messages(bytes: &[u8]) -> Vec<Message> {
    let mut stream = Cursor::new(bytes);

    std::iter::from_fn(|| Message::read_from(&mut stream).ok()).collect()
}

fn input(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    Message::Input(text.as_bytes().to_vec())
        .write_to(&mut bytes)
        .unwrap();

    bytes
}

fn serve_command(args: &str) -> String {
    format!("{WYE} serve {args}")
}

#[test]
fn serve_speaks_attach_messages_until_its_input_ends() {
    let host = hosting("pipe-serve");
    let answer = host.run_with_input(&["serve", "1"], &input("echo pi\"\"ped\n"));
    assert_eq!(answer.code, 0, "{}", answer.err);
    host.wait_for_kept("1", "piped");

    let mut serve = host
        .command(&["serve", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = serve.stdout.take().unwrap();
    assert_eq!(
        Message::read_from(&mut said).unwrap(),
        Message::Hello(Hello {
            session: 1,
            mode: Mode::Type,
        })
    );
    let Message::Output(kept) = Message::read_from(&mut said).unwrap() else {
        panic!("the kept output did not follow the hello");
    };
    assert!(String::from_utf8_lossy(&kept).contains("earlier"));
    drop(serve.stdin.take());
    assert!(serve.wait().unwrap().success());
    drop(said.read_to_end(&mut Vec::new()));
}

#[test]
fn serve_watch_does_not_type() {
    let host = hosting("pipe-watch");
    let mut command = host.command(&["serve", "--watch"]);
    let answer = common::run_with_input(&mut command, &input("echo wat\"\"ched\n"));
    assert_eq!(answer.code, 0, "{}", answer.err);
    host.send("1", "echo se\"\"nt\n");
    host.wait_for_kept("1", "sent");
    assert!(!host.kept("1").contains("watched"));
}

#[test]
fn serve_ends_with_the_session() {
    let host = hosting("pipe-end");
    let mut serve = host
        .command(&["serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = serve.stdin.take();
    wait_for("serve to attach", || {
        host.ok(&["list"]).contains("  1 terminal  ")
    });
    host.ok(&["kill", "1"]);
    let mut said = Vec::new();
    serve.stdout.take().unwrap().read_to_end(&mut said).unwrap();
    assert!(serve.wait().unwrap().success());
    drop(stdin);
    assert_eq!(messages(&said).last(), Some(&Message::Ended));
}

#[test]
fn attach_via_a_command_shows_the_session_as_a_terminal() {
    let host = hosting("pipe-via");
    let mut terminal = host.attach(&["attach", "--via", &serve_command("1")], SIZE);
    terminal.wait_for("earlier");
    terminal.type_keys("echo vi\"\"a; stty size\r");
    host.wait_for_kept("1", "via");
    host.wait_for_kept("1", "30 100");
    assert!(host.ok(&["list"]).contains("  1 terminal  0 peers  "));
    assert_eq!(host.ok(&["peers"]), "");

    host.ok(&["detach"]);
    assert_eq!(terminal.wait_for_exit(), 0);
    terminal.wait_for("[detached from session 1]");
}

#[test]
fn attach_via_a_watching_command_cannot_type() {
    let host = hosting("pipe-via-watch");
    let mut terminal = host.attach(&["a", "--via", &serve_command("--watch 1")], SIZE);
    terminal.wait_for("earlier");
    terminal.type_keys("echo wat\"\"ched\r");
    host.send("1", "echo se\"\"nt\n");
    terminal.wait_for("sent");
    assert!(!host.kept("1").contains("watched"));

    terminal.type_keys("\x03");
    assert_eq!(terminal.wait_for_exit(), 0);
    wait_for("the pipe to be gone", || {
        host.ok(&["list"]).contains("  0 terminals  ")
    });
}

#[test]
fn attach_via_runs_the_command_again_when_it_dies() {
    let host = hosting("pipe-via-again");
    let pids = host.home().join("pids");
    let command = format!("echo $$ >> {}; exec {}", pids.display(), serve_command("1"));
    let mut terminal = host.attach(&["attach", "--via", &command], SIZE);
    terminal.wait_for("earlier");
    let first = fs::read_to_string(&pids).unwrap();
    let killed = Command::new("kill").arg(first.trim()).status().unwrap();
    assert!(killed.success());

    terminal.wait_for("reconnecting");
    wait_for("the command to run again", || {
        fs::read_to_string(&pids).unwrap().lines().count() == 2
    });
    wait_for("the kept output to show again", || {
        terminal.shown().matches("earlier").count() >= 2
    });
    terminal.type_keys("echo ag\"\"ain\r");
    host.wait_for_kept("1", "again");

    host.ok(&["kill", "1"]);
    assert_eq!(terminal.wait_for_exit(), 0);
    terminal.wait_for("[session 1 ended]");
}

#[test]
fn a_command_that_shows_no_session_fails_at_once() {
    let host = hosting("pipe-via-none");
    let mut terminal = host.attach(&["attach", "--via", &serve_command("7")], SIZE);
    assert_eq!(terminal.wait_for_exit(), 1);
    terminal.wait_for("there is no session 7");
    terminal.wait_for("the other end shows no session");
}
