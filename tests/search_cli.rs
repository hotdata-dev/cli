use std::process::Command;

fn hotdata() -> Command {
    Command::new(env!("CARGO_BIN_EXE_hotdata"))
}

#[test]
fn search_create_help_documents_vector_algorithm_flags() {
    let output = hotdata()
        .args(["search", "create", "--help"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8_lossy(&output.stdout);
    for flag in [
        "--algorithm",
        "--nlist",
        "--probe-fraction",
        "--vector-precision",
    ] {
        assert!(help.contains(flag), "missing {flag} in help: {help}");
    }
    assert!(help.contains("possible values: hnsw, ivf"), "help: {help}");
    assert!(help.contains("default: hnsw"), "help: {help}");
    assert!(
        help.contains("possible values: float64, float32, float16, float8, int8"),
        "help: {help}"
    );
}

#[test]
fn search_create_help_documents_database_flag() {
    let output = hotdata()
        .args(["search", "create", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("--database"), "help: {help}");
}

#[test]
fn query_help_documents_id_output() {
    for args in [
        &["query", "--help"][..],
        &["databases", "query", "--help"][..],
    ] {
        let output = hotdata().args(args).output().unwrap();
        assert!(output.status.success());
        let help = String::from_utf8_lossy(&output.stdout);
        assert!(
            help.contains("possible values: table, json, csv, id"),
            "{args:?} help: {help}"
        );
    }
}

/// Mock server holding one instant database (`dbid1`, catalog `shop`) whose
/// `public.docs` table has a text index over two columns, `title` and `body`.
mod multi_column {
    use std::path::Path;
    use std::process::{Command, Output};

    pub fn server() -> mockito::ServerGuard {
        let mut server = mockito::Server::new();
        server
            .mock("GET", "/v1/databases/dbid1")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"id":"dbid1","name":"shop","default_catalog":"shop","default_schema":"public",
                "default_connection_id":"conn1","attachments":[]}"#,
            )
            .create();
        server
            .mock("GET", "/v1/information_schema")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"count":1,"limit":100,"tables":[
                {"connection":"conn1","schema":"public","table":"docs","synced":true,
                 "partition_by":[],"sorted_by":[],"constant_per_key":[],"layout":"analytical",
                 "columns":[{"name":"id","data_type":"Int64","nullable":false},
                            {"name":"title","data_type":"Utf8","nullable":true},
                            {"name":"body","data_type":"Utf8","nullable":true}]}
                ],"has_more":false,"next_cursor":null}"#,
            )
            .create();
        server
            .mock("GET", "/v1/connections/conn1/tables/public/docs/indexes")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"indexes":[{"index_name":"docs_text","index_type":"bm25",
                "columns":["title","body"],"metric":null,"status":"ready",
                "created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-01T00:00:00Z"}]}"#,
            )
            .create();
        server
    }

    pub fn run(config_dir: &Path, server: &mockito::ServerGuard, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_hotdata"))
            .env("HOTDATA_CONFIG_DIR", config_dir)
            .env("HOTDATA_API_URL", server.url())
            .env("HOTDATA_WORKSPACE", "ws1")
            .env_remove("HOTDATA_API_KEY")
            .env_remove("HOTDATA_APP_URL")
            .env_remove("HOTDATA_DATABASE")
            .arg("--no-input")
            .args(args)
            .output()
            .unwrap()
    }
}

#[test]
fn search_show_reports_every_column_of_a_multi_column_text_index() {
    let dir = tempfile::tempdir().unwrap();
    let server = multi_column::server();

    let out = multi_column::run(
        dir.path(),
        &server,
        &["search", "show", "docs_text", "-d", "dbid1", "-o", "json"],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["column"], "title", "{v}");
    assert_eq!(v["columns"], serde_json::json!(["title", "body"]), "{v}");

    let out = multi_column::run(
        dir.path(),
        &server,
        &["search", "show", "docs_text", "-d", "dbid1"],
    );
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("columns:          title, body"), "{text}");
}

#[test]
fn search_queries_every_column_of_a_multi_column_text_index() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = multi_column::server();
    // The submitted SQL must search both columns and merge them; the response
    // does not matter here, only that the merged query is what was sent.
    let submit = server
        .mock("POST", mockito::Matcher::Regex("^/v1/query".into()))
        .match_body(mockito::Matcher::AllOf(vec![
            mockito::Matcher::Regex(
                r"bm25_search\('shop.public.docs', 'title', 'orchard', 10\)".into(),
            ),
            mockito::Matcher::Regex(
                r"bm25_search\('shop.public.docs', 'body', 'orchard', 10\)".into(),
            ),
            mockito::Matcher::Regex("UNION ALL".into()),
        ]))
        .with_status(500)
        .with_body(r#"{"error":{"message":"mock stop"}}"#)
        .expect_at_least(1)
        .create();

    let _ = multi_column::run(
        dir.path(),
        &server,
        &[
            "search",
            "orchard",
            "--index",
            "docs_text",
            "-d",
            "dbid1",
            "-o",
            "json",
        ],
    );
    submit.assert();
}
