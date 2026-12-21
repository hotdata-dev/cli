//! Past-due billing warning.
//!
//! When an organization's payment fails, the API keeps working for a grace
//! period and then answers `402 payment_past_due`. During the grace period the
//! webapp's `GET /v1/billing/notice` (on the app host) returns a notice, and
//! this module prints it on stderr before API commands so the user hears about
//! it before the CLI stops working.
//!
//! Best-effort and cheap: the result is cached per host and refetched at most
//! every [`CHECK_INTERVAL_SECS`] (hourly while a notice is showing, so paying
//! clears it quickly). Any failure (no login, no app URL, network, bad JSON)
//! is silent. `HOTDATA_NO_BILLING_NOTICE=1` turns it off.

use crate::config;
use crate::style::Stylize;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Refetch interval with no notice showing.
const CHECK_INTERVAL_SECS: u64 = 6 * 3600;
/// Refetch interval while a notice is showing, so a payment clears it soon.
const NOTICE_CHECK_INTERVAL_SECS: u64 = 3600;
/// Never hold up a command for long on this.
const NETWORK_TIMEOUT_SECS: u64 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Notice {
    pub message: String,
    #[serde(default)]
    pub billing_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Cache {
    checked_at: u64,
    notice: Option<Notice>,
}

#[derive(Deserialize)]
struct NoticeResponse {
    notice: Option<Notice>,
}

fn cache_path() -> Option<PathBuf> {
    let host = config::active_profile_key();
    let safe: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    config::config_dir()
        .ok()
        .map(|d| d.join(format!(".billing_notice_{safe}.json")))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_cache() -> Option<Cache> {
    let s = fs::read_to_string(cache_path()?).ok()?;
    serde_json::from_str(&s).ok()
}

fn write_cache(cache: &Cache) {
    let Some(path) = cache_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(s) = serde_json::to_string(cache) {
        let _ = fs::write(path, s);
    }
}

fn is_fresh(cache: &Cache, now: u64) -> bool {
    let interval = if cache.notice.is_some() {
        NOTICE_CHECK_INTERVAL_SECS
    } else {
        CHECK_INTERVAL_SECS
    };
    now.saturating_sub(cache.checked_at) < interval
}

/// `GET {app_url}/v1/billing/notice` with the caller's bearer. `None` on any failure.
fn fetch(profile: &config::ProfileConfig) -> Option<Option<Notice>> {
    let app_url = profile
        .app_url
        .as_deref()?
        .trim_end_matches('/')
        .to_string();
    let api_key_fallback = profile
        .api_key
        .as_deref()
        .filter(|k| !k.is_empty() && *k != "PLACEHOLDER");
    let token = crate::client::jwt::ensure_access_token(profile, api_key_fallback).ok()?;
    fetch_from(&app_url, &token)
}

fn fetch_from(app_url: &str, token: &str) -> Option<Option<Notice>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(NETWORK_TIMEOUT_SECS))
        .build()
        .ok()?;
    let resp = client
        .get(format!("{app_url}/v1/billing/notice"))
        .header("Authorization", format!("Bearer {token}"))
        .header(
            "User-Agent",
            concat!("hotdata-cli/", env!("CARGO_PKG_VERSION")),
        )
        .send()
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<NoticeResponse>().ok().map(|r| r.notice)
}

/// The notice to show, from the cache when fresh, else refetched (and cached).
fn current_notice() -> Option<Notice> {
    let now = now_secs();
    if let Some(cache) = read_cache()
        && is_fresh(&cache, now)
    {
        return cache.notice;
    }
    let profile = config::load().ok()?;
    let notice = fetch(&profile)?;
    write_cache(&Cache {
        checked_at: now,
        notice: notice.clone(),
    });
    notice
}

fn render(notice: &Notice) -> String {
    match &notice.billing_url {
        Some(url) => format!("warning: {}\n  {url}", notice.message),
        None => format!("warning: {}", notice.message),
    }
}

/// Print the past-due warning on stderr, if there is one. Never fails or exits.
pub fn warn_if_past_due() {
    if std::env::var_os("HOTDATA_NO_BILLING_NOTICE").is_some() {
        return;
    }
    if let Some(notice) = current_notice() {
        eprintln!("{}", render(&notice).yellow());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice() -> Notice {
        Notice {
            message: "Your last payment failed. Update your payment method by January 4, or the app and API will be paused.".into(),
            billing_url: Some("https://app.hotdata.dev/billing/pricing/".into()),
        }
    }

    #[test]
    fn cache_without_notice_is_fresh_for_six_hours() {
        let c = Cache {
            checked_at: 1_000,
            notice: None,
        };
        assert!(is_fresh(&c, 1_000 + CHECK_INTERVAL_SECS - 1));
        assert!(!is_fresh(&c, 1_000 + CHECK_INTERVAL_SECS));
    }

    #[test]
    fn cache_with_notice_is_rechecked_hourly() {
        let c = Cache {
            checked_at: 1_000,
            notice: Some(notice()),
        };
        assert!(is_fresh(&c, 1_000 + NOTICE_CHECK_INTERVAL_SECS - 1));
        assert!(!is_fresh(&c, 1_000 + NOTICE_CHECK_INTERVAL_SECS));
    }

    #[test]
    fn render_includes_billing_url() {
        let out = render(&notice());
        assert!(out.starts_with("warning: Your last payment failed."));
        assert!(out.ends_with("\n  https://app.hotdata.dev/billing/pricing/"));
    }

    #[test]
    fn fetch_parses_notice() {
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/billing/notice")
            .match_header("Authorization", "Bearer hd_test")
            .with_status(200)
            .with_body(
                r#"{"notice": {"code": "payment_past_due", "message": "Pay up", "block_at": "2027-01-04T00:00:00+00:00", "billing_url": "https://x/billing/pricing/"}}"#,
            )
            .create();
        let got = fetch_from(&server.url(), "hd_test");
        m.assert();
        assert_eq!(
            got,
            Some(Some(Notice {
                message: "Pay up".into(),
                billing_url: Some("https://x/billing/pricing/".into()),
            }))
        );
    }

    #[test]
    fn fetch_null_notice_and_errors() {
        let mut server = mockito::Server::new();
        let _ok = server
            .mock("GET", "/v1/billing/notice")
            .match_header("Authorization", "Bearer good")
            .with_status(200)
            .with_body(r#"{"notice": null}"#)
            .create();
        let _bad = server
            .mock("GET", "/v1/billing/notice")
            .match_header("Authorization", "Bearer bad")
            .with_status(401)
            .with_body(r#"{"error": "invalid_api_key"}"#)
            .create();
        assert_eq!(fetch_from(&server.url(), "good"), Some(None));
        // An error (e.g. an older server without the endpoint) is not cached as "no notice".
        assert_eq!(fetch_from(&server.url(), "bad"), None);
    }
}
