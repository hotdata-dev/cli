//! Blocking HTTP client for endpoints with no SDK operation.
//!
//! The SDK seam (`src/client/sdk.rs`) covers the generated API surface, but a
//! handful of callers stay on hand-rolled `reqwest::blocking`:
//!
//! * the PKCE / OAuth token endpoints (`/o/token/`, `/v1/auth/token`) — owned
//!   by `jwt.rs`, no SDK equivalent for the `authorization_code` grant;
//! * credential probing (`credentials.rs`), support reports (`support.rs`),
//!   and the ingest API client (`ingest.rs`).
//!
//! This module owns only the timeout-bounded client builder they share. Token
//! freshness is `jwt::ensure_access_token`'s job (proactive refresh at the 30s
//! leeway), so nothing here retries on 401.

use std::time::Duration;

/// Cap on any single (non-upload) HTTP request. Connection create + synchronous
/// schema discovery against a slow remote catalog can take over a minute, so
/// this is generous; 5 minutes bounds the worst case if the server hangs.
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// TCP keepalive cadence. Without this, macOS drops a TCP connection that has
/// been quiet (e.g. while the server does slow synchronous work) and reqwest
/// surfaces it as "error sending request" even though the request completed
/// server-side.
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// A timeout-bounded blocking client for ordinary raw requests (token mints,
/// session mints, arbitrary GETs).
pub fn build_http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(HTTP_REQUEST_TIMEOUT)
        .tcp_keepalive(TCP_KEEPALIVE_INTERVAL)
        .build()
        .expect("reqwest blocking client should always build with these defaults")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_client_builds() {
        let _ = build_http_client();
    }
}
