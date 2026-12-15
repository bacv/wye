mod common;

use common::Wye;
use wye::message::Size;

const SMALL: Size = Size {
    cols: 100,
    rows: 30,
};
const LARGE: Size = Size {
    cols: 120,
    rows: 40,
};

#[test]
fn new_attaches_this_terminal_and_keys_reach_the_program() {
    let wye = Wye::new("attach-new");
    let mut terminal = wye.attach(&["new", "sh"], SMALL);
    terminal.wait_for("$ ");
    terminal.type_keys("echo ty\"\"ped\r");
    terminal.wait_for("typed");
    assert!(wye.ok(&["list"]).contains("  1 terminal  "));

    terminal.type_keys("exit\r");
    assert_eq!(terminal.wait_for_exit(), 0);
    terminal.wait_for("[session 1 ended]");
}

#[test]
fn two_terminals_see_the_same_and_detach_returns_both() {
    let wye = Wye::new("attach-two");
    wye.ok(&["new", "-d", "sh"]);
    wye.send("1", "echo ear\"\"lier\n");
    wye.wait_for_kept("1", "earlier");
    let mut first = wye.attach(&["attach", "1"], SMALL);
    let mut second = wye.attach(&["a"], LARGE);
    for terminal in [&first, &second] {
        terminal.wait_for("earlier");
    }
    assert!(wye.ok(&["list"]).contains("  2 terminals  "));

    first.type_keys("echo from\"\"first\r");
    second.wait_for("fromfirst");
    second.type_keys("echo from\"\"second\r");
    first.wait_for("fromsecond");

    wye.ok(&["detach"]);
    for terminal in [&mut first, &mut second] {
        assert_eq!(terminal.wait_for_exit(), 0);
        terminal.wait_for("[detached from session 1]");
    }
    assert!(wye.ok(&["list"]).contains("  0 terminals  "));
}

#[test]
fn the_session_has_the_size_of_the_terminal_that_attached_last() {
    let wye = Wye::new("attach-size");
    wye.ok(&["new", "-d", "sh"]);
    let size_shown = |text: &str| {
        wye.send("1", "stty size\n");
        wye.wait_for_kept("1", text);
    };
    let first = wye.attach(&["attach"], SMALL);
    first.wait_for("$ ");
    size_shown("30 100");

    let second = wye.attach(&["attach"], LARGE);
    second.wait_for("$ ");
    size_shown("40 120");

    first.resize(Size { cols: 90, rows: 25 });
    second.resize(Size {
        cols: 130,
        rows: 50,
    });
    size_shown("50 130");
    assert!(!wye.kept("1").contains("25 90"));

    drop(second);
    first.resize(Size { cols: 91, rows: 26 });
    size_shown("26 91");
}

#[test]
fn a_tap_does_not_type_or_count_as_a_terminal() {
    let wye = Wye::new("attach-tap");
    wye.ok(&["new", "-d", "sh"]);
    let mut tap = wye.attach(&["tap"], SMALL);
    tap.type_keys("echo ta\"\"pped\r");
    wye.send("1", "echo se\"\"nt\n");
    tap.wait_for("sent");
    assert!(!wye.kept("1").contains("tapped"));
    assert!(wye.ok(&["list"]).contains("  0 terminals  "));

    wye.ok(&["detach"]);
    wye.send("1", "echo st\"\"ill\n");
    tap.wait_for("still");
}

#[test]
fn closing_a_terminal_leaves_the_session_running() {
    let wye = Wye::new("attach-close");
    wye.ok(&["new", "-d", "sh"]);
    let terminal = wye.attach(&["attach"], SMALL);
    terminal.wait_for("$ ");
    drop(terminal);
    common::wait_for("the terminal to be gone", || {
        wye.ok(&["list"]).contains("  0 terminals  ")
    });
    wye.send("1", "echo a\"\"live\n");
    wye.wait_for_kept("1", "alive");
}
