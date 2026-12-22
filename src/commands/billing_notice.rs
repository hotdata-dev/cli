//! Past-due billing warning.
//!
//! When an organization's payment fails, the API keeps working while the
//! payment is retried. If the retries run out the subscription ends, and the
//! API then answers `402`. While the payment is past due the control plane
//! adds three headers to responses the CLI already asks it for:
//!
//! * `X-Hotdata-Billing-Notice`: the message;
//! * `X-Hotdata-Billing-Notice-Until`: the Unix time the pause is expected;
//! * `X-Hotdata-Billing-Url`: where an owner fixes it.
//!
//! [`note`] keeps the message when a response carries them, and
//! [`print_pending`] prints it on stderr once, as the command exits: after its
//! output, and never in the middle of a spinner or a `--debug` trace. Nothing
//! here makes a request or keeps state between runs.
//!
//! Only the control plane (the webapp) sends the headers, and the CLI can only
//! read the responses it fetches itself. Those are: the raw calls through
//! `util::send_debug*` (the session token refresh, which a logged-in CLI makes
//! every few minutes; workspace lookups for login and an API key; ingest and
//! support calls) and the runtime-status probe in `client::sdk`. Calls made
//! through the generated SDK client (`workspaces list`, and everything on the
//! data plane) do not pass through here: the SDK returns the body only, and
//! the data plane sends no notice. So the warning shows on some commands, not all;
//! once the subscription has ended the API's own `402` says why.
//!
//! Human convenience only, on the update check's rule: an interactive session
//! with stderr on a terminal, and nothing once `HOTDATA_NO_BILLING_NOTICE` is
//! set.

use crate::style::Stylize;
use crate::util;
use reqwest::header::HeaderMap;
use std::io::IsTerminal;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

const NOTICE_HEADER: &str = "x-hotdata-billing-notice";
const UNTIL_HEADER: &str = "x-hotdata-billing-notice-until";
const URL_HEADER: &str = "x-hotdata-billing-url";
/// Longest message printed: a header is not trusted to be short.
const MAX_MESSAGE_CHARS: usize = 400;

/// The warning to print when the command exits: the first one seen.
static PENDING: OnceLock<String> = OnceLock::new();

/// Same rule as the update check (`update::should_check`).
fn disabled() -> bool {
    !std::io::stderr().is_terminal()
        || !util::is_interactive()
        || std::env::var_os("HOTDATA_NO_BILLING_NOTICE").is_some()
}

/// A header's text with control characters removed, so it cannot move the
/// cursor or recolor the terminal. Decoded leniently: a byte that is not ASCII
/// (a curly quote, a dash) must not make the whole warning disappear.
fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = headers.get(name)?;
    let text: String = String::from_utf8_lossy(value.as_bytes())
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The warning these response headers ask for, or None: no notice, or one
/// whose pause time has passed (the message is about the time before it). A
/// pause time that does not parse is ignored and the message still shown.
fn from_headers(headers: &HeaderMap, now: u64) -> Option<String> {
    let message: String = header(headers, NOTICE_HEADER)?
        .chars()
        .take(MAX_MESSAGE_CHARS)
        .collect();
    let until = header(headers, UNTIL_HEADER).and_then(|v| v.parse::<u64>().ok());
    if until.is_some_and(|at| now >= at) {
        return None;
    }
    // Only a web link is printed as one, and whole: a cut link points somewhere else.
    let url = header(headers, URL_HEADER).filter(|u| {
        (u.starts_with("https://") || u.starts_with("http://"))
            && u.chars().count() <= MAX_MESSAGE_CHARS
    });
    Some(match url {
        Some(url) => format!("warning: {message}\n  {url}"),
        None => format!("warning: {message}"),
    })
}

/// Keep the past-due warning a control-plane response carries, if any, for
/// [`print_pending`]. The first one seen in the process wins. No network, no
/// files; never fails.
pub fn note(headers: &HeaderMap) {
    if PENDING.get().is_some() || !headers.contains_key(NOTICE_HEADER) {
        return;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(text) = from_headers(headers, now) {
        let _ = PENDING.set(text);
    }
}

/// Print the kept warning, if any. Called once as the process exits.
pub fn print_pending() {
    if let Some(text) = PENDING.get()
        && !disabled()
    {
        eprintln!("{}", text.as_str().yellow());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                reqwest::header::HeaderValue::from_bytes(value.as_bytes()).unwrap(),
            );
        }
        map
    }

    const MESSAGE: &str = "Your last payment failed. Update your payment method now.";

    #[test]
    fn no_header_no_warning() {
        assert_eq!(from_headers(&HeaderMap::new(), 100), None);
        assert_eq!(from_headers(&headers(&[(NOTICE_HEADER, "  ")]), 100), None);
        // The other two alone say nothing.
        let only_rest = headers(&[(UNTIL_HEADER, "200"), (URL_HEADER, "https://x/billing/")]);
        assert_eq!(from_headers(&only_rest, 100), None);
    }

    #[test]
    fn message_and_link_are_shown() {
        let h = headers(&[
            ("X-Hotdata-Billing-Notice", MESSAGE),
            ("X-Hotdata-Billing-Notice-Until", "200"),
            (
                "X-Hotdata-Billing-Url",
                "https://app.hotdata.dev/billing/pricing/",
            ),
        ]);
        assert_eq!(
            from_headers(&h, 100).unwrap(),
            format!("warning: {MESSAGE}\n  https://app.hotdata.dev/billing/pricing/")
        );
    }

    #[test]
    fn not_shown_once_the_pause_time_has_passed() {
        let h = headers(&[(NOTICE_HEADER, MESSAGE), (UNTIL_HEADER, "200")]);
        assert!(from_headers(&h, 199).is_some());
        assert_eq!(from_headers(&h, 200), None);
    }

    #[test]
    fn a_pause_time_that_does_not_parse_still_shows_the_message() {
        for until in ["soon", "-5", "1.5e9"] {
            let h = headers(&[(NOTICE_HEADER, MESSAGE), (UNTIL_HEADER, until)]);
            assert_eq!(
                from_headers(&h, 100).unwrap(),
                format!("warning: {MESSAGE}")
            );
        }
    }

    #[test]
    fn only_a_web_link_is_printed() {
        let h = headers(&[
            (NOTICE_HEADER, MESSAGE),
            (URL_HEADER, "javascript:alert(1)"),
        ]);
        assert_eq!(
            from_headers(&h, 100).unwrap(),
            format!("warning: {MESSAGE}")
        );
    }

    #[test]
    fn control_characters_and_overlong_text_are_dropped() {
        let h = headers(&[(NOTICE_HEADER, "pay\tnow")]);
        assert_eq!(from_headers(&h, 100).unwrap(), "warning: paynow");
        let long = "x".repeat(MAX_MESSAGE_CHARS + 50);
        let h = headers(&[(NOTICE_HEADER, long.as_str())]);
        let shown = from_headers(&h, 100).unwrap();
        assert_eq!(shown.len(), "warning: ".len() + MAX_MESSAGE_CHARS);
    }

    #[test]
    fn text_that_is_not_ascii_is_still_shown() {
        // A curly apostrophe and a dash, as UTF-8 bytes in the header.
        let h = headers(&[(
            NOTICE_HEADER,
            "Your organization\u{2019}s payment failed \u{2014} update it",
        )]);
        assert_eq!(
            from_headers(&h, 100).unwrap(),
            "warning: Your organization\u{2019}s payment failed \u{2014} update it"
        );
    }

    #[test]
    fn an_overlong_link_is_left_out_not_cut() {
        let long = format!("https://app.hotdata.dev/{}", "x".repeat(MAX_MESSAGE_CHARS));
        let h = headers(&[(NOTICE_HEADER, MESSAGE), (URL_HEADER, long.as_str())]);
        assert_eq!(
            from_headers(&h, 100).unwrap(),
            format!("warning: {MESSAGE}")
        );
    }
}
