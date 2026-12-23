//! The daemon as `owlterm ctl` meets it: real processes on a socket of
//! their own, without a window. What goes on inside one daemon is tested
//! next to its code; here it is started, reloaded and stopped.

mod common;

use common::{Scratch, eventually, runs};

/// The number a shell prints for `echo TAG-$$-.`: its own pid. The line
/// typed has `$$` where the answer has digits, so only the answer fits,
/// wherever on a line it stands.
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
fn a_shell_answers_what_is_typed() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    assert_eq!(scratch.panes(), [1]);
    scratch.send(1, "echo $((6*7))-ok\\n");
    scratch.shows(1, "42-ok");
}

#[test]
fn panes_split_and_close() {
    let scratch = Scratch::new();
    let daemon = scratch.daemon(&[]);
    scratch.ok(&["ctl", "split", "right"]);
    scratch.ok(&["ctl", "split", "down"]);
    assert_eq!(scratch.panes(), [1, 2, 3]);
    let shells = [1, 2, 3].map(|pane| shell_pid(&scratch, pane, "pid"));
    let mut sorted = shells;
    sorted.sort_unstable();
    assert_eq!(daemon.children(), sorted, "one shell for each pane");

    // The split made last has the focus, and close takes that one.
    scratch.ok(&["ctl", "close"]);
    assert_eq!(scratch.panes(), [1, 2]);
    eventually("the closed pane's shell to end", || {
        (!runs(shells[2])).then_some(())
    });
    // A shell that exits takes its pane along.
    scratch.send(2, "exit\\n");
    eventually("the pane to close", || {
        (scratch.panes() == [1]).then_some(())
    });
    assert!(runs(shells[0]));
}

#[test]
fn shells_go_on_over_two_reloads() {
    let scratch = Scratch::new();
    let daemon = scratch.daemon(&[]);
    let shell = shell_pid(&scratch, 1, "before");
    scratch.ok(&["ctl", "split", "right"]);
    // A loop that reads: what it answers is not what was typed, so it
    // shows that the line reached it and its answer the screen.
    scratch.send(2, "while read line; do echo \"got-$line\"; done\\n");
    scratch.send(2, "first\\n");
    scratch.shows(2, "got-first");
    let children = daemon.children();
    assert_eq!(children.len(), 2);

    for round in ["second", "third"] {
        let said = scratch.ok(&["daemon", "reload"]);
        let pid = format!("pid {},", daemon.pid());
        assert!(said.contains(&pid), "the same process: {said}");
        assert!(said.contains("2 panes"), "{said}");
        assert_eq!(scratch.panes(), [1, 2]);
        assert_eq!(daemon.children(), children);
        // The screens came along, and the programs still read and write.
        scratch.shows(1, &format!("before-{shell}-."));
        scratch.shows(2, "got-first");
        assert_eq!(shell_pid(&scratch, 1, round), shell);
        scratch.send(2, &format!("{round}\\n"));
        scratch.shows(2, &format!("got-{round}"));
    }

    let log = scratch.daemon_log();
    assert_eq!(log.matches("took over 2 panes").count(), 2, "{log}");
    daemon.stop();
    eventually("the shells to end with the daemon", || {
        children.iter().all(|pid| !runs(*pid)).then_some(())
    });
    assert!(!scratch.socket().exists(), "the socket is left behind");
}

/// A daemon that keeps its terminals in another form than the installed
/// owlterm reads. The installed one is the same binary: this daemon is
/// told to say otherwise, which only a debug build can be.
#[cfg(debug_assertions)]
const OTHER_FORM: &[&str] = &["--state-form", "4000"];

#[test]
#[cfg(debug_assertions)]
fn a_reload_into_another_form_is_refused() {
    let scratch = Scratch::new();
    let daemon = scratch.daemon(OTHER_FORM);
    let shell = shell_pid(&scratch, 1, "before");
    let children = daemon.children();

    let refused = scratch.run(&["daemon", "reload"]);
    assert!(!refused.ok, "{}", refused.stdout);
    assert!(
        refused.stderr.contains("another form"),
        "{}",
        refused.stderr
    );
    assert!(refused.stderr.contains("--force"), "{}", refused.stderr);
    // The daemon is what it was: its shell, its screen, and it answers.
    assert_eq!(daemon.children(), children);
    scratch.shows(1, &format!("before-{shell}-."));
    assert_eq!(shell_pid(&scratch, 1, "after"), shell);
    assert!(!scratch.daemon_log().contains("took over"));
}

#[test]
#[cfg(debug_assertions)]
fn a_forced_reload_keeps_the_shells_and_not_their_screens() {
    let scratch = Scratch::new();
    let daemon = scratch.daemon(OTHER_FORM);
    let shell = shell_pid(&scratch, 1, "before");
    let children = daemon.children();

    let said = scratch.ok(&["daemon", "reload", "--force"]);
    assert!(said.contains(&format!("pid {},", daemon.pid())), "{said}");
    assert_eq!(daemon.children(), children);
    // The shell goes on, on a screen that starts again.
    assert_eq!(shell_pid(&scratch, 1, "after"), shell);
    let shown = scratch.dump(1);
    assert!(!shown.contains("before-"), "{shown}");
    let log = scratch.daemon_log();
    assert!(log.contains("its screen is lost"), "{log}");
    // The daemon that took over keeps the form it reads: the next reload
    // needs no force and brings the screen along.
    scratch.ok(&["daemon", "reload"]);
    scratch.shows(1, &format!("after-{shell}-."));
}

#[test]
fn two_starts_at_once_make_one_daemon() {
    let scratch = Scratch::new();
    let start = || {
        let mut cmd = scratch.owlterm();
        cmd.args(["daemon", "start", "--no-quic", "--shell", "/bin/sh"]);
        cmd
    };
    for round in 0..10 {
        let both = [start(), start()]
            .map(|cmd| std::thread::spawn(move || common::finish(cmd, "daemon start")));
        for done in both.map(|starter| starter.join().unwrap()) {
            assert!(done.ok, "round {round}: {}", done.stderr);
        }
        assert_eq!(scratch.panes(), [1], "round {round}");
        // The one that came second may still be on its way out.
        eventually("one daemon to stay", || {
            (scratch.daemons().len() == 1).then_some(())
        });
        scratch.ok(&["daemon", "stop"]);
        eventually("the daemon to leave", || {
            scratch.daemons().is_empty().then_some(())
        });
    }
}

#[test]
fn a_second_start_says_that_its_options_do_not_count() {
    let scratch = Scratch::new();
    let start = ["daemon", "start", "--shell", "/bin/sh", "--listen-quic"];
    let start = |addr: &str| scratch.ok(&[&start[..], &[addr]].concat());
    let first = start("127.0.0.1:0");
    assert!(first.starts_with("daemon listening on"), "{first}");
    let second = start("127.0.0.2:0");
    assert!(second.starts_with("daemon already running on"), "{second}");
    assert!(second.contains("--listen-quic"), "{second}");
    scratch.ok(&["daemon", "stop"]);
}

#[test]
fn a_daemon_starts_again_where_one_stopped() {
    let scratch = Scratch::new();
    for round in 0..10 {
        let started = scratch.run(&["daemon", "start", "--no-quic", "--shell", "/bin/sh"]);
        assert!(started.ok, "round {round}: {}", started.stderr);
        assert_eq!(scratch.panes(), [1], "round {round}");
        scratch.ok(&["daemon", "stop"]);
        // Stopped is answered before the daemon is gone.
        eventually("the daemon to leave", || {
            scratch.daemons().is_empty().then_some(())
        });
        assert!(!scratch.run(&["daemon", "status"]).ok, "round {round}");
        assert!(!scratch.socket().exists(), "round {round}");
    }
}

/// `ctl` over QUIC, on a port nothing else has.
fn over_quic(scratch: &Scratch, addr: &str, args: &[&str]) -> common::Done {
    scratch.run(&[&["ctl", "--quic", addr], args].concat())
}

#[test]
fn quic_answers_again_after_a_reload() {
    let scratch = Scratch::new();
    // Free now; the daemon takes it a moment later.
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let daemon = scratch.daemon(&["--listen-quic", &addr]);
    let shell = shell_pid(&scratch, 1, "before");

    let listed = over_quic(&scratch, &addr, &["list"]);
    assert!(listed.ok, "{}", listed.stderr);
    let token = scratch.socket().with_file_name("quic-token");
    let before = std::fs::read(&token).unwrap();
    scratch.ok(&["daemon", "reload"]);
    // The token is the one from before, for clients that hold it.
    assert_eq!(std::fs::read(&token).unwrap(), before);
    let done = over_quic(
        &scratch,
        &addr,
        &["send", "--pane", "1", "echo $((6*7))-ok\\n"],
    );
    assert!(done.ok, "{}", done.stderr);
    scratch.shows(1, "42-ok");
    let dump = over_quic(&scratch, &addr, &["dump", "--pane", "1"]);
    assert!(
        dump.stdout.contains(&format!("before-{shell}-.")),
        "{}",
        dump.stdout
    );

    // Without the token there is no way in.
    let mut cmd = scratch.owlterm();
    cmd.args(["ctl", "--quic", &addr, "--token", "wrong", "list"]);
    let refused = common::finish(cmd, "ctl with a wrong token");
    assert!(!refused.ok, "{}", refused.stdout);
    drop(daemon);
}

/// An address nothing listens on; a daemon takes it a moment later.
fn free_addr() -> String {
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    free.local_addr().unwrap().to_string()
}

/// The code `owlterm pair` prints on `server`, for `addr`.
fn pairing_code(server: &Scratch, addr: &str) -> String {
    let printed = server.ok(&["pair", "--address", addr]);
    let code = printed
        .lines()
        .find_map(|line| line.trim().strip_prefix("owlterm pair "));
    code.unwrap_or_else(|| panic!("no code: {printed}")).into()
}

#[test]
fn a_paired_computer_gets_in_until_it_is_removed() {
    let (server, laptop, other) = (Scratch::new(), Scratch::new(), Scratch::new());
    let addr = free_addr();
    let daemon = server.daemon(&["--listen-quic", &addr]);
    assert!(!over_quic(&laptop, &addr, &["sessions"]).ok, "not yet");

    let code = pairing_code(&server, &addr);
    laptop.ok(&["pair", &code]);
    let gets_in = |when: &str| {
        let sessions = over_quic(&laptop, &addr, &["sessions"]);
        assert!(sessions.ok, "{when}: {}", sessions.stderr);
    };
    gets_in("after pairing");
    let again = other.run(&["pair", &code]);
    assert!(
        again.stderr.contains("the code was used"),
        "{}",
        again.stderr
    );
    assert!(!over_quic(&other, &addr, &["sessions"]).ok);

    // Neither a reload nor a new daemon ends it.
    server.ok(&["daemon", "reload"]);
    gets_in("after a reload");
    daemon.stop();
    let _daemon = server.daemon(&["--listen-quic", &addr]);
    gets_in("after a restart");

    let listed = server.ok(&["pair", "--list"]);
    assert_eq!(listed.lines().count(), 1, "{listed}");
    let name = listed.split('\t').next().unwrap();
    server.ok(&["pair", "--remove", name]);
    let refused = over_quic(&laptop, &addr, &["sessions"]);
    assert!(refused.stderr.contains("bad token"), "{}", refused.stderr);
    assert!(!server.run(&["pair", "--remove", name]).ok, "gone already");
}

#[test]
fn a_code_is_not_told_to_another_daemon() {
    let (server, stranger, laptop) = (Scratch::new(), Scratch::new(), Scratch::new());
    let (ours, theirs) = (free_addr(), free_addr());
    let _server = server.daemon(&["--listen-quic", &ours]);
    let _stranger = stranger.daemon(&["--listen-quic", &theirs]);
    // The address leads to someone who has another certificate.
    let code = pairing_code(&server, &theirs);
    let refused = laptop.run(&["pair", &code]);
    assert!(
        refused
            .stderr
            .contains("is not the daemon this code is from"),
        "{}",
        refused.stderr
    );
    assert!(!laptop.file("trusted").exists(), "nothing is trusted");

    // Another certificate for a paired address needs a word from the user,
    // and asking for it does not use the code up.
    laptop.ok(&["pair", &pairing_code(&server, &ours)]);
    let trusted = std::fs::read_dir(laptop.file("trusted")).unwrap();
    let cert = trusted
        .map(|file| file.unwrap().path())
        .find(|path| path.extension().is_some_and(|e| e == "der"))
        .unwrap();
    std::fs::write(&cert, b"another").unwrap();
    let code = pairing_code(&server, &ours);
    let refused = laptop.run(&["pair", &code]);
    assert!(refused.stderr.contains("--replace"), "{}", refused.stderr);
    laptop.ok(&["pair", "--replace", &code]);
    assert!(over_quic(&laptop, &ours, &["sessions"]).ok);
}

#[test]
fn doctor_says_why_a_daemon_elsewhere_does_not_let_us_in() {
    let (server, laptop) = (Scratch::new(), Scratch::new());
    let addr = free_addr();
    let daemon = server.daemon(&["--listen-quic", &addr]);
    let finds = |ok: bool, what: &[&str]| {
        let done = laptop.run(&["doctor", "--host", &addr]);
        assert_eq!(done.ok, ok, "{}{}", done.stdout, done.stderr);
        for what in what {
            assert!(done.stdout.contains(what), "no {what:?}: {}", done.stdout);
        }
    };
    finds(false, &["not paired with it", "a daemon answers at"]);
    laptop.ok(&["pair", &pairing_code(&server, &addr)]);
    finds(true, &["lets this computer in"]);

    let listed = server.ok(&["pair", "--list"]);
    server.ok(&["pair", "--remove", listed.split('\t').next().unwrap()]);
    finds(false, &["bad token", "no longer knows this computer"]);

    daemon.stop();
    finds(false, &["nothing listens on UDP port"]);

    for file in ["quic-key.der", "quic-cert.der"] {
        std::fs::remove_file(server.socket().with_file_name(file)).unwrap();
    }
    let _daemon = server.daemon(&["--listen-quic", &addr]);
    finds(false, &["another key", "owlterm pair --replace CODE"]);
}

#[test]
fn there_is_no_code_for_a_daemon_out_of_reach() {
    let scratch = Scratch::new();
    let refused = scratch.run(&["pair"]).stderr;
    assert!(refused.contains("no daemon is running"), "{refused}");
    assert!(
        refused.contains("\n  owlterm daemon start --listen-quic "),
        "{refused}"
    );
    assert!(refused.contains("not a host name"), "{refused}");
    assert!(!refused.contains("Caused by"), "{refused}");
    let daemon = scratch.daemon(&[]);
    let refused = scratch.run(&["pair"]);
    assert!(refused.stderr.contains("over QUIC"), "{}", refused.stderr);
    daemon.stop();
    let _daemon = scratch.daemon(&["--listen-quic", &free_addr()]);
    let refused = scratch.run(&["pair"]);
    assert!(refused.stderr.contains("--address"), "{}", refused.stderr);
    assert!(refused.stderr.contains("daemon stop"), "{}", refused.stderr);
}

/// The steps of docs/remote.md, from a place that has nothing of the
/// daemon's but copies of its certificate and its token. On one machine:
/// what a network between two does to them, this does not show.
#[test]
fn the_remote_guide_works_from_elsewhere() {
    let server = Scratch::new();
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let _daemon = server.daemon(&["--listen-quic", &addr]);
    let shell = shell_pid(&server, 1, "there");

    // scp 'server:/run/user/1000/owlterm/quic-*' .
    let elsewhere = Scratch::new();
    // Not beside the socket of this place, where it would be found unasked.
    let cert = elsewhere.file("home/quic-cert.der");
    std::fs::copy(server.socket().with_file_name("quic-cert.der"), &cert).unwrap();
    let token = std::fs::read_to_string(server.socket().with_file_name("quic-token")).unwrap();
    let ctl = |token: Option<&str>, cert: Option<&std::path::Path>, args: &[&str]| {
        let mut cmd = elsewhere.owlterm();
        cmd.args(["ctl", "--quic", &addr]);
        if let Some(cert) = cert {
            cmd.arg("--cert").arg(cert);
        }
        if let Some(token) = token {
            cmd.env("OWLTERM_TOKEN", token);
        }
        cmd.args(args);
        common::finish(cmd, "ctl from elsewhere")
    };

    let sessions = ctl(Some(token.trim()), Some(&cert), &["sessions"]);
    assert!(sessions.ok, "{}", sessions.stderr);
    assert_eq!(sessions.stdout, server.ok(&["ctl", "sessions"]));
    let dump = ctl(Some(token.trim()), Some(&cert), &["dump", "--pane", "1"]);
    assert!(
        dump.stdout.contains(&format!("there-{shell}-.")),
        "{}",
        dump.stdout
    );

    // The token stays in the environment, as the guide has it exported:
    // what goes to a local daemon has no use for it and works.
    let mut local = server.owlterm();
    local
        .env("OWLTERM_TOKEN", token.trim())
        .args(["ctl", "sessions"]);
    let local = common::finish(local, "ctl sessions");
    assert!(local.ok, "{}", local.stderr);
    // Typed without an address it is a mistake.
    let stray = elsewhere.run(&["ctl", "--token", "x", "sessions"]);
    assert!(stray.stderr.contains("--quic <ADDR>"), "{}", stray.stderr);

    // Neither opens the door alone, nor does a token that is not it.
    for (token, cert) in [
        (None, Some(cert.as_path())),
        (Some(token.trim()), None),
        (Some("not-the-token"), Some(cert.as_path())),
    ] {
        let refused = ctl(token, cert, &["sessions"]);
        assert!(!refused.ok, "{token:?} {cert:?}: {}", refused.stdout);
        assert_eq!(refused.stdout, "", "{token:?} {cert:?}");
    }
}

/// How long a test lets `ctl expect` look in vain before it goes on:
/// some ten looks.
const SOME_LOOKS: std::time::Duration = std::time::Duration::from_millis(500);

#[test]
fn expect_waits_for_what_a_pane_comes_to_show() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    scratch.send(1, "echo $((6*7))-ok\\n");
    scratch.shows(1, "42-ok");

    // Asked before the text is there: it waits, and does not just look.
    let mut waiting = scratch.starts(&["ctl", "expect", "^ready-4.$", "--timeout", "15"]);
    std::thread::sleep(SOME_LOOKS);
    assert!(waiting.runs(), "nothing to find yet");
    // The line typed is none that starts so, and has no digits there.
    scratch.send(1, "echo READY-$((6*7))\\n");
    let found = waiting.ends();
    assert_eq!(found.code, Some(0), "{}", found.stderr);
    assert_eq!(found.stdout, "READY-42\n");
    // What is there already is found at once, in the case it is asked in.
    assert_eq!(scratch.ok(&["ctl", "expect", "READY-4"]), "READY-42\n");
    // Asked from the pane itself, as its shell would run it: what is
    // there is found, but the shell reads nothing meanwhile, so a wait
    // for more is refused at once. Not from another pane.
    let from = |pane: &str, pattern: &str| {
        let mut cmd = scratch.owlterm();
        cmd.args(["ctl", "expect", pattern, "--pane", "1", "--timeout", "1"]);
        cmd.env("OWLTERM_PANE", pane);
        common::finish(cmd, "ctl expect from a pane")
    };
    let own = from("1", "READY-4");
    assert_eq!((own.code, own.stdout.as_str()), (Some(0), "READY-42\n"));
    assert_eq!(own.stderr, "");
    let own = from("1", "never-this");
    assert_eq!(own.code, Some(1), "{}", own.stderr);
    assert!(
        own.stderr
            .contains("pane 1 is the one this command runs in"),
        "{}",
        own.stderr
    );
    assert_eq!(from("2", "never-this").code, Some(124));
    let asked = std::time::Instant::now();
    let done = scratch.run(&["ctl", "expect", "Ready-4", "--timeout", "1"]);
    // In vain: a status of its own, and what the pane shows in its place.
    assert_eq!(done.code, Some(124), "{}", done.stderr);
    assert_eq!(done.stdout, "");
    assert!(done.stderr.contains("pane 1 did not show that in 1 s"));
    assert!(done.stderr.contains("\nREADY-42\n"), "{}", done.stderr);
    let took = asked.elapsed().as_millis();
    assert!(
        (1000..3000).contains(&took),
        "{took} ms for a timeout of 1 s"
    );
}

#[test]
fn expect_says_at_once_what_it_cannot_wait_for() {
    let scratch = Scratch::new();
    // A pattern that is none is told before any daemon is asked: there
    // is none here yet.
    let done = scratch.run(&["ctl", "expect", "a("]);
    assert_eq!(done.code, Some(2), "{}", done.stderr);
    assert!(done.stderr.contains("unclosed group"), "{}", done.stderr);

    let _daemon = scratch.daemon(&[]);
    scratch.ok(&["ctl", "split", "right"]);
    assert_eq!(scratch.panes(), [1, 2]);
    // A pane that is not there fails, and is no wait that ran out.
    let asked = std::time::Instant::now();
    let done = scratch.run(&["ctl", "expect", "x", "--pane", "9", "--timeout", "15"]);
    assert_eq!(done.code, Some(1), "{}", done.stderr);
    assert!(done.stderr.contains("no pane 9"), "{}", done.stderr);
    // And so does one that goes while it is looked at.
    let mut waiting = scratch.starts(&[
        "ctl",
        "expect",
        "never-this",
        "--pane",
        "2",
        "--timeout",
        "15",
    ]);
    std::thread::sleep(SOME_LOOKS);
    assert!(waiting.runs());
    scratch.send(2, "exit\\n");
    let done = waiting.ends();
    assert_eq!(done.code, Some(1), "{}", done.stderr);
    assert!(done.stderr.contains("no pane 2"), "{}", done.stderr);
    // A reload ends a wait as well: the daemon closes its connections.
    let mut waiting = scratch.starts(&["ctl", "expect", "never-this", "--timeout", "15"]);
    std::thread::sleep(SOME_LOOKS);
    assert!(waiting.runs());
    scratch.ok(&["daemon", "reload"]);
    let done = waiting.ends();
    assert_eq!(done.code, Some(1), "{}", done.stderr);
    assert!(done.stderr.contains("reloaded"), "{}", done.stderr);
    assert!(
        asked.elapsed().as_secs() < 10,
        "none of them waited its 15 s"
    );
}

#[test]
fn expect_stays_with_the_pane_it_started_on() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    scratch.ok(&["ctl", "split", "right"]);
    assert_eq!(scratch.focused(), 2);
    // No pane named: the focused one, 2.
    let mut waiting = scratch.starts(&["ctl", "expect", "^(one|two)-42$", "--timeout", "15"]);
    // Long enough for its first look on a machine with much else to do:
    // from that one on the pane is its own.
    std::thread::sleep(4 * SOME_LOOKS);
    // The focus goes to 1, and what is asked for shows there first.
    scratch.ok(&["ctl", "focus", "left"]);
    assert_eq!(scratch.focused(), 1);
    scratch.send(1, "echo one-$((6*7))\\n");
    scratch.shows(1, "one-42");
    std::thread::sleep(SOME_LOOKS);
    assert!(waiting.runs(), "pane 1 is not the one asked about");
    scratch.send(2, "echo two-$((6*7))\\n");
    let found = waiting.ends();
    assert_eq!(found.code, Some(0), "{}", found.stderr);
    assert_eq!(found.stdout, "two-42\n");
}

#[test]
fn wait_for_end_knows_a_pane_that_went() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    scratch.ok(&["ctl", "split", "right"]);
    assert_eq!(scratch.panes(), [1, 2]);
    let end = |pane: &str, timeout: &str| {
        scratch.run(&[
            "ctl",
            "wait-for",
            "end",
            "--pane",
            pane,
            "--timeout",
            timeout,
        ])
    };
    // A pane that never was is no pane that ended.
    let done = end("9", "15");
    assert_eq!(done.code, Some(1), "{}", done.stderr);
    assert!(done.stderr.contains("no pane 9"), "{}", done.stderr);
    // One that lives outlasts a wait with a limit.
    let done = end("2", "1");
    assert_eq!(done.code, Some(124), "{}", done.stderr);
    assert!(
        done.stderr.contains("pane 2 did not end in 1 s"),
        "{}",
        done.stderr
    );

    // Asked from pane 2 itself, whose shell would wait for the wait:
    // refused at once, for its end and for its quiet.
    for what in ["end", "quiet"] {
        let mut own = scratch.owlterm();
        own.args(["ctl", "wait-for", what, "--pane", "2", "--timeout", "15"]);
        own.env("OWLTERM_PANE", "2");
        let done = common::finish(own, "ctl wait-for from a pane");
        assert_eq!(done.code, Some(1), "{what}: {}", done.stderr);
        assert!(
            done.stderr
                .contains("pane 2 is the one this command runs in"),
            "{what}: {}",
            done.stderr
        );
    }
    // From pane 1 it is a wait as any.
    let mut other = scratch.owlterm();
    other.args(["ctl", "wait-for", "end", "--pane", "2", "--timeout", "0.2"]);
    other.env("OWLTERM_PANE", "1");
    let done = common::finish(other, "ctl wait-for from a pane");
    assert_eq!(done.code, Some(124), "{}", done.stderr);

    // Its end ends the wait, and says nothing.
    let mut waiting = scratch.starts(&["ctl", "wait-for", "end", "--pane", "2"]);
    std::thread::sleep(SOME_LOOKS);
    assert!(waiting.runs(), "pane 2 lives");
    scratch.send(2, "exit\\n");
    let done = waiting.ends();
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    assert_eq!((done.stdout.as_str(), done.stderr.as_str()), ("", ""));
    assert_eq!(scratch.panes(), [1]);
    // Asked after it went, the answer is the same: no race to lose. But
    // it says that it did not wait, as a wrong id would end it so too.
    let done = end("2", "15");
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    assert_eq!(done.stderr, "owlterm: pane 2 had ended before\n");
    // But it can't be quiet any more.
    let done = scratch.run(&["ctl", "wait-for", "quiet", "--pane", "2"]);
    assert_eq!(done.code, Some(1), "{}", done.stderr);
    assert!(done.stderr.contains("has ended"), "{}", done.stderr);

    // No pane named is the focused one, and the last pane ends as any.
    let mut waiting = scratch.starts(&["ctl", "wait-for", "end"]);
    std::thread::sleep(SOME_LOOKS);
    assert!(waiting.runs(), "pane 1 lives");
    scratch.send(1, "exit\\n");
    assert_eq!(waiting.ends().code, Some(0));
}

#[test]
fn wait_for_end_tells_a_daemon_that_stops_from_one_that_reloads() {
    let scratch = Scratch::new();
    let started = scratch.run(&["daemon", "start", "--no-quic", "--shell", "/bin/sh"]);
    assert!(started.ok, "{}", started.stderr);
    let mut waiting = scratch.starts(&["ctl", "wait-for", "end", "--pane", "1"]);
    std::thread::sleep(SOME_LOOKS);
    assert!(waiting.runs());
    // A reload closes the connection as well, and the pane lives on:
    // that is no end, and must not pass for one.
    scratch.ok(&["daemon", "reload"]);
    let done = waiting.ends();
    assert_eq!(done.code, Some(1), "{}", done.stderr);
    assert!(done.stderr.contains("reloaded"), "{}", done.stderr);
    assert_eq!(scratch.panes(), [1]);

    let mut waiting = scratch.starts(&["ctl", "wait-for", "end", "--pane", "1"]);
    std::thread::sleep(SOME_LOOKS);
    assert!(waiting.runs());
    // With a daemon that stops its panes go.
    scratch.ok(&["daemon", "stop"]);
    let done = waiting.ends();
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    eventually("the daemon to leave", || {
        scratch.daemons().is_empty().then_some(())
    });
}

#[test]
fn wait_for_quiet_hears_output_the_screen_does_not_show() {
    let scratch = Scratch::new();
    // A quiet longer than the wait is told before any daemon is asked.
    let done = scratch.run(&["ctl", "wait-for", "quiet", "--for", "2", "--timeout", "1"]);
    assert_eq!(done.code, Some(2), "{}", done.stderr);
    assert!(
        done.stderr.contains("not shorter than --timeout"),
        "{}",
        done.stderr
    );

    let _daemon = scratch.daemon(&[]);
    // Three seconds of output that leaves the screen as it is: the
    // cursor to the start of its line, thirty times.
    let asked = std::time::Instant::now();
    let turns = "echo go-$((6*7)); i=0; while [ $i -lt 30 ]; do printf '\\\\r'; sleep 0.1; i=$((i+1)); done\\n";
    scratch.send(1, turns);
    scratch.shows(1, "go-42");
    // While it lasts the pane is not quiet, though nothing moves.
    let done = scratch.run(&["ctl", "wait-for", "quiet", "--for", "0.5", "--timeout", "1"]);
    assert_eq!(done.code, Some(124), "{}", done.stderr);
    assert!(
        done.stderr
            .contains("pane 1 was not quiet for 0.5 s in 1 s"),
        "{}",
        done.stderr
    );
    // And it is quiet a second after the last of it, not before.
    let done = scratch.run(&["ctl", "wait-for", "quiet", "--timeout", "15"]);
    assert_eq!(
        (done.code, done.stdout.as_str()),
        (Some(0), ""),
        "{}",
        done.stderr
    );
    let took = asked.elapsed().as_millis();
    assert!(
        took >= 3800,
        "quiet after {took} ms of 3 s of output and 1 s"
    );
}

#[test]
fn sessions_are_ended_by_number() {
    let scratch = Scratch::new();
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let _daemon = scratch.daemon(&["--listen-quic", &addr]);
    let first = shell_pid(&scratch, 1, "first");

    // At its prompt, in the directory it went to.
    std::fs::create_dir(scratch.file("home/notes")).unwrap();
    scratch.send(1, "cd ~/notes; echo $((6*7))-there\\n");
    scratch.shows(1, "42-there");
    let list = scratch.ok(&["ctl", "sessions"]);
    assert!(list.contains("sh in ~/notes"), "{list}");
    assert_eq!(over_quic(&scratch, &addr, &["sessions"]).stdout, list);

    // At work: kept, and it says by what.
    scratch.send(1, "sleep 600\\n");
    eventually("the program to be listed", || {
        let list = scratch.ok(&["ctl", "sessions"]);
        list.contains("sleep 600 in ~/notes").then_some(())
    });
    for kept in [
        scratch.run(&["ctl", "end", "1"]),
        over_quic(&scratch, &addr, &["end", "1"]),
    ] {
        assert_eq!(kept.code, Some(1), "{}", kept.stderr);
        assert!(kept.stderr.contains("sleep 600"), "{}", kept.stderr);
        assert!(kept.stderr.contains("--force"), "{}", kept.stderr);
        assert_eq!(kept.stdout, "");
    }
    // Of all that are detached, that is no failure.
    let kept = scratch.run(&["ctl", "end", "--detached"]);
    assert_eq!(kept.code, Some(0), "{}", kept.stderr);
    assert!(kept.stderr.contains("kept 1"), "{}", kept.stderr);
    assert!(runs(first));

    // Stopped, a job is still there.
    scratch.ok(&["ctl", "send", "\u{1a}"]);
    scratch.send(1, "echo $((6*7))-stopped\\n");
    scratch.shows(1, "42-stopped");
    assert_eq!(scratch.run(&["ctl", "end", "1"]).code, Some(1));
    scratch.send(1, "kill -9 %1; wait; echo $((6*7))-gone\\n");
    scratch.shows(1, "42-gone");
    eventually("the job to be gone", || {
        let list = scratch.ok(&["ctl", "sessions"]);
        (!list.contains("sleep")).then_some(())
    });

    // One that is there and one that is not: said of each.
    let some = over_quic(&scratch, &addr, &["end", "9", "1", "1"]);
    assert_eq!(some.code, Some(1));
    // On macOS /bin/sh becomes bash.
    let shells = ["sh", "bash"].map(|sh| format!("ended 1: {sh} in ~/notes\n"));
    assert!(shells.contains(&some.stdout), "{}", some.stdout);
    assert_eq!(some.stderr, "owlterm: no session 9\n");
    eventually("its shell to end", || (!runs(first)).then_some(()));
    assert_eq!(scratch.ok(&["ctl", "sessions"]), "");
    let none = scratch.ok(&["ctl", "end", "--detached"]);
    assert_eq!(none, "no detached sessions\n");
    assert!(!scratch.run(&["ctl", "end"]).ok, "nothing named");
}

#[test]
fn force_ends_what_runs() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let shell = shell_pid(&scratch, 1, "pid");
    scratch.send(1, "sleep 600\\n");
    eventually("the program to be listed", || {
        let list = scratch.ok(&["ctl", "sessions"]);
        list.contains("sleep 600").then_some(())
    });
    let ended = scratch.ok(&["ctl", "end", "--detached", "--force"]);
    assert!(ended.starts_with("ended 1: sleep 600 in "), "{ended}");
    eventually("its shell to end", || (!runs(shell)).then_some(()));
}
