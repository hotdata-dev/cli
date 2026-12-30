use std::process::Command;

fn hotdata() -> Command {
    Command::new(env!("CARGO_BIN_EXE_hotdata"))
}

// --- workspace env lock tests ---
//
// `resolve_workspace` refuses to let a `--workspace-id`/`-w` flag override a
// workspace pinned by the HOTDATA_WORKSPACE env var. That check runs before
// any auth or network I/O, so any workspace-scoped subcommand exercises it;
// we use `search list` here.

#[test]
fn workspace_env_blocks_conflicting_flag() {
    let output = hotdata()
        .args(["search", "list", "-w", "other-ws"])
        .env("HOTDATA_WORKSPACE", "locked-ws")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("locked by HOTDATA_WORKSPACE"),
        "stderr: {stderr}"
    );
}

#[test]
fn workspace_env_allows_matching_flag() {
    // When the flag matches the env var, no workspace conflict error.
    // Will fail later on auth, but should NOT fail on the workspace lock.
    let output = hotdata()
        .args(["search", "list", "-w", "ws-1"])
        .env("HOTDATA_WORKSPACE", "ws-1")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("locked by HOTDATA_WORKSPACE"),
        "unexpected workspace lock error: {stderr}"
    );
}

// --- HOTDATA_DATABASE resolution ---
//
// Commands that fall back to "the current database" when no -d/--database is
// given must resolve it as: flag > HOTDATA_DATABASE > saved (`databases use`).
// These drive the real binary against a mock server and check which database
// each invocation addresses.

mod database_env {
    use mockito::{Matcher, Mock, Server};
    use std::path::Path;
    use std::process::{Command, Output};

    fn hotdata(config_dir: &Path, server: &Server) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hotdata"));
        cmd.env("HOTDATA_CONFIG_DIR", config_dir)
            .env("HOTDATA_API_URL", server.url())
            .env("HOTDATA_API_KEY", "hd_test_key")
            .env("HOTDATA_WORKSPACE", "ws_test")
            .env("HOTDATA_NO_UPDATE_CHECK", "1")
            // Keep children off the real home dir (skill auto-update) and any
            // ambient `.env` in the working directory.
            .env("HOME", config_dir)
            .current_dir(config_dir)
            .env_remove("HOTDATA_APP_URL")
            .env_remove("HOTDATA_DATABASE")
            .arg("--no-input");
        cmd
    }

    fn assert_ok(o: &Output) {
        assert!(
            o.status.success(),
            "failed: {}\nstdout: {}\nstderr: {}",
            o.status,
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }

    /// `GET /v1/databases/{id}` for a database whose connection is `conn_{id}`.
    fn database(server: &mut Server, id: &str) -> Mock {
        server
            .mock("GET", format!("/v1/databases/{id}").as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"id":"{id}","name":"{id}","default_catalog":"{id}","default_schema":"main","default_connection_id":"conn_{id}","attachments":[]}}"#
            ))
    }

    /// The table listing for `id`'s connection; the table is named after it.
    fn tables(server: &mut Server, id: &str) -> Mock {
        server
            .mock("GET", "/v1/information_schema")
            .match_query(Matcher::UrlEncoded(
                "connection_id".into(),
                format!("conn_{id}"),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"count":1,"limit":1000,"tables":[{{"connection":"{id}","schema":"main","table":"t_{id}","synced":true,"partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical","last_sync":null}}],"has_more":false,"next_cursor":null}}"#
            ))
    }

    /// The workspace-wide listing (no connection_id) — must not be hit when a
    /// database is addressable.
    fn workspace_tables(server: &mut Server) -> Mock {
        server
            .mock("GET", "/v1/information_schema")
            .match_query(Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":0,"limit":1000,"tables":[],"has_more":false,"next_cursor":null}"#,
            )
    }

    fn table_names(o: &Output) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_slice(&o.stdout)
            .unwrap_or_else(|e| panic!("bad json ({e}): {}", String::from_utf8_lossy(&o.stdout)));
        let rows = v
            .as_array()
            .or_else(|| v["tables"].as_array())
            .unwrap_or_else(|| panic!("unexpected shape: {v}"));
        rows.iter()
            .map(|t| t["table"].as_str().unwrap().to_string())
            .collect()
    }

    /// Save `id` as the current database the way a user would.
    fn use_database(dir: &Path, server: &mut Server, id: &str) {
        let m = database(server, id).expect_at_least(1).create();
        assert_ok(
            &hotdata(dir, server)
                .args(["databases", "use", id])
                .output()
                .unwrap(),
        );
        m.remove();
    }

    #[test]
    fn tables_list_honors_env_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let db = database(&mut server, "db_env").expect_at_least(1).create();
        let scoped = tables(&mut server, "db_env").expect(1).create();
        let wide = workspace_tables(&mut server).expect(0).create();

        let out = hotdata(dir.path(), &server)
            .env("HOTDATA_DATABASE", "db_env")
            .args(["databases", "tables", "list", "-o", "json"])
            .output()
            .unwrap();
        assert_ok(&out);
        assert_eq!(table_names(&out), vec!["t_db_env"]);
        db.assert();
        scoped.assert();
        wide.assert();
    }

    #[test]
    fn tables_list_env_wins_over_saved_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        use_database(dir.path(), &mut server, "db_saved");
        let _env_db = database(&mut server, "db_env").create();
        let env_tables = tables(&mut server, "db_env").expect(1).create();
        let saved_tables = tables(&mut server, "db_saved").expect(0).create();

        let out = hotdata(dir.path(), &server)
            .env("HOTDATA_DATABASE", "db_env")
            .args(["databases", "tables", "list", "-o", "json"])
            .output()
            .unwrap();
        assert_ok(&out);
        assert_eq!(table_names(&out), vec!["t_db_env"]);
        env_tables.assert();
        saved_tables.assert();
    }

    #[test]
    fn tables_list_flag_wins_over_env_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let _flag_db = database(&mut server, "db_flag").create();
        let flag_tables = tables(&mut server, "db_flag").expect(1).create();
        let env_tables = tables(&mut server, "db_env").expect(0).create();

        let out = hotdata(dir.path(), &server)
            .env("HOTDATA_DATABASE", "db_env")
            .args(["databases", "tables", "list", "-d", "db_flag", "-o", "json"])
            .output()
            .unwrap();
        assert_ok(&out);
        assert_eq!(table_names(&out), vec!["t_db_flag"]);
        flag_tables.assert();
        env_tables.assert();
    }

    #[test]
    fn tables_list_without_env_uses_saved_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        use_database(dir.path(), &mut server, "db_saved");
        let _saved_db = database(&mut server, "db_saved").create();
        let saved_tables = tables(&mut server, "db_saved").expect(1).create();

        let out = hotdata(dir.path(), &server)
            .args(["databases", "tables", "list", "-o", "json"])
            .output()
            .unwrap();
        assert_ok(&out);
        assert_eq!(table_names(&out), vec!["t_db_saved"]);
        saved_tables.assert();
    }

    #[test]
    fn tables_list_without_any_database_lists_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let wide = workspace_tables(&mut server).expect(1).create();

        let out = hotdata(dir.path(), &server)
            .args(["databases", "tables", "list", "-o", "json"])
            .output()
            .unwrap();
        assert_ok(&out);
        wide.assert();
    }

    #[test]
    fn context_list_honors_env_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let ctx = server
            .mock("GET", "/v1/databases/db_env/context")
            .match_query(Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"contexts":[]}"#)
            .expect(1)
            .create();

        let out = hotdata(dir.path(), &server)
            .env("HOTDATA_DATABASE", "db_env")
            .args(["databases", "context", "list", "-o", "json"])
            .output()
            .unwrap();
        // Only the addressed database matters here, not the response shape.
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("no current database"), "stderr: {stderr}");
        ctx.assert();
    }

    #[test]
    fn lineage_honors_env_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let db = database(&mut server, "db_env").expect_at_least(1).create();

        let out = hotdata(dir.path(), &server)
            .env("HOTDATA_DATABASE", "db_env")
            .args(["databases", "lineage", "-o", "json"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("no current database"), "stderr: {stderr}");
        db.assert();
    }

    #[test]
    fn search_show_honors_env_database() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let db = database(&mut server, "db_env").expect_at_least(1).create();

        let out = hotdata(dir.path(), &server)
            .env("HOTDATA_DATABASE", "db_env")
            .args(["search", "show", "idx"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("no database"), "stderr: {stderr}");
        db.assert();
    }

    #[test]
    fn databases_use_fails_when_locked_by_env() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::new();

        let out = hotdata(dir.path(), &server)
            .env("HOTDATA_DATABASE", "db_locked")
            .args(["databases", "use", "db_other"])
            .output()
            .unwrap();

        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("locked by HOTDATA_DATABASE"),
            "stderr: {stderr}"
        );
        assert!(
            stderr.contains("Unset HOTDATA_DATABASE"),
            "stderr: {stderr}"
        );
        assert!(
            !dir.path().join("config.yml").exists(),
            "locked `databases use` must not write config.yml"
        );
    }

    #[test]
    fn databases_unset_fails_when_locked_by_env() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        use_database(dir.path(), &mut server, "db_saved");
        let before = std::fs::read_to_string(dir.path().join("config.yml")).unwrap();

        let out = hotdata(dir.path(), &server)
            .env("HOTDATA_DATABASE", "db_locked")
            .args(["databases", "unset"])
            .output()
            .unwrap();

        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("locked by HOTDATA_DATABASE"),
            "stderr: {stderr}"
        );
        let after = std::fs::read_to_string(dir.path().join("config.yml")).unwrap();
        assert_eq!(
            before, after,
            "locked `databases unset` must not modify config.yml"
        );
    }

    #[test]
    fn databases_use_allows_whitespace_only_env() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new();
        let _db = database(&mut server, "db_new").expect(1).create();

        let out = hotdata(dir.path(), &server)
            .env("HOTDATA_DATABASE", "   ")
            .args(["databases", "use", "db_new"])
            .output()
            .unwrap();
        assert_ok(&out);
    }
}
