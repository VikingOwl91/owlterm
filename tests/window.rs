//! Windows on a compositor without a screen: keys from a keyboard to a
//! shell, windows that close and come back, and a daemon reloaded under
//! them.
//!
//! These start a compositor, so they run only when asked to:
//!
//! ```sh
//! OWLTERM_E2E_COMPOSITOR=cage cargo test --test window -- --ignored
//! ```
//!
//! They need `cage` and `wtype`.

#![cfg(feature = "wayland")]

mod common;

use common::{Scratch, eventually, runs};

/// As in `ctl.rs`: the pid a shell prints for `echo TAG-$$-.`.
fn shell_pid(scratch: &Scratch, pane: u32, tag: &str) -> u32 {
    scratch.send(pane, &format!("echo {tag}-$$-.\\n"));
    let start = format!("{tag}-");
    scratch.line(pane, |line| {
        line.match_indices(&start).find_map(|(at, _)| {
            let pid = line[at + start.len()..].split_once("-.")?.0;
            pid.parse().ok()
        })
    })
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn keys_reach_the_shell_and_the_shortcuts() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.window(&["ui", "--no-spawn"]);
    scratch.has_sessions(&[(1, 1, 1)]);
    display.reaches(1);

    display.types("echo $((6*7))-ok");
    display.presses(&[], "Return");
    scratch.shows(1, "42-ok");

    // A split to the right, which takes the focus and the keys.
    display.presses(&["ctrl", "shift"], "Return");
    eventually("the split", || (scratch.panes() == [1, 2]).then_some(()));
    display.types("echo $((2*4))-right");
    display.presses(&[], "Return");
    scratch.shows(2, "8-right");
    assert!(!scratch.dump(1).contains("8-right"));

    display.presses(&["ctrl", "shift"], "w");
    eventually("the pane to close", || {
        (scratch.panes() == [1]).then_some(())
    });
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_closed_window_leaves_its_session_to_come_back_to() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let window = display.window(&["ui", "--no-spawn"]);
    scratch.has_sessions(&[(1, 1, 1)]);
    let shell = shell_pid(&scratch, 1, "first");

    window.close();
    scratch.has_sessions(&[(1, 1, 0)]);
    assert!(runs(shell), "the shell ended with its window");

    // A plain window starts a session of its own.
    let _other = display.window(&["ui", "--no-spawn"]);
    scratch.has_sessions(&[(1, 1, 0), (2, 1, 1)]);
    // And attach shows the one that was left, as it was.
    let _back = display.window(&["attach", "--no-spawn"]);
    scratch.has_sessions(&[(1, 1, 1), (2, 1, 1)]);
    scratch.shows(1, &format!("first-{shell}-."));
    display.reaches(1);
    display.types("echo $((6*7))-back");
    display.presses(&[], "Return");
    scratch.shows(1, "42-back");
    assert_eq!(shell_pid(&scratch, 1, "again"), shell);
}

/// Two windows on two sessions, the daemon reloaded under them: both
/// find it again, each its own session, and keys arrive as before.
fn windows_over_a_reload(daemon_flags: &[&str], window_flags: &[&str]) {
    let scratch = Scratch::new();
    let daemon = scratch.daemon(daemon_flags);
    let display = scratch.display();
    let open = || {
        let args = [&["ui", "--no-spawn"], window_flags].concat();
        display.window(&args)
    };
    let mut first = open();
    scratch.has_sessions(&[(1, 1, 1)]);
    let mut second = open();
    scratch.has_sessions(&[(1, 1, 1), (2, 1, 1)]);
    let shells = [1, 2].map(|pane| shell_pid(&scratch, pane, "before"));

    let said = scratch.ok(&["daemon", "reload"]);
    assert!(said.contains(&format!("pid {},", daemon.pid())), "{said}");
    eventually("both windows to be back", || {
        // One that gave up says why.
        assert!(first.runs(), "the first window left: {}", first.log());
        assert!(second.runs(), "the second window left: {}", second.log());
        (scratch.sessions() == [(1, 1, 1), (2, 1, 1)]).then_some(())
    });
    for (pane, shell) in [1, 2].into_iter().zip(shells) {
        scratch.shows(pane, &format!("before-{shell}-."));
        assert_eq!(shell_pid(&scratch, pane, "after"), shell);
    }
    // The window opened last has the keyboard.
    display.reaches(2);
    display.types("echo $((6*7))-typed");
    display.presses(&[], "Return");
    scratch.shows(2, "42-typed");
}

/// A port for QUIC that is free now; the daemon takes it a moment later.
fn free_port() -> String {
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    free.local_addr().unwrap().to_string()
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_ends_with_its_last_shell() {
    for quic in [false, true] {
        let scratch = Scratch::new();
        let addr = free_port();
        let (daemon_flags, window_flags): (&[&str], &[&str]) = match quic {
            false => (&[], &["ui", "--no-spawn"]),
            true => (
                &["--listen-quic", &addr],
                &["ui", "--no-spawn", "--quic", &addr],
            ),
        };
        let _daemon = scratch.daemon(daemon_flags);
        let display = scratch.display();
        let mut window = display.window(window_flags);
        scratch.has_sessions(&[(1, 1, 1)]);
        scratch.send(1, "exit\\n");
        assert!(window.ends_well(), "quic {quic}: {}", window.log());
        scratch.has_sessions(&[]);
    }
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_over_quic_says_that_it_goes() {
    let scratch = Scratch::new();
    let addr = free_port();
    let _daemon = scratch.daemon(&["--listen-quic", &addr]);
    let display = scratch.display();
    // A window that leaves by itself, once it has drawn.
    let shot = scratch.file("first.ppm");
    let mut window = display.window(&[
        "ui",
        "--no-spawn",
        "--quic",
        &addr,
        "--screenshot",
        shot.to_str().unwrap(),
        "--exit-after-screenshot",
    ]);
    assert!(window.ends_well(), "{}", window.log());
    assert!(shot.exists(), "{}", window.log());
    // The daemon hears it from the window, at once. Unheard, it would
    // take the silence of half a minute for it.
    let told = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while scratch.sessions() != [(1, 1, 0)] {
        assert!(std::time::Instant::now() < told, "{:?}", scratch.sessions());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn windows_find_their_daemon_after_a_reload() {
    windows_over_a_reload(&[], &[]);
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn windows_over_quic_find_their_daemon_after_a_reload() {
    let addr = free_port();
    windows_over_a_reload(&["--listen-quic", &addr], &["--quic", &addr]);
}
