//! Multi-process concurrency regression tests for shared `config.yml` updates.
//!
//! Spawns independent `hotdata` child processes sharing a single
//! `HOTDATA_CONFIG_DIR` against a mock HTTP server and verifies that `config.lock`
//! + atomic writes preserve every process's update without tearing YAML.

use mockito::Server;
use std::path::Path;
use std::process::{Child, Command, Stdio};

struct ChildGuard(Vec<Child>);

impl ChildGuard {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn push(&mut self, child: Child) {
        self.0.push(child);
    }

    fn wait_all(mut self) -> Vec<std::process::Output> {
        let children = std::mem::take(&mut self.0);
        children
            .into_iter()
            .map(|c| c.wait_with_output().expect("wait on child process"))
            .collect()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn base_cmd(config_dir: &Path, server: &Server) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hotdata"));
    cmd.env("HOTDATA_CONFIG_DIR", config_dir)
        .env("HOTDATA_API_URL", server.url())
        .env("HOTDATA_API_KEY", "hd_test_key")
        .env("HOTDATA_NO_UPDATE_CHECK", "1")
        // Keep children off the real home dir (skill auto-update) and any
        // ambient `.env` in the working directory.
        .env("HOME", config_dir)
        .current_dir(config_dir)
        .env_remove("HOTDATA_APP_URL")
        .env_remove("HOTDATA_WORKSPACE")
        .env_remove("HOTDATA_DATABASE")
        .arg("--no-input")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn parse_single_profile(config_dir: &Path) -> yaml_serde::Mapping {
    let path = config_dir.join("config.yml");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    let doc: yaml_serde::Value = yaml_serde::from_str(&raw)
        .unwrap_or_else(|e| panic!("invalid YAML in config.yml ({e}):\n{raw}"));
    let profiles = doc
        .get("profiles")
        .and_then(|v| v.as_mapping())
        .unwrap_or_else(|| panic!("missing profiles mapping in config.yml:\n{raw}"));
    assert_eq!(
        profiles.len(),
        1,
        "expected exactly 1 profile in config.yml, got {}:\n{raw}",
        profiles.len()
    );
    profiles
        .values()
        .next()
        .and_then(|v| v.as_mapping())
        .unwrap_or_else(|| panic!("profile entry is not a mapping:\n{raw}"))
        .clone()
}

#[test]
fn concurrent_processes_databases_use_preserve_all_selections() {
    const WORKERS: usize = 8;
    let dir = tempfile::tempdir().expect("create temp config dir");
    let mut server = Server::new();

    let mocks: Vec<_> = (0..WORKERS)
        .map(|i| {
            let id = format!("db-{i}");
            server
                .mock("GET", format!("/v1/databases/{id}").as_str())
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_body(format!(
                    r#"{{"id":"{id}","name":"{id}","default_catalog":"{id}","default_schema":"main","default_connection_id":"conn_{id}","attachments":[]}}"#
                ))
                .expect(1)
                .create()
        })
        .collect();

    let mut guard = ChildGuard::new();
    for i in 0..WORKERS {
        let child = base_cmd(dir.path(), &server)
            .env("HOTDATA_WORKSPACE", format!("ws-{i}"))
            .args(["databases", "use", &format!("db-{i}")])
            .spawn()
            .expect("spawn hotdata databases use");
        guard.push(child);
    }

    for (i, out) in guard.wait_all().into_iter().enumerate() {
        assert!(
            out.status.success(),
            "worker {i} failed ({})\nstdout: {}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    mocks.iter().for_each(|m| m.assert());

    let profile = parse_single_profile(dir.path());
    let current_dbs = profile
        .get("current_databases")
        .and_then(|v| v.as_mapping())
        .expect("missing current_databases mapping");

    for i in 0..WORKERS {
        let ws = format!("ws-{i}");
        let expected = format!("db-{i}");
        let actual = current_dbs
            .get(yaml_serde::Value::String(ws.clone()))
            .and_then(|v| v.as_str());
        assert_eq!(
            actual,
            Some(expected.as_str()),
            "workspace {ws} lost its database selection"
        );
    }
}

#[test]
fn concurrent_processes_overlapping_workspace_and_database_updates() {
    const DB_WORKERS: usize = 6;
    const WS_WORKERS: usize = 2;
    let dir = tempfile::tempdir().expect("create temp config dir");
    let mut server = Server::new();

    let db_mocks: Vec<_> = (0..DB_WORKERS)
        .map(|i| {
            let id = format!("db-{i}");
            server
                .mock("GET", format!("/v1/databases/{id}").as_str())
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_body(format!(
                    r#"{{"id":"{id}","name":"{id}","default_catalog":"{id}","default_schema":"main","default_connection_id":"conn_{id}","attachments":[]}}"#
                ))
                .expect(1)
                .create()
        })
        .collect();

    let ws_mock = server
        .mock("GET", "/v1/workspaces")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{"ok":true,"workspaces":[{"public_id":"ws-selected","name":"Selected WS","active":true,"favorite":false,"provision_status":"success"}]}"#,
        )
        .expect(WS_WORKERS)
        .create();

    let mut guard = ChildGuard::new();
    for i in 0..DB_WORKERS {
        let child = base_cmd(dir.path(), &server)
            .env("HOTDATA_WORKSPACE", format!("ws-{i}"))
            .args(["databases", "use", &format!("db-{i}")])
            .spawn()
            .expect("spawn hotdata databases use");
        guard.push(child);
    }
    for _ in 0..WS_WORKERS {
        let child = base_cmd(dir.path(), &server)
            .args(["workspaces", "use", "ws-selected"])
            .spawn()
            .expect("spawn hotdata workspaces use");
        guard.push(child);
    }

    for (i, out) in guard.wait_all().into_iter().enumerate() {
        assert!(
            out.status.success(),
            "worker {i} failed ({})\nstdout: {}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    db_mocks.iter().for_each(|m| m.assert());
    ws_mock.assert();

    let profile = parse_single_profile(dir.path());
    let current_ws = profile
        .get("current_workspace")
        .and_then(|v| v.as_mapping())
        .and_then(|m| m.get("public_id"))
        .and_then(|v| v.as_str());
    assert_eq!(current_ws, Some("ws-selected"));

    let current_dbs = profile
        .get("current_databases")
        .and_then(|v| v.as_mapping())
        .expect("missing current_databases mapping");
    for i in 0..DB_WORKERS {
        let ws = format!("ws-{i}");
        let expected = format!("db-{i}");
        let actual = current_dbs
            .get(yaml_serde::Value::String(ws.clone()))
            .and_then(|v| v.as_str());
        assert_eq!(
            actual,
            Some(expected.as_str()),
            "workspace {ws} lost its database selection"
        );
    }
}
