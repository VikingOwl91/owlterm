//! `owlterm deploy` as it is typed after a build: no `--binary`, and an
//! `ssh` that runs what it is given on this machine.

mod common;

use std::os::unix::fs::PermissionsExt;

use common::Scratch;

#[test]
fn deploy_finds_the_build_without_a_window() {
    #[cfg(feature = "ui")]
    let headless = env!("CARGO_BIN_EXE_owlterm-headless");
    #[cfg(not(feature = "ui"))]
    let headless = env!("CARGO_BIN_EXE_owlterm");

    let scratch = Scratch::new();
    let ssh = scratch.path("fake-ssh");
    // Its arguments: `--`, the host, the command.
    std::fs::write(
        &ssh,
        "#!/bin/sh\nSSH_CONNECTION='192.0.2.7 50000 192.0.2.10 22'\n\
         export SSH_CONNECTION\nexec sh -c \"$3\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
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
