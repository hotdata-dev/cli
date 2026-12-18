//! A closed stdout (`hotdata ... | head -1`) ends the CLI by SIGPIPE, like git
//! and coreutils (the shell reports 141), not a "failed printing to stdout:
//! Broken pipe" panic.
//!
//! Offline: `manage completions` and `manage host list` print without auth or
//! network (the first through clap_complete, the others through `println!`).
//! The pipe's read end is dropped before the binary starts, so its very first
//! write hits EPIPE — no race with the reader.

#![cfg(unix)]

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Stdio};

fn run_with_closed_stdout(args: &[&str]) {
    let dir = tempfile::tempdir().expect("create temp config dir");
    let (reader, writer) = std::io::pipe().expect("create pipe");
    drop(reader);

    let output = Command::new(env!("CARGO_BIN_EXE_hotdata"))
        .env("HOTDATA_CONFIG_DIR", dir.path())
        .env_remove("HOTDATA_API_KEY")
        .env_remove("HOTDATA_WORKSPACE")
        .env_remove("HOTDATA_DATABASE")
        .arg("--no-input")
        .args(args)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .expect("failed to spawn hotdata binary");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
        "`hotdata {}` printed a panic on a closed stdout:\n{stderr}",
        args.join(" "),
    );
    // SIGPIPE is 13 on Linux and macOS.
    assert_eq!(
        output.status.signal(),
        Some(13),
        "`hotdata {}` should be ended by SIGPIPE on a closed stdout ({})\n--- stderr ---\n{stderr}",
        args.join(" "),
        output.status,
    );
}

#[test]
fn completions_into_a_closed_pipe_killed_by_sigpipe() {
    run_with_closed_stdout(&["manage", "completions", "bash"]);
}

#[test]
fn host_list_into_a_closed_pipe_killed_by_sigpipe() {
    run_with_closed_stdout(&["manage", "host", "list"]);
    run_with_closed_stdout(&["manage", "host", "list", "-o", "json"]);
}
