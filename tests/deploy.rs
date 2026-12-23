//! `owlterm deploy` as it is typed after a build: no `--binary`, and an
//! `ssh` that runs what it is given on this machine.

mod common;

use std::os::unix::fs::PermissionsExt;

use common::Scratch;

/// An `ssh` that runs what it is given here, in a home of its own, and says
/// that it reached `server`.
fn fake_ssh(scratch: &Scratch, server: &str) -> std::path::PathBuf {
    let ssh = scratch.path("fake-ssh");
    let home = scratch.path("server-home");
    std::fs::create_dir_all(&home).unwrap();
    // Its arguments: `--`, the host, the command. The daemon there is not
    // the one here: it has another runtime directory.
    let script = format!(
        "#!/bin/sh\nunset OWLTERM_SOCKET XDG_CONFIG_HOME XDG_STATE_HOME XDG_DATA_HOME\n\
         export HOME='{0}' XDG_RUNTIME_DIR='{0}' SHELL=/bin/sh\n\
         export SSH_CONNECTION='192.0.2.7 50000 {server} 22'\nexec sh -c \"$3\"\n",
        home.display()
    );
    std::fs::write(&ssh, script).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    ssh
}

#[test]
fn deploy_finds_the_build_without_a_window() {
    #[cfg(feature = "ui")]
    let headless = env!("CARGO_BIN_EXE_owlterm-headless");
    #[cfg(not(feature = "ui"))]
    let headless = env!("CARGO_BIN_EXE_owlterm");

    let scratch = Scratch::new();
    let ssh = fake_ssh(&scratch, "192.0.2.10");
    let target = scratch.path("server");

    let mut deploy = scratch.owlterm();
    deploy
        .env("OWLTERM_SSH", &ssh)
        .args(["deploy", "server", "--dir"])
        .arg(&target);
    let done = deploy.output().unwrap();
    let printed = String::from_utf8_lossy(&done.stdout);
    let errors = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{printed}{errors}");
    assert!(
        printed.contains("daemon start --listen-quic 192.0.2.10:7271\n"),
        "{printed}"
    );
    assert!(
        std::fs::read(target.join("owlterm")).unwrap() == std::fs::read(headless).unwrap(),
        "something else was copied"
    );
}

/// Both come from one build, with one set of features. The window's
/// libraries must stay out of the one for servers all the same.
#[cfg(all(feature = "ui", target_os = "linux"))]
#[test]
fn the_build_for_servers_links_no_display_library() {
    let links = |binary: &str| {
        let bytes = std::fs::read(binary).unwrap();
        memchr::memmem::find(&bytes, b"libxkbcommon.so").is_some()
    };
    assert!(links(env!("CARGO_BIN_EXE_owlterm")));
    assert!(!links(env!("CARGO_BIN_EXE_owlterm-headless")));
}

/// `owlterm daemon enable` with stand-ins for systemd's programs. Whether
/// the real ones take the unit is not tested here.
#[cfg(target_os = "linux")]
#[test]
fn a_service_starts_the_daemon_and_leaves_one_that_runs() {
    let scratch = Scratch::new();
    let ssh = fake_ssh(&scratch, "192.0.2.10");
    let home = scratch.path("server-home");
    let bin = env!("CARGO_BIN_EXE_owlterm");
    let stand_in = |name: &str, body: &str| {
        let file = scratch.path("bin").join(name);
        std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    stand_in(
        "systemctl",
        &format!(
            "echo \"$*\" >> \"$HOME/asked\"\ncase \"$*\" in\n\
             *is-active*) exec '{bin}' daemon status >/dev/null ;;\n\
             *restart*) exec '{bin}' daemon start --no-quic ;;\nesac"
        ),
    );
    stand_in(
        "loginctl",
        "case \"$*\" in\n*show-user*) cat \"$HOME/linger\" ;;\n\
         *) [ -e \"$HOME/refuses\" ] || echo yes > \"$HOME/linger\" ;;\nesac",
    );
    let path = format!(
        "{}:{}",
        scratch.path("bin").display(),
        std::env::var("PATH").unwrap()
    );
    let there = |action: &str| {
        let done = std::process::Command::new(&ssh)
            .args(["--", "server", &format!("'{bin}' daemon {action}")])
            .env("PATH", &path)
            .output()
            .unwrap();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (
            done.status.success(),
            text(&done.stdout) + &text(&done.stderr),
        )
    };
    let unit = home.join(".config/systemd/user/owlterm.service");

    std::fs::write(home.join("refuses"), "").unwrap();
    let (ok, said) = there("enable --no-quic");
    assert!(
        !ok && said.contains("sudo loginctl enable-linger"),
        "{said}"
    );
    assert!(!unit.exists());
    std::fs::remove_file(home.join("refuses")).unwrap();

    let (ok, said) = there("enable --no-quic --shell /bin/sh");
    assert!(ok && said.contains("daemon listening on"), "{said}");
    let text = std::fs::read_to_string(&unit).unwrap();
    assert!(
        text.contains("'--no-quic' '--shell' '/bin/sh'\"\n"),
        "{text}"
    );
    let asked = || std::fs::read_to_string(home.join("asked")).unwrap();
    assert!(asked().contains("--quiet enable owlterm.service\n"));
    assert_eq!(asked().matches("restart").count(), 1);

    let (ok, said) = there("enable --no-quic");
    assert!(ok && said.contains("daemon already running"), "{said}");
    assert_eq!(asked().matches("restart").count(), 1, "it was restarted");

    let (ok, said) = there("disable");
    assert!(ok && said.contains("The one that runs stays"), "{said}");
    assert!(!unit.exists());
    assert!(!asked().contains(" stop "), "it was stopped");
    let (ok, said) = there("stop");
    assert!(ok, "{said}");
}
