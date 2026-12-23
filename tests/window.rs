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

#![cfg(all(feature = "ui", target_os = "linux"))]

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
    hears_at_once(&scratch);
}

/// The daemon hears from the window that it went, at once. Unheard, it
/// would take the silence of half a minute for it.
fn hears_at_once(scratch: &Scratch) {
    let told = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while scratch.sessions() != [(1, 1, 0)] {
        assert!(std::time::Instant::now() < told, "{:?}", scratch.sessions());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// A window over QUIC whose compositor goes, after `reloads` of its
/// daemon: it has no way to go on, and says so to the daemon it has now.
fn a_window_without_its_display(reloads: u32) {
    let scratch = Scratch::new();
    let addr = free_port();
    let _daemon = scratch.daemon(&["--listen-quic", &addr]);
    let display = scratch.display();
    let mut window = display.window(&["ui", "--no-spawn", "--quic", &addr]);
    scratch.has_sessions(&[(1, 1, 1)]);
    for _ in 0..reloads {
        scratch.ok(&["daemon", "reload"]);
        eventually("the window to be back", || {
            assert!(window.runs(), "the window left: {}", window.log());
            (scratch.sessions() == [(1, 1, 1)]).then_some(())
        });
    }
    drop(display);
    assert!(!window.ends_well(), "{}", window.log());
    hears_at_once(&scratch);
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_over_quic_says_that_its_display_went() {
    a_window_without_its_display(0);
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_over_quic_says_so_to_the_daemon_after_a_reload() {
    a_window_without_its_display(1);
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

/// The first line the pane shows, once it is one that `fits`.
fn top(scratch: &Scratch, fits: impl Fn(&str) -> bool) -> String {
    eventually("the view to move", || {
        let shown = scratch.dump(1);
        let first = shown.lines().next().unwrap_or_default();
        fits(first).then(|| first.to_owned())
    })
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn the_history_scrolls_from_the_keyboard() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.typing();
    let (_, rows) = scratch.size(1);

    scratch.send(1, "seq 1 500\\n");
    scratch.shows(1, "500");
    // The last number, the prompt below it, and the rest of the rows above.
    let number = |line: &str| line.parse::<u32>().ok();
    let bottom = 500 - (rows - 2);
    assert_eq!(
        top(&scratch, |line| number(line).is_some()),
        bottom.to_string()
    );

    display.presses(&["shift"], "Prior");
    let up = top(&scratch, |line| number(line).is_some_and(|n| n < bottom));
    let up = number(&up).unwrap();
    assert!(up >= bottom - rows, "a page up went from {bottom} to {up}");
    display.presses(&["shift"], "Next");
    top(&scratch, |line| number(line) == Some(bottom));

    // To the start of the history, where the command still stands.
    display.presses(&["shift"], "Home");
    scratch.shows(1, "$ seq 1 500");
    assert!(scratch.dump(1).lines().all(|line| line != "500"));
    display.presses(&["shift"], "End");
    top(&scratch, |line| number(line) == Some(bottom));

    // Typing brings a scrolled view back down, and goes to the shell.
    display.presses(&["shift"], "Home");
    scratch.shows(1, "$ seq 1 500");
    display.types("echo $((6*7))-ok");
    display.presses(&[], "Return");
    scratch.shows(1, "42-ok");
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_search_goes_through_the_history() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.typing();

    // 300 lines, two of them to find, both far above the view.
    let lines = "i=0; while [ $i -lt 300 ]; do i=$((i+1)); \
                 case $i in 20|150) echo find-$i-me;; *) echo line-$i;; esac; done";
    scratch.send(1, &format!("{lines}\\n"));
    scratch.shows(1, "line-300");
    assert!(!scratch.dump(1).contains("find-150-me"));

    // Backward from the bottom: the nearer one first, as it is typed.
    display.presses(&["ctrl", "shift"], "b");
    display.types("find-.*-me");
    scratch.shows(1, "find-150-me");
    assert!(!scratch.dump(1).contains("line-300"));
    display.presses(&[], "Return");
    scratch.shows(1, "find-20-me");
    display.presses(&["shift"], "Return");
    scratch.shows(1, "find-150-me");

    // Out of the search the keys are the shell's again.
    display.presses(&[], "Escape");
    display.types("echo $((6*7))-ok");
    display.presses(&[], "Return");
    scratch.shows(1, "42-ok");
    assert!(
        !scratch.dump(1).contains("find-.*-me"),
        "the query was typed into the shell"
    );
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_changed_config_reaches_the_window() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.typing();
    let config = scratch.file("config/owlterm/config.toml");
    let write = |text: &str| std::fs::write(&config, text).unwrap();
    let size = |fits: &dyn Fn((u32, u32)) -> bool| {
        eventually("the window to follow its config", || {
            Some(scratch.size(1)).filter(|size| fits(*size))
        })
    };
    let (cols, rows) = scratch.size(1);

    // A file where there was none, in a directory made for it: larger
    // letters, so fewer of them.
    std::fs::create_dir(config.parent().unwrap()).unwrap();
    write("[font]\nsize = 32\n");
    let large = size(&|(c, r)| c < cols && r < rows);

    // A mistake keeps the settings in use and puts a message on a line
    // of its own at the top.
    write("[font]\nsize = 32\nfamliy = \"x\"\n");
    assert_eq!(size(&|(_, r)| r < large.1), (large.0, large.1 - 1));
    // Ctrl+Shift+Esc takes the message away, and the shell hears nothing.
    display.presses(&["ctrl", "shift"], "Escape");
    assert_eq!(size(&|(_, r)| r == large.1), large);

    // The message comes back with the next mistake and goes with the fix.
    write("[font]\nsize = 32\nfamliy = \"y\"\n");
    size(&|(_, r)| r == large.1 - 1);
    write("[font]\nsize = 32\n");
    assert_eq!(size(&|(_, r)| r == large.1), large);

    // Without the file the window is as it started.
    std::fs::remove_file(&config).unwrap();
    assert_eq!(size(&|(c, _)| c == cols), (cols, rows));
    display.types("echo $((6*7))-ok");
    display.presses(&[], "Return");
    scratch.shows(1, "42-ok");
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn vi_mode_copies_what_a_paste_brings_back() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.typing();
    // The answer has digits where the typed line has the sum.
    scratch.send(1, "echo zebra-$((6*7))\\n");
    scratch.shows(1, "zebra-42");

    // In vi mode the keys are owlterm's: back to the answer, to its
    // end, copied, and out again.
    display.presses(&["ctrl", "shift"], "space");
    display.types("?zebra-4");
    display.presses(&[], "Return");
    display.types("vEyi");
    // None of that was for the shell, and what was copied comes back.
    display.types("echo got-");
    scratch.shows(1, "$ echo got-");
    // The copy comes to the window from the daemon, the paste from the
    // keyboard: wtype is quicker than a hand, and a paste that overtook
    // the copy brings nothing. Then once more.
    eventually("the paste", || {
        display.presses(&["ctrl", "shift"], "v");
        let pasted = std::time::Instant::now();
        while pasted.elapsed() < std::time::Duration::from_secs(1) {
            if scratch.dump(1).contains("$ echo got-z") {
                return Some(());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    });
    scratch.shows(1, "$ echo got-zebra-42");
    display.presses(&[], "Return");
    scratch.line(1, |line| (line == "got-zebra-42").then_some(()));
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn o_in_vi_mode_opens_the_link_at_its_cursor() {
    let scratch = Scratch::new();
    let asked = scratch.xdg_open();
    let opened = || std::fs::read_to_string(&asked).unwrap_or_default();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.typing();
    let (cols, rows) = scratch.size(1);
    // An address in the text, and text a program made a link to a file.
    scratch.send(1, "echo see https://example.com/$((6*7)) there\\n");
    scratch.shows(1, "see https://example.com/42 there");
    let file = "printf '\\\\033]8;;file:///etc/hostname\\\\033\\\\\\\\hidden-%d\\\\033]8;;\\\\033\\\\\\\\ end\\\\n' 42\\n";
    scratch.send(1, file);
    scratch.shows(1, "hidden-42 end");

    // In vi mode, back to the address: o opens it, with no pointer.
    display.presses(&["ctrl", "shift"], "space");
    display.types("?example.com/4");
    display.presses(&[], "Return");
    display.types("o");
    eventually("the link to open", || {
        (opened() == "https://example.com/42\n").then_some(())
    });
    // At the start of that line is no link. And one to a file opens as
    // little as with a click: the window says so, on a line at its top.
    display.types("0o");
    display.types("/hidden-4");
    display.presses(&[], "Return");
    display.types("o");
    eventually("the message", || {
        (scratch.size(1) == (cols, rows - 1)).then_some(())
    });
    // Out of vi mode an o is a letter for the shell again.
    display.types("i");
    display.types("echo $((6*7))-o\n");
    scratch.shows(1, "42-o");
    assert_eq!(opened(), "https://example.com/42\n");
}

/// A new window on a daemon over QUIC tells how many sessions were left
/// there. One that opens a session again does not.
#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_new_window_over_quic_tells_of_detached_sessions() {
    let scratch = Scratch::new();
    let addr = free_port();
    let _daemon = scratch.daemon(&["--listen-quic", &addr]);
    let display = scratch.display();
    let first = display.window(&["ui", "--no-spawn"]);
    scratch.has_sessions(&[(1, 1, 1)]);
    first.close();
    scratch.has_sessions(&[(1, 1, 0)]);
    let new = display.window(&["ui", "--no-spawn", "--quic", &addr]);
    eventually("the window to tell of the session left", || {
        new.log().contains("1 detached session").then_some(())
    });
    scratch.has_sessions(&[(1, 1, 0), (2, 1, 1)]);
    let back = display.window(&["attach", "--quic", &addr, "1"]);
    scratch.has_sessions(&[(1, 1, 1), (2, 1, 1)]);
    assert!(!back.log().contains("detached"), "{}", back.log());
}

/// The windows of docs/remote.md: from a place that has copies of the
/// daemon's certificate and token, and a compositor of its own.
#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn windows_from_elsewhere_show_the_sessions_of_a_daemon() {
    let server = Scratch::new();
    let addr = free_port();
    let _daemon = server.daemon(&["--listen-quic", &addr]);
    server.send(1, "echo $((6*7))-there\\n");
    server.shows(1, "42-there");
    let elsewhere = Scratch::new();
    let cert = elsewhere.file("home/quic-cert.der");
    std::fs::copy(server.socket().with_file_name("quic-cert.der"), &cert).unwrap();
    let token = std::fs::read_to_string(server.socket().with_file_name("quic-token")).unwrap();
    let from_there = ["--quic", &addr, "--cert", cert.to_str().unwrap()];
    // Exported, as the guide has it.
    let token = [("OWLTERM_TOKEN", token.trim())];
    let display = elsewhere.display();

    // One that attaches shows the session that runs there.
    let mut old = display.window_with(&token, &[&["attach"], &from_there[..], &["1"]].concat());
    eventually("a window on the first session", || {
        assert!(old.runs(), "{}", old.log());
        (server.sessions() == [(1, 1, 1)]).then_some(())
    });
    // One without gets a session of its own, with a new shell.
    let mut new = display.window_with(&token, &from_there);
    eventually("a second session", || {
        assert!(new.runs(), "{}", new.log());
        (server.sessions() == [(1, 1, 1), (2, 1, 1)]).then_some(())
    });
    // It has the keyboard, and its keys reach its shell over there.
    eventually("keys to reach the shell there", || {
        display.types("echo $((7*7))-typed");
        display.presses(&[], "Return");
        let since = std::time::Instant::now();
        while since.elapsed() < std::time::Duration::from_secs(1) {
            if server.dump(2).contains("49-typed") {
                return Some(());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    });
    // No daemon was started in this place for them.
    assert!(!elsewhere.socket().exists());
}

/// `owlterm --quic` typed in a window: that window shows the daemon there,
/// and its own session again afterwards.
#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_shows_a_daemon_elsewhere_and_comes_back() {
    let server = Scratch::new();
    let addr = free_port();
    let _there = server.daemon(&["--listen-quic", &addr]);
    let home = Scratch::new();
    let _here = home.daemon(&[]);
    let display = home.display();
    let mut window = display.typing();
    let shell = shell_pid(&home, 1, "before");
    let file = |name| server.socket().with_file_name(name);
    let token = std::fs::read_to_string(file("quic-token")).unwrap();
    // The shell has no display to open a window on: nothing but this window
    // can show what it asks for.
    let go = |command: &str, place: &str| {
        let line = format!(
            "OWLTERM_TOKEN={} {} --socket {} {command} --quic {place} --cert {}\\n",
            token.trim(),
            env!("CARGO_BIN_EXE_owlterm"),
            home.socket().display(),
            file("quic-cert.der").display(),
        );
        home.send(1, &line);
    };

    // The first takes the session the daemon there started with.
    go("", &addr);
    server.has_sessions(&[(1, 1, 1)]);
    display.reaches_in(&server, 1);
    // Its session here still counts as shown.
    home.has_sessions(&[(1, 1, 1)]);
    // The shell there ends, and the window is back at the one here.
    display.types("exit");
    display.presses(&[], "Return");
    server.has_sessions(&[]);
    display.reaches(1);
    assert_eq!(shell_pid(&home, 1, "after"), shell);

    // Left with the shortcut, the session there goes on without a window.
    go("", &addr);
    server.has_sessions(&[(2, 1, 1)]);
    display.reaches_in(&server, 2);
    display.presses(&["ctrl", "shift"], "d");
    server.has_sessions(&[(2, 1, 0)]);
    display.reaches(1);
    assert!(!window.log().contains("detached"), "{}", window.log());

    // One more there tells of it, on the way in and only then.
    go("", &addr);
    server.has_sessions(&[(2, 1, 0), (3, 1, 1)]);
    eventually("the window to tell of the session left", || {
        window.log().contains("1 detached session").then_some(())
    });
    display.reaches_in(&server, 3);
    display.types("exit");
    display.presses(&[], "Return");
    server.has_sessions(&[(2, 1, 0)]);
    display.reaches(1);

    // And attach shows that one, by the name `owlterm setup` keeps.
    std::fs::write(home.file("hosts"), format!("{addr} homeserver\n")).unwrap();
    go("attach", "homeserver");
    server.has_sessions(&[(2, 1, 1)]);
    display.reaches_in(&server, 2);
    // Closed there, the window leaves both sessions behind.
    assert!(window.runs(), "{}", window.log());
    window.close();
    home.has_sessions(&[(1, 1, 0)]);
    assert!(runs(shell));
}

/// After an update and `daemon reload` the installed owlterm goes on for an
/// open window: `window` ends well, and one process of it is there instead.
fn updates(scratch: &Scratch, window: &mut common::Window) -> u32 {
    assert!(window.ends_well(), "{}", window.log());
    let updated = scratch.updated();
    assert_eq!(updated.len(), 1, "{updated:?}: {}", window.log());
    updated[0]
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_goes_on_with_the_installed_owlterm() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    scratch.installs();
    let display = scratch.display();
    let mut window = display.installed(&["ui", "--no-spawn", "--font-size", "30"]);
    scratch.has_sessions(&[(1, 1, 1)]);
    display.reaches(1);
    let size = scratch.size(1);
    let shell = shell_pid(&scratch, 1, "before");
    // Copied in the old window, for the clipboard to hold.
    scratch.send(
        1,
        "printf '\\033]52;c;emVicmE=\\007'; echo $((6*7))-copied\\n",
    );
    scratch.shows(1, "42-copied");

    // The same program is no update: the window stays.
    scratch.ok(&["daemon", "reload"]);
    scratch.has_sessions(&[(1, 1, 1)]);
    display.reaches(1);
    assert!(window.runs(), "{}", window.log());

    scratch.installs();
    scratch.ok(&["daemon", "reload"]);
    let new = updates(&scratch, &mut window);
    scratch.has_sessions(&[(1, 1, 1)]);
    display.reaches(1);
    assert_eq!(shell_pid(&scratch, 1, "after"), shell);
    assert_eq!(scratch.size(1), size, "the font size was not kept");
    display.types("echo got-");
    scratch.shows(1, "$ echo got-");
    display.presses(&["ctrl", "shift"], "v");
    scratch.shows(1, "$ echo got-zebra");
    display.presses(&[], "Return");

    // And the next update finds the window that came of this one.
    scratch.installs();
    scratch.ok(&["daemon", "reload"]);
    eventually("the second update", || {
        let updated = scratch.updated();
        (updated.len() == 1 && updated[0] != new).then_some(())
    });
    scratch.has_sessions(&[(1, 1, 1)]);
    display.reaches(1);
    assert_eq!(shell_pid(&scratch, 1, "again"), shell);
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_stays_when_the_installed_owlterm_does_not_start() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    scratch.installs();
    let display = scratch.display();
    let mut window = display.installed(&["ui", "--no-spawn"]);
    scratch.has_sessions(&[(1, 1, 1)]);
    display.reaches(1);
    let (cols, rows) = scratch.size(1);
    scratch.installs_file("/bin/false".as_ref());
    scratch.ok(&["daemon", "reload"]);
    // It says so on a line at its top, and goes on.
    eventually("the message", || {
        (scratch.size(1) == (cols, rows - 1)).then_some(())
    });
    assert!(window.log().contains("Not updated"), "{}", window.log());
    display.reaches(1);
    assert!(window.runs(), "{}", window.log());

    // The next one that works is taken.
    scratch.installs();
    scratch.ok(&["daemon", "reload"]);
    updates(&scratch, &mut window);
    scratch.has_sessions(&[(1, 1, 1)]);
    display.reaches(1);
}

/// A window that shows a daemon elsewhere, with its session here behind it:
/// both are there after the update, whichever daemon reloads.
#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_on_a_visit_is_still_there_after_an_update() {
    for reloads_here in [true, false] {
        let server = Scratch::new();
        let addr = free_port();
        let _there = server.daemon(&["--listen-quic", &addr]);
        let home = Scratch::new();
        let _here = home.daemon(&[]);
        home.installs();
        let display = home.display();
        let mut window = display.installed(&["ui", "--no-spawn"]);
        home.has_sessions(&[(1, 1, 1)]);
        display.reaches(1);
        let shell = shell_pid(&home, 1, "before");
        let file = |name| server.socket().with_file_name(name);
        let token = std::fs::read_to_string(file("quic-token")).unwrap();
        let line = format!(
            "OWLTERM_TOKEN={} {} --socket {} --quic {addr} --cert {}\\n",
            token.trim(),
            env!("CARGO_BIN_EXE_owlterm"),
            home.socket().display(),
            file("quic-cert.der").display(),
        );
        home.send(1, &line);
        server.has_sessions(&[(1, 1, 1)]);
        display.reaches_in(&server, 1);

        home.installs();
        let reloads = if reloads_here { &home } else { &server };
        reloads.ok(&["daemon", "reload"]);
        updates(&home, &mut window);
        server.has_sessions(&[(1, 1, 1)]);
        home.has_sessions(&[(1, 1, 1)]);
        display.reaches_in(&server, 1);
        // Back to the session here, with the shell it had.
        display.presses(&["ctrl", "shift"], "d");
        server.has_sessions(&[(1, 1, 0)]);
        display.reaches(1);
        assert_eq!(shell_pid(&home, 1, "after"), shell);
    }
}
