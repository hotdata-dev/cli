//! Past-due billing warning.
//!
//! When an organization's payment fails, the API keeps working for a grace
//! period and then answers `402 payment_past_due`. During the grace period the
//! webapp's `GET /v1/billing/notice` (on the app host) returns a notice, and
//! this module prints it on stderr before API commands, so the user hears
//! about it before the CLI stops working.
//!
//! It never adds latency to a command: [`warn_if_past_due`] only reads a
//! per-host cache file. When the cache is due for a refresh, it starts a
//! separate `hotdata` process to refetch it and does not wait; the new result
//! shows from the next command on.
//!
//! Rules that keep it safe:
//!
//! * Each credential and workspace has its own cache file ([`cache_key`]): a
//!   different API key, account or workspace never sees another's notice.
//! * A notice is shown for at most [`NOTICE_MAX_AGE_SECS`] after it was last
//!   fetched, so one that can no longer be refreshed (logged out, key rotated,
//!   host unreachable) goes away by itself.
//! * The refresher only sends a credential it already holds
//!   ([`jwt::cached_bearer`]): it never refreshes the login session, so it
//!   cannot lose it or hold its lock. When the session's access token has
//!   expired it waits a little for the command that started it to refresh it.
//! * The credential goes only to the active host's own app URL, over HTTPS (or
//!   to a loopback host) ([`safe_app_url`]).
//! * One refresh per interval, also after a failure, and none when the cache
//!   cannot be written.
//!
//! Off when `CI` is set or `HOTDATA_NO_BILLING_NOTICE` is truthy.

use crate::client::jwt;
use crate::config;
use crate::style::Stylize;
use crate::util;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Next refresh after a fetch that found no notice.
const CHECK_INTERVAL_SECS: u64 = 6 * 3600;
/// Next refresh after a fetch that found a notice, so a payment clears it soon.
/// Also the wait after starting a refresh, whether or not it succeeds.
const NOTICE_CHECK_INTERVAL_SECS: u64 = 3600;
/// A notice older than this is not shown (its refreshes are failing).
const NOTICE_MAX_AGE_SECS: u64 = 24 * 3600;
/// Bound on the background fetch (nobody waits on it).
const NETWORK_TIMEOUT_SECS: u64 = 10;
/// How long the refresher waits for a usable credential, and how often it looks.
const CREDENTIAL_WAIT: Duration = Duration::from_secs(30);
const CREDENTIAL_POLL: Duration = Duration::from_secs(2);

/// Set on the refresher process: refetch the cache and exit.
const REFRESH_ENV: &str = "HOTDATA_BILLING_NOTICE_REFRESH";
/// The cache key and workspace the refresher works for.
const REFRESH_KEY_ENV: &str = "HOTDATA_BILLING_NOTICE_KEY";
const REFRESH_WORKSPACE_ENV: &str = "HOTDATA_BILLING_NOTICE_WORKSPACE";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Notice {
    pub message: String,
    #[serde(default)]
    pub billing_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Cache {
    /// Which credential and workspace this is for ([`cache_key`]).
    key: String,
    /// When `notice` was last fetched (0: never).
    fetched_at: u64,
    /// Do not start another refresh before this.
    next_check_at: u64,
    notice: Option<Notice>,
}

#[derive(Deserialize)]
struct NoticeResponse {
    notice: Option<Notice>,
}

/// `.billing_notice_<host>_` in the config dir: the prefix of this host's cache
/// files, one per [`cache_key`], so two credentials used in turn do not
/// overwrite each other's cache (and refetch on every command).
fn cache_prefix() -> Option<(PathBuf, String)> {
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
    Some((
        config::config_dir().ok()?,
        format!(".billing_notice_{safe}_"),
    ))
}

fn cache_path(key: &str) -> Option<PathBuf> {
    let (dir, prefix) = cache_prefix()?;
    Some(dir.join(format!("{prefix}{key}.json")))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_cache(key: &str) -> Option<Cache> {
    let s = fs::read_to_string(cache_path(key)?).ok()?;
    serde_json::from_str(&s).ok()
}

/// Atomic, so a concurrent `hotdata` never reads a half-written file. False
/// when the cache cannot be written (read-only config dir).
fn write_cache(cache: &Cache) -> bool {
    let Some(path) = cache_path(&cache.key) else {
        return false;
    };
    let Ok(json) = serde_json::to_string(cache) else {
        return false;
    };
    util::atomic_write(&path, json.as_bytes(), 0o600).is_ok()
}

/// Drop this host's cached notices. Called on `hotdata auth ...`: the account
/// may change.
pub fn forget() {
    let Some((dir, prefix)) = cache_prefix() else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn truthy(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

fn disabled() -> bool {
    std::env::var_os("CI").is_some()
        || std::env::var("HOTDATA_NO_BILLING_NOTICE").is_ok_and(|v| truthy(&v))
}

/// The explicit API key for this invocation (`--api-key`, `HOTDATA_API_KEY`),
/// the one case where the bearer is not the saved login.
fn explicit_key(profile: &config::ProfileConfig) -> Option<&str> {
    matches!(
        profile.api_key_source,
        config::ApiKeySource::Flag | config::ApiKeySource::Env
    )
    .then(|| profile.api_key.as_deref())
    .flatten()
    .filter(|k| !k.is_empty())
}

/// Fingerprint of who is asking (an explicit API key, or the saved login) and
/// for which workspace. The notice is per organization, so a cache written for
/// one must not be shown to another.
fn cache_key(profile: &config::ProfileConfig, workspace: Option<&str>) -> String {
    let who = match explicit_key(profile) {
        Some(key) => format!("key:{key}"),
        None => format!("login:{}", profile.api_key.as_deref().unwrap_or("")),
    };
    let digest = Sha256::digest(format!("{who}\n{}", workspace.unwrap_or("")).as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The app URL the credential may be sent to, or None. Not when
/// `HOTDATA_APP_URL` redirects a saved host's app URL (its credential belongs
/// to the saved server), and only over HTTPS or to a loopback host.
fn safe_app_url(
    profile: &config::ProfileConfig,
    host_name: &str,
    app_url_overridden: bool,
) -> Option<String> {
    let app_url = profile.app_url.as_deref()?.trim_end_matches('/');
    if app_url_overridden && !host_name.starts_with(config::UNSAVED_HOST_PREFIX) {
        return None;
    }
    let url = reqwest::Url::parse(app_url).ok()?;
    let host = url.host_str()?;
    let loopback = host == "localhost"
        || host.ends_with(".localhost")
        || host == "127.0.0.1"
        || host == "[::1]";
    (url.scheme() == "https" || (url.scheme() == "http" && loopback)).then(|| app_url.to_string())
}

fn active_safe_app_url(profile: &config::ProfileConfig) -> Option<String> {
    let overridden = std::env::var("HOTDATA_APP_URL").is_ok_and(|v| !v.is_empty());
    safe_app_url(profile, &config::active_host().host.name, overridden)
}

fn fetch_from(app_url: &str, token: &str, workspace: Option<&str>) -> Option<Option<Notice>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(NETWORK_TIMEOUT_SECS))
        .build()
        .ok()?;
    let mut req = client
        .get(format!("{app_url}/v1/billing/notice"))
        .header("Authorization", format!("Bearer {token}"))
        .header(
            "User-Agent",
            concat!("hotdata-cli/", env!("CARGO_PKG_VERSION")),
        );
    if let Some(ws) = workspace {
        req = req.header("X-Workspace-Id", ws);
    }
    let resp = req.send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<NoticeResponse>().ok().map(|r| r.notice)
}

/// The notice to show from `cache`, if it is for `key` and fresh enough.
fn notice_to_show<'a>(cache: Option<&'a Cache>, key: &str, now: u64) -> Option<&'a Notice> {
    let cache = cache.filter(|c| c.key == key)?;
    (now.saturating_sub(cache.fetched_at) < NOTICE_MAX_AGE_SECS)
        .then_some(cache.notice.as_ref())
        .flatten()
}

fn refresh_due(cache: Option<&Cache>, key: &str, now: u64) -> bool {
    !cache.is_some_and(|c| c.key == key && now < c.next_check_at)
}

/// What to write before starting a refresh: the same notice (if it is for
/// `key`) with the next check pushed out, so later commands do not each start
/// another refresh while this one runs, or after it fails.
fn pending(cache: Option<Cache>, key: &str, now: u64) -> Cache {
    let kept = cache.filter(|c| c.key == key);
    Cache {
        key: key.to_string(),
        fetched_at: kept.as_ref().map_or(0, |c| c.fetched_at),
        next_check_at: now + NOTICE_CHECK_INTERVAL_SECS,
        notice: kept.and_then(|c| c.notice),
    }
}

fn render(notice: &Notice) -> String {
    match &notice.billing_url {
        Some(url) => format!("warning: {}\n  {url}", notice.message),
        None => format!("warning: {}", notice.message),
    }
}

/// Start the refresher in its own process group (a Ctrl-C or hangup aimed at
/// this command does not reach it) with no terminal attached.
fn spawn_refresh(key: &str, workspace: Option<&str>) {
    use std::os::unix::process::CommandExt;

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.env(REFRESH_ENV, "1")
        .env(REFRESH_KEY_ENV, key)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    match workspace {
        Some(ws) => cmd.env(REFRESH_WORKSPACE_ENV, ws),
        None => cmd.env_remove(REFRESH_WORKSPACE_ENV),
    };
    // `--api-key` lives only in this process; hand it on the way the
    // environment would.
    if let Some(key) = config::api_key_flag() {
        cmd.env("HOTDATA_API_KEY", key);
    }
    let _ = cmd.spawn();
}

/// In the refresher process: fetch the notice with a credential already held,
/// write the cache, and exit. Called first thing in `main`; a no-op otherwise.
pub fn refresh_if_requested() {
    if std::env::var_os(REFRESH_ENV).is_none() {
        return;
    }
    refresh();
    std::process::exit(0);
}

fn refresh() -> Option<()> {
    let key = std::env::var(REFRESH_KEY_ENV).ok()?;
    let workspace = std::env::var(REFRESH_WORKSPACE_ENV).ok();
    let profile = config::load().ok()?;
    let app_url = active_safe_app_url(&profile)?;
    let api_key = profile
        .api_key
        .as_deref()
        .filter(|k| !k.is_empty() && *k != "PLACEHOLDER");
    // A login session's access token lasts minutes, so it is often expired
    // when a command starts. That command refreshes it; wait for the result
    // rather than spend the refresh token from here.
    let deadline = std::time::Instant::now() + CREDENTIAL_WAIT;
    let token = loop {
        if let Some(token) = jwt::cached_bearer(&profile, api_key) {
            break token;
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(CREDENTIAL_POLL);
    };
    let notice = fetch_from(&app_url, &token, workspace.as_deref())?;
    let now = now_secs();
    let interval = if notice.is_some() {
        NOTICE_CHECK_INTERVAL_SECS
    } else {
        CHECK_INTERVAL_SECS
    };
    write_cache(&Cache {
        key,
        fetched_at: now,
        next_check_at: now + interval,
        notice,
    });
    Some(())
}

/// Print the cached warning for this credential and workspace, and start a
/// background refresh when one is due. No network here; never fails or exits.
///
/// The workspace is `HOTDATA_WORKSPACE`, else the saved current one. A one-off
/// `-w <other>` is not known this early, so that command is checked against
/// the default workspace's organization.
pub fn warn_if_past_due() {
    if disabled() {
        return;
    }
    let Ok(profile) = config::load() else {
        return;
    };
    if active_safe_app_url(&profile).is_none() {
        return;
    }
    let workspace = std::env::var("HOTDATA_WORKSPACE")
        .ok()
        .filter(|w| !w.is_empty())
        .or_else(|| profile.current_workspace_id());
    let workspace = workspace.as_deref();
    let key = cache_key(&profile, workspace);
    let now = now_secs();
    let cache = read_cache(&key);
    if let Some(notice) = notice_to_show(cache.as_ref(), &key, now) {
        eprintln!("{}", render(notice).yellow());
    }
    if refresh_due(cache.as_ref(), &key, now) && write_cache(&pending(cache, &key, now)) {
        spawn_refresh(&key, workspace);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApiKeySource, ProfileConfig};

    fn notice() -> Notice {
        Notice {
            message: "Your last payment failed. Update your payment method before January 4 at 00:10 UTC, or the app and API will be paused.".into(),
            billing_url: Some("https://app.hotdata.dev/billing/pricing/".into()),
        }
    }

    fn cache(key: &str, fetched_at: u64, next_check_at: u64, notice: Option<Notice>) -> Cache {
        Cache {
            key: key.into(),
            fetched_at,
            next_check_at,
            notice,
        }
    }

    fn profile(app_url: &str) -> ProfileConfig {
        ProfileConfig {
            app_url: Some(app_url.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn notice_is_shown_only_for_its_own_key() {
        let c = cache("a", 1_000, 5_000, Some(notice()));
        assert!(notice_to_show(Some(&c), "a", 2_000).is_some());
        assert!(notice_to_show(Some(&c), "b", 2_000).is_none());
        assert!(notice_to_show(None, "a", 2_000).is_none());
    }

    #[test]
    fn notice_that_cannot_be_refreshed_expires() {
        let c = cache("a", 1_000, 5_000, Some(notice()));
        assert!(notice_to_show(Some(&c), "a", 1_000 + NOTICE_MAX_AGE_SECS - 1).is_some());
        assert!(notice_to_show(Some(&c), "a", 1_000 + NOTICE_MAX_AGE_SECS).is_none());
    }

    #[test]
    fn refresh_is_due_without_a_cache_for_another_key_or_after_the_wait() {
        let c = cache("a", 1_000, 5_000, None);
        assert!(refresh_due(None, "a", 2_000));
        assert!(refresh_due(Some(&c), "b", 2_000));
        assert!(!refresh_due(Some(&c), "a", 4_999));
        assert!(refresh_due(Some(&c), "a", 5_000));
    }

    #[test]
    fn pending_keeps_the_notice_and_its_age_but_not_another_keys() {
        let c = cache("a", 1_000, 5_000, Some(notice()));
        let p = pending(Some(c.clone()), "a", 6_000);
        assert_eq!(p.notice, Some(notice()));
        assert_eq!(p.fetched_at, 1_000);
        assert_eq!(p.next_check_at, 6_000 + NOTICE_CHECK_INTERVAL_SECS);
        // So a refresh that keeps failing lets the notice age out.
        assert!(notice_to_show(Some(&p), "a", 1_000 + NOTICE_MAX_AGE_SECS).is_none());

        let other = pending(Some(c), "b", 6_000);
        assert_eq!((other.notice, other.fetched_at), (None, 0));
    }

    #[test]
    fn cache_key_separates_credentials_and_workspaces() {
        let login = ProfileConfig::default();
        let key_a = ProfileConfig {
            api_key: Some("key-a".into()),
            api_key_source: ApiKeySource::Env,
            ..Default::default()
        };
        let key_b = ProfileConfig {
            api_key: Some("key-b".into()),
            api_key_source: ApiKeySource::Flag,
            ..Default::default()
        };
        let base = cache_key(&login, Some("ws1"));
        assert_eq!(base, cache_key(&login, Some("ws1")));
        assert_ne!(base, cache_key(&login, Some("ws2")));
        assert_ne!(base, cache_key(&login, None));
        assert_ne!(base, cache_key(&key_a, Some("ws1")));
        assert_ne!(
            cache_key(&key_a, Some("ws1")),
            cache_key(&key_b, Some("ws1"))
        );
        assert!(!base.contains("key"));
    }

    #[test]
    fn app_url_must_be_https_or_loopback() {
        let ok = |u: &str| safe_app_url(&profile(u), "prod", false).is_some();
        assert!(ok("https://app.hotdata.dev"));
        assert!(ok("https://app.hotdata.dev/"));
        assert!(ok("http://localhost:3000"));
        assert!(ok("http://app.localhost"));
        assert!(ok("http://127.0.0.1:8000"));
        assert!(!ok("http://app.example.com"));
        assert!(!ok("not a url"));
        assert!(safe_app_url(&ProfileConfig::default(), "prod", false).is_none());
    }

    #[test]
    fn overridden_app_url_is_used_only_for_an_unsaved_host() {
        let p = profile("http://localhost:3000");
        assert!(safe_app_url(&p, "prod", true).is_none());
        assert!(safe_app_url(&p, "staging", true).is_none());
        let unsaved = format!("{}localhost:3000", config::UNSAVED_HOST_PREFIX);
        assert!(safe_app_url(&p, &unsaved, true).is_some());
    }

    #[test]
    fn opt_out_needs_a_truthy_value() {
        for v in ["1", "true", "yes", "on", "TRUE"] {
            assert!(truthy(v), "{v}");
        }
        for v in ["", "0", "false", "no", "off", " 0 ", "False"] {
            assert!(!truthy(v), "{v}");
        }
    }

    #[test]
    fn render_includes_billing_url() {
        let out = render(&notice());
        assert!(out.starts_with("warning: Your last payment failed."));
        assert!(out.ends_with("\n  https://app.hotdata.dev/billing/pricing/"));
    }

    #[test]
    fn fetch_sends_the_workspace_and_parses_the_notice() {
        let mut server = mockito::Server::new();
        let m = server
            .mock("GET", "/v1/billing/notice")
            .match_header("Authorization", "Bearer hd_test")
            .match_header("X-Workspace-Id", "work_abc")
            .with_status(200)
            .with_body(
                r#"{"notice": {"code": "payment_past_due", "message": "Pay up", "block_at": "2027-01-04T00:00:00+00:00", "billing_url": "https://x/billing/pricing/"}}"#,
            )
            .create();
        let got = fetch_from(&server.url(), "hd_test", Some("work_abc"));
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
        assert_eq!(fetch_from(&server.url(), "good", None), Some(None));
        // An error (e.g. a server without the endpoint) is not "no notice".
        assert_eq!(fetch_from(&server.url(), "bad", None), None);
    }
}
