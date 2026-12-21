//! Past-due billing warning.
//!
//! When an organization's payment fails, the API keeps working for a grace
//! period and then answers `402 payment_past_due`. During the grace period the
//! webapp's `GET /v1/billing/notice` (on the app host) returns a notice, and
//! this module prints it on stderr when a command resolves its workspace, so
//! the user hears about it before the CLI stops working.
//!
//! It never adds latency to a command: [`warn_if_past_due`] only reads a cache
//! file. When the cache is due for a refresh, it starts a separate `hotdata`
//! process to refetch it and does not wait; the new result shows from the next
//! command on.
//!
//! Rules that keep it safe:
//!
//! * Human convenience only: nothing runs unless the session is interactive
//!   and stderr is a terminal (the update check's rule), so a scripted
//!   caller's stream never gains extra lines.
//! * Each identity and workspace has its own cache file ([`cache_key`]). The
//!   identity is the API key, or the user a login session belongs to (the
//!   token's `sub`), so another key, account or workspace never sees a notice
//!   that is not its own. The refresher re-derives the key from the token it
//!   actually sends and writes nothing if that differs.
//! * A notice is shown for at most [`NOTICE_MAX_AGE_SECS`] after it was last
//!   fetched, and never after the pause time it names, so one that is out of
//!   date or can no longer be refreshed goes away by itself.
//! * The refresher only sends a credential it already holds
//!   ([`jwt::cached_bearer`]): it never refreshes the login session, so it
//!   cannot lose it or hold its lock. When the session's access token has
//!   expired it waits a little for the command that started it to refresh it.
//! * The credential goes only to the active host's own app URL, over HTTPS (or
//!   to a loopback host) ([`safe_app_url`]).
//! * One refresh per interval, also after a failure and across parallel
//!   commands ([`claim_refresh`]); none without a credential or when the cache
//!   cannot be written.
//! * A config file that does not parse is the command's to report, not this
//!   module's: it then does nothing.
//!
//! Setting `HOTDATA_NO_BILLING_NOTICE` (to anything, like
//! `HOTDATA_NO_UPDATE_CHECK`) turns it off.

use crate::client::jwt;
use crate::config;
use crate::style::Stylize;
use crate::util;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Next refresh after a fetch that found no notice.
const CHECK_INTERVAL_SECS: u64 = 6 * 3600;
/// Next refresh after a fetch that found a notice, so a payment clears it soon.
const NOTICE_CHECK_INTERVAL_SECS: u64 = 3600;
/// Next refresh after starting one, until it reports back: the wait after a
/// refresh that failed (no usable token in time, host unreachable).
const RETRY_INTERVAL_SECS: u64 = 15 * 60;
/// A notice older than this is not shown (its refreshes are failing).
const NOTICE_MAX_AGE_SECS: u64 = 24 * 3600;
/// Bound on the background fetch (nobody waits on it).
const NETWORK_TIMEOUT_SECS: u64 = 10;
/// How long the refresher waits for a usable credential, and how often it looks.
const CREDENTIAL_WAIT: Duration = Duration::from_secs(16);
const CREDENTIAL_POLL: Duration = Duration::from_secs(2);
/// A claim file older than this was left by a process that died.
const STALE_CLAIM: Duration = Duration::from_secs(60);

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
    /// When the pause starts (Unix seconds). The message is about the time
    /// before it, so it is not shown after.
    #[serde(default)]
    pub block_at_unix: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct Cache {
    /// Which identity and workspace this is for ([`cache_key`]).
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

/// What one run needs from the config, read once.
struct Context {
    profile: config::ProfileConfig,
    /// The app URL the credential may be sent to ([`safe_app_url`]).
    app_url: String,
    /// The config dir and this host's cache file prefix.
    dir: PathBuf,
    prefix: String,
}

impl Context {
    /// None when there is nothing to do: the config does not parse, the host
    /// has no usable app URL, or there is no config dir.
    fn load() -> Option<Self> {
        // `config::load` exits the process on a config that does not parse.
        // That is the command's error to report, so check first and stay out.
        let file = config::read_config().ok()?;
        let active = config::resolve_active_host(&file);
        let profile = config::load().ok()?;
        let overridden = std::env::var("HOTDATA_APP_URL").is_ok_and(|v| !v.is_empty());
        let app_url = safe_app_url(&profile, &active.host.name, overridden)?;
        let safe: String = active
            .host
            .profile_key()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Some(Self {
            profile,
            app_url,
            dir: config::config_dir().ok()?,
            prefix: format!(".billing_notice_{safe}_"),
        })
    }

    /// One cache file per [`cache_key`], so two credentials used in turn do
    /// not overwrite each other's cache (and refetch on every command).
    fn cache_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{}{key}.json", self.prefix))
    }

    fn claim_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{}{key}.claim", self.prefix))
    }

    fn read_cache(&self, key: &str) -> Option<Cache> {
        let s = fs::read_to_string(self.cache_path(key)).ok()?;
        serde_json::from_str(&s).ok()
    }

    /// Atomic, so a concurrent `hotdata` never reads a half-written file.
    /// False when the cache cannot be written (read-only config dir).
    fn write_cache(&self, cache: &Cache) -> bool {
        let Ok(json) = serde_json::to_string(cache) else {
            return false;
        };
        util::atomic_write(&self.cache_path(&cache.key), json.as_bytes(), 0o600).is_ok()
    }

    /// The configured API key, unless it is empty or the template value.
    fn api_key(&self) -> Option<&str> {
        self.profile
            .api_key
            .as_deref()
            .filter(|k| !k.is_empty() && *k != "PLACEHOLDER")
    }

    /// Who the next request would be made as, without any network call: the
    /// explicit API key, else the user of the saved login session (even when
    /// its access token has expired), else the configured API key. None when
    /// there is no credential at all.
    fn identity(&self) -> Option<String> {
        let explicit = matches!(
            self.profile.api_key_source,
            config::ApiKeySource::Flag | config::ApiKeySource::Env
        );
        if explicit && let Some(key) = self.api_key() {
            return Some(identity_of_bearer(key));
        }
        match jwt::load_session() {
            Some(session) => jwt_subject(&session.access_token).map(|sub| format!("sub:{sub}")),
            None => self.api_key().map(identity_of_bearer),
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Same rule as the update check (`update::should_check`): an interactive
/// session with stderr on a terminal, and an opt-out that is set at all.
fn disabled() -> bool {
    !std::io::stderr().is_terminal()
        || !util::is_interactive()
        || std::env::var_os("HOTDATA_NO_BILLING_NOTICE").is_some()
}

/// The `sub` claim of a JWT (the user it was issued to), unverified: it only
/// names a cache file.
fn jwt_subject(token: &str) -> Option<String> {
    let mut parts = token.split('.');
    let (_, payload, _) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    match claims.get("sub")? {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Who a bearer acts as: the user of a session JWT, else the API key itself.
fn identity_of_bearer(token: &str) -> String {
    match jwt_subject(token) {
        Some(sub) => format!("sub:{sub}"),
        None => format!("key:{token}"),
    }
}

/// Fingerprint of who is asking and for which workspace. The notice is per
/// organization, so a cache written for one must not be shown to another.
fn cache_key(identity: &str, workspace: Option<&str>) -> String {
    let digest = Sha256::digest(format!("{identity}\n{}", workspace.unwrap_or("")).as_bytes());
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
    if now.saturating_sub(cache.fetched_at) >= NOTICE_MAX_AGE_SECS {
        return None;
    }
    cache
        .notice
        .as_ref()
        .filter(|n| n.block_at_unix.is_none_or(|at| now < at))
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
        next_check_at: now + RETRY_INTERVAL_SECS,
        notice: kept.and_then(|c| c.notice),
    }
}

/// Take the right to start a refresh, by creating `path` (create-new is atomic
/// across processes). Held only while [`pending`] is written, so of several
/// commands started together one wins and the rest find the cache no longer
/// due. A claim left by a dead process is replaced once it is stale. False
/// when another command holds it or the directory cannot be written.
fn claim_refresh(path: &Path) -> bool {
    let create = || {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .is_ok()
    };
    if create() {
        return true;
    }
    let stale = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > STALE_CLAIM);
    if !stale {
        return false;
    }
    // Take the stale claim away by renaming it: of several commands that all
    // judged it stale, the rename works for one, so only that one goes on to
    // create a new claim (removing it could delete another command's new one).
    let aside = path.with_extension(format!("stale-{}", std::process::id()));
    if fs::rename(path, &aside).is_err() {
        return false;
    }
    let _ = fs::remove_file(&aside);
    create()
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
    if let Ok(mut child) = cmd.spawn() {
        // Collect its exit status when it ends, so it does not stay a zombie
        // under a long-running command. The thread dies with this process.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// True in the refresher process: both variables [`spawn_refresh`] sets are
/// there, with the value it gives. `main` asks before loading `.env`, so a
/// stray entry in a `.env` file cannot turn a command into a refresher.
pub fn refresh_requested() -> bool {
    std::env::var(REFRESH_ENV).is_ok_and(|v| v == "1")
        && std::env::var(REFRESH_KEY_ENV).is_ok_and(|k| !k.is_empty())
}

/// In the refresher process: fetch the notice with a credential already held,
/// write the cache, and exit.
pub fn refresh_and_exit() -> ! {
    refresh();
    std::process::exit(0)
}

fn refresh() -> Option<()> {
    let key = std::env::var(REFRESH_KEY_ENV).ok()?;
    let workspace = std::env::var(REFRESH_WORKSPACE_ENV).ok();
    let ctx = Context::load()?;
    // A login session's access token lasts minutes, so it is often expired
    // when a command starts. That command refreshes it; wait for the result
    // rather than spend the refresh token from here.
    let deadline = std::time::Instant::now() + CREDENTIAL_WAIT;
    let token = loop {
        if let Some(token) = jwt::cached_bearer(&ctx.profile, ctx.api_key()) {
            break token;
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(CREDENTIAL_POLL);
    };
    // The account may have changed since this refresh was started (a login as
    // someone else): the answer then belongs under another key, so drop it.
    if cache_key(&identity_of_bearer(&token), workspace.as_deref()) != key {
        return None;
    }
    let notice = fetch_from(&ctx.app_url, &token, workspace.as_deref())?;
    let now = now_secs();
    let interval = if notice.is_some() {
        NOTICE_CHECK_INTERVAL_SECS
    } else {
        CHECK_INTERVAL_SECS
    };
    ctx.write_cache(&Cache {
        key,
        fetched_at: now,
        next_check_at: now + interval,
        notice,
    });
    Some(())
}

/// Print the cached warning for this identity and `workspace` (the one the
/// command acts on), and start a background refresh when one is due. Once per
/// process. No network here; never fails or exits.
pub fn warn_if_past_due(workspace: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| warn(workspace));
}

fn warn(workspace: &str) {
    if disabled() {
        return;
    }
    let Some(ctx) = Context::load() else {
        return;
    };
    let Some(identity) = ctx.identity() else {
        return;
    };
    let workspace = Some(workspace);
    let key = cache_key(&identity, workspace);
    let now = now_secs();
    let cache = ctx.read_cache(&key);
    if let Some(notice) = notice_to_show(cache.as_ref(), &key, now) {
        eprintln!("{}", render(notice).yellow());
    }
    if !refresh_due(cache.as_ref(), &key, now) {
        return;
    }
    let claim = ctx.claim_path(&key);
    if !claim_refresh(&claim) {
        return;
    }
    // Another command may have started the refresh between the read above and
    // the claim: look again now that this one holds it.
    let cache = ctx.read_cache(&key);
    let start =
        refresh_due(cache.as_ref(), &key, now) && ctx.write_cache(&pending(cache, &key, now));
    let _ = fs::remove_file(&claim);
    if start {
        spawn_refresh(&key, workspace);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProfileConfig;

    fn notice() -> Notice {
        Notice {
            message: "Your last payment failed. Update your payment method before January 4 at 00:10 UTC, or the app and API will be paused.".into(),
            billing_url: Some("https://app.hotdata.dev/billing/pricing/".into()),
            block_at_unix: None,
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

    fn jwt_for(claims: &str) -> String {
        let b64 = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        format!("{}.{}.sig", b64(r#"{"alg":"RS256"}"#), b64(claims))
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
        assert_eq!(p.next_check_at, 6_000 + RETRY_INTERVAL_SECS);
        // So a refresh that keeps failing lets the notice age out.
        assert!(notice_to_show(Some(&p), "a", 1_000 + NOTICE_MAX_AGE_SECS).is_none());
        // And once written, parallel commands no longer see a refresh as due.
        assert!(!refresh_due(Some(&p), "a", 6_000));

        let other = pending(Some(c), "b", 6_000);
        assert_eq!((other.notice, other.fetched_at), (None, 0));
    }

    #[test]
    fn only_one_command_claims_a_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("x.claim");
        assert!(claim_refresh(&path));
        assert!(!claim_refresh(&path));
        fs::remove_file(&path).unwrap();
        assert!(claim_refresh(&path));
        // Nowhere to write: no claim, so no refresh is started.
        assert!(!claim_refresh(
            &tmp.path().join("missing-dir").join("x.claim")
        ));
    }

    #[test]
    fn identity_is_the_session_user_or_the_api_key() {
        let a1 = jwt_for(r#"{"sub":"user_a","exp":1}"#);
        let a2 = jwt_for(r#"{"sub":"user_a","exp":2}"#);
        let b = jwt_for(r#"{"sub":"user_b","exp":1}"#);
        // A refreshed token of the same user keeps the identity; another user does not.
        assert_eq!(identity_of_bearer(&a1), "sub:user_a");
        assert_eq!(identity_of_bearer(&a1), identity_of_bearer(&a2));
        assert_ne!(identity_of_bearer(&a1), identity_of_bearer(&b));
        assert_eq!(identity_of_bearer("plainkey"), "key:plainkey");
        assert_eq!(identity_of_bearer("a.b.c"), "key:a.b.c");
        assert_eq!(jwt_subject(&jwt_for(r#"{"exp":1}"#)), None);
    }

    #[test]
    fn cache_key_separates_identities_and_workspaces() {
        let base = cache_key("sub:user_a", Some("ws1"));
        assert_eq!(base, cache_key("sub:user_a", Some("ws1")));
        assert_ne!(base, cache_key("sub:user_a", Some("ws2")));
        assert_ne!(base, cache_key("sub:user_a", None));
        assert_ne!(base, cache_key("sub:user_b", Some("ws1")));
        assert_ne!(base, cache_key("key:secret", Some("ws1")));
        assert!(!cache_key("key:secret", None).contains("secret"));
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
    fn notice_is_not_shown_after_the_pause_time_it_names() {
        let mut n = notice();
        n.block_at_unix = Some(3_000);
        let c = cache("a", 1_000, 5_000, Some(n));
        assert!(notice_to_show(Some(&c), "a", 2_999).is_some());
        assert!(notice_to_show(Some(&c), "a", 3_000).is_none());
    }

    #[test]
    fn stale_claim_is_taken_over_by_one_command_only() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("x.claim");
        fs::write(&path, "").unwrap();
        let old = SystemTime::now() - STALE_CLAIM - Duration::from_secs(5);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(claim_refresh(&path));
        // The new claim is fresh: the next command does not take it.
        assert!(!claim_refresh(&path));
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
                r#"{"notice": {"code": "payment_past_due", "message": "Pay up", "block_at": "2027-01-04T00:00:00+00:00", "block_at_unix": 1799020800, "billing_url": "https://x/billing/pricing/"}}"#,
            )
            .create();
        let got = fetch_from(&server.url(), "hd_test", Some("work_abc"));
        m.assert();
        assert_eq!(
            got,
            Some(Some(Notice {
                message: "Pay up".into(),
                billing_url: Some("https://x/billing/pricing/".into()),
                block_at_unix: Some(1_799_020_800),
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
