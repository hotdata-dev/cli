use crate::client::sdk::Api;
use crate::util::human_bytes;
use serde::{Deserialize, Serialize};

/// CLI output shape for `usage`, mapped from the `/v1/usage`
/// (`WorkspaceUsageResponse`) body.
///
/// `since` is the start of the reporting window. `query_count` and
/// `bytes_scanned` accrue per query in real time; `storage_bytes` is a periodic
/// snapshot taken at `storage_captured_at`, so it lags writes (uploads) by up to
/// one capture interval and is not real-time.
#[derive(Deserialize, Serialize)]
struct Usage {
    since: String,
    /// End of the period (exclusive), when `--until` was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    until: Option<String>,
    query_count: i64,
    bytes_scanned: i64,
    storage_bytes: i64,
    /// Uncompressed bytes streams stored in the period. Older servers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ingest_bytes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    storage_captured_at: Option<String>,
}

/// `hotdata manage usage` — workspace usage for the current billing window, or
/// for a caller-supplied `[since, until)` period.
pub fn usage(workspace_id: &str, since: Option<&str>, until: Option<&str>, format: &str) {
    let api = Api::new(Some(workspace_id));
    let mut query: Vec<(&str, String)> = Vec::new();
    if let Some(s) = since {
        query.push(("since", s.to_string()));
    }
    if let Some(u) = until {
        query.push(("until", u.to_string()));
    }
    let spinner = crate::util::spinner("Loading usage…");
    let result = api.get_json("/usage", &query);
    spinner.finish_and_clear();
    let u: Usage = result.unwrap_or_else(|e| e.exit());

    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&u).unwrap()),
        "yaml" => print!("{}", serde_yaml::to_string(&u).unwrap()),
        _ => {
            let mut rows = vec![vec!["since".to_string(), u.since.clone()]];
            if let Some(until) = &u.until {
                rows.push(vec!["until".to_string(), until.clone()]);
            }
            rows.extend([
                vec!["query_count".to_string(), u.query_count.to_string()],
                vec![
                    "bytes_scanned".to_string(),
                    human_bytes(u.bytes_scanned.max(0) as u64),
                ],
                vec![
                    "storage_bytes".to_string(),
                    human_bytes(u.storage_bytes.max(0) as u64),
                ],
                vec![
                    "storage_captured_at".to_string(),
                    u.storage_captured_at
                        .clone()
                        .unwrap_or_else(|| "-".to_string()),
                ],
            ]);
            if let Some(b) = u.ingest_bytes {
                rows.push(vec![
                    "ingest_bytes".to_string(),
                    human_bytes(b.max(0) as u64),
                ]);
            }
            crate::output::table::print(&["METRIC", "VALUE"], &rows);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_deserializes_real_response_shape() {
        // Mirrors a live `/v1/usage` body; storage_captured_at may be null.
        let body = r#"{"since":"2026-06-01T00:00:00Z","bytes_scanned":19814572,
            "query_count":184,"storage_bytes":98209424,
            "storage_captured_at":"2026-06-20T00:55:19Z"}"#;
        let u: Usage = serde_json::from_str(body).unwrap();
        assert_eq!(u.query_count, 184);
        assert_eq!(u.bytes_scanned, 19814572);
        assert_eq!(u.storage_bytes, 98209424);
        assert_eq!(u.since, "2026-06-01T00:00:00Z");

        // Round-trips back out for -o json/yaml consumers.
        let out = serde_json::to_string(&u).unwrap();
        assert!(out.contains("\"query_count\":184"));
    }

    #[test]
    fn usage_tolerates_null_storage_captured_at() {
        let body = r#"{"since":"2026-06-01T00:00:00Z","bytes_scanned":0,
            "query_count":0,"storage_bytes":0,"storage_captured_at":null}"#;
        let u: Usage = serde_json::from_str(body).unwrap();
        assert!(u.storage_captured_at.is_none());
        assert!(u.ingest_bytes.is_none());
        assert!(u.until.is_none());
    }

    #[test]
    fn usage_reads_until_and_ingest_bytes() {
        let body = r#"{"since":"2026-12-01T00:00:00Z","until":"2026-12-02T00:00:00Z",
            "bytes_scanned":0,"query_count":0,"storage_bytes":0,"ingest_bytes":4096}"#;
        let u: Usage = serde_json::from_str(body).unwrap();
        assert_eq!(u.until.as_deref(), Some("2026-12-02T00:00:00Z"));
        assert_eq!(u.ingest_bytes, Some(4096));
        let out = serde_json::to_string(&u).unwrap();
        assert!(out.contains("\"ingest_bytes\":4096"));
    }
}
