mod common;

use std::{fs::OpenOptions, io::Write as _, process::Stdio};

use common::{WYE, Wye, run_with_input, wait_for};

#[test]
fn a_detached_session_prints_its_number_and_is_listed() {
    let wye = Wye::new("new");
    assert_eq!(wye.ok(&["new", "-d", "sh"]), "1");
    assert!(wye.running());

    let listed = wye.ok(&["list"]);
    let home = wye.home().display().to_string();
    assert!(
        listed.starts_with(&format!(
            "1  sh  {home}  0 terminals  0 peers  0 unused codes  up "
        )),
        "{listed}"
    );
    assert_eq!(wye.ok(&["ls"]), listed);
}

#[test]
fn the_program_gets_the_directory_and_environment_plus_its_number() {
    let wye = Wye::new("environment");
    let script = r#"echo "number=$WYE dir=$PWD extra=$EXTRA"; exec sleep 600"#;
    let mut command = wye.command(&["new", "-d", "-s", "5", "sh", "-c", script]);
    let output = command.env("EXTRA", "given").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "5");

    let home = wye.home().display().to_string();
    wye.wait_for_kept("5", &format!("number=5 dir={home} extra=given"));
}

#[test]
fn sessions_get_the_lowest_free_number_or_the_one_asked_for() {
    let wye = Wye::new("numbers");
    assert_eq!(wye.ok(&["n", "-d", "sh"]), "1");
    assert_eq!(wye.ok(&["n", "-d", "sh"]), "2");
    assert_eq!(wye.ok(&["n", "-d", "-s", "7", "sh"]), "7");
    wye.ok(&["kill", "1"]);
    assert_eq!(wye.ok(&["-d", "sh"]), "1");
    assert_eq!(wye.ok(&["new", "-d", "sh"]), "3");

    let taken = wye.run(&["new", "-d", "-s", "7", "sh"]);
    assert_eq!(taken.code, 1);
    assert_eq!(taken.err, "wye: session 7 exists already");
}

#[test]
fn sent_input_is_typed_and_tapped() {
    let wye = Wye::new("send");
    wye.ok(&["new", "-d", "sh"]);
    wye.send("1", "echo hel\"\"lo\n");
    wye.wait_for_kept("1", "hello");

    let answer = wye.run_with_input(&["s"], b"echo wo\"\"rld\n");
    assert_eq!(answer.code, 0, "{}", answer.err);
    wye.wait_for_kept("1", "world");
    assert!(wye.ok(&["t", "-n"]).contains("world"));
}

#[test]
fn the_named_pipe_types_like_send_however_often_it_is_opened() {
    let wye = Wye::new("pipe");
    wye.ok(&["new", "-d", "sh"]);
    for word in ["first", "second"] {
        let mut pipe = OpenOptions::new()
            .write(true)
            .open(wye.dir().join("1"))
            .unwrap();
        writeln!(pipe, "echo {word}\"\"done").unwrap();
        drop(pipe);
        wye.wait_for_kept("1", &format!("{word}done"));
    }
}

#[test]
fn commands_find_the_one_session_they_mean() {
    let wye = Wye::new("find");
    let none = wye.run_with_input(&["send", "4"], b"x");
    assert_eq!(
        (none.code, none.err.as_str()),
        (1, "wye: there is no session 4")
    );
    let no_sessions = wye.run(&["detach"]);
    assert_eq!(no_sessions.err, "wye: there are no sessions");

    wye.ok(&["new", "-d", "sh"]);
    wye.ok(&["new", "-d", "sh"]);
    let several = wye.run_with_input(&["send"], b"x");
    assert_eq!(several.code, 1);
    assert!(several.err.contains("several sessions"), "{}", several.err);
    let missing = wye.run_with_input(&["send", "4"], b"x");
    assert_eq!(missing.err, "wye: there is no session 4");

    let inside = run_with_input(wye.command(&["send"]).env("WYE", "2"), b"echo in\"\"side\n");
    assert_eq!(inside.code, 0, "{}", inside.err);
    wye.wait_for_kept("2", "inside");
}

#[test]
fn inside_a_session_new_and_attach_start_nothing() {
    let wye = Wye::new("inside");
    wye.ok(&["new", "-d", "sh"]);
    for args in [&["new", "-d", "sh"][..], &["attach"]] {
        let output = wye.command(args).env("WYE", "1").output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).trim(),
            "wye: already in session 1"
        );
    }
    assert_eq!(wye.ok(&["list"]).lines().count(), 1);
}

#[test]
fn a_tap_follows_until_the_session_ends() {
    let wye = Wye::new("tap");
    wye.ok(&["new", "-d", "sh"]);
    wye.send("1", "echo be\"\"fore\n");
    wye.wait_for_kept("1", "before");
    let tap = wye
        .command(&["tap", "1"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    wye.send("1", "echo af\"\"ter\n");
    wye.wait_for_kept("1", "after");
    wye.ok(&["kill", "1"]);
    let output = tap.wait_with_output().unwrap();
    assert!(output.status.success());
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        printed.contains("before") && printed.contains("after"),
        "{printed}"
    );
}

#[test]
fn a_session_ends_when_its_program_exits_or_is_killed() {
    let wye = Wye::new("end");
    wye.ok(&["new", "-d", "sh"]);
    wye.ok(&["new", "-d", "sh"]);
    wye.send("1", "exit\n");
    wait_for("session 1 to end", || !wye.ok(&["list"]).starts_with("1 "));
    assert!(!wye.dir().join("1").exists());

    wye.ok(&["kill", "2"]);
    assert_eq!(wye.ok(&["list"]), "");
    let gone = wye.run(&["tap", "-n", "2"]);
    assert_eq!(gone.err, "wye: there is no session 2");
    wye.wait_until_stopped();
}

#[test]
fn kill_all_ends_every_session_and_the_server() {
    let wye = Wye::new("kill-all");
    for _ in 0..3 {
        wye.ok(&["new", "-d", "sh"]);
    }
    wye.ok(&["kill", "--all"]);
    assert_eq!(wye.ok(&["list"]), "");
    wye.wait_until_stopped();
    wye.ok(&["kill", "--all"]);
}

#[test]
fn a_program_that_cannot_start_is_named() {
    let wye = Wye::new("missing");
    let answer = wye.run(&["new", "-d", "no-such-program-here"]);
    assert_eq!(answer.code, 1);
    assert!(
        answer
            .err
            .starts_with("wye: cannot start no-such-program-here: "),
        "{}",
        answer.err
    );
}

#[test]
fn help_and_version_are_printed() {
    let help = std::process::Command::new(WYE)
        .arg("--help")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: wye"));
    let version = std::process::Command::new(WYE)
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&version.stdout).trim(),
        format!("wye {}", env!("CARGO_PKG_VERSION"))
    );
}
