//! Web pages for people: a read-only viewer at the join link (for
//! browsers; agents keep getting the markdown instructions) and the
//! host's private page, where guest requests are allowed or denied.
//!
//! Both are static HTML with one script and one stylesheet from the relay,
//! under a strict Content Security Policy (no inline script or style).
//! Live state comes as JSON over server-sent events and is put in the page
//! with `textContent` only; text that goes into the HTML itself is escaped
//! with [`escape`]. Terminal output and guest text are untrusted.

mod desk;
mod host_page;
mod screen;
mod stream;
mod viewer;

use axum::{
    Router,
    http::{HeaderMap, HeaderName, HeaderValue, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use duet_protocol::{Mode, wire::View};
use serde::Serialize;

pub(crate) use desk::Desk;
pub(crate) use viewer::page as viewer_page;

use crate::{
    AppState,
    session::{SharedSession, lock},
};

/// What the pages may load and where they may connect: their own relay,
/// nothing inline, no frames, no forms.
pub(crate) const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                              connect-src 'self'; img-src 'self'; base-uri 'none'; \
                              form-action 'none'; frame-ancestors 'none'";

const SCRIPT: &str = include_str!("assets/duet.js");
const STYLE: &str = include_str!("assets/duet.css");

/// What another local server needs to show a terminal the way the viewer
/// does: `duet replay --serve` plays recordings with it.
pub mod viewer_assets {
    /// The pages' script: it draws each state from `<page>/events`.
    pub const SCRIPT: &str = super::SCRIPT;
    pub const STYLE: &str = super::STYLE;
    pub const CSP: &str = super::CSP;

    /// `screen` as the viewer draws it: rows of text runs with checked
    /// colors, never markup.
    #[must_use]
    pub fn screen(screen: &vt100::Screen) -> serde_json::Value {
        serde_json::to_value(super::screen::grid(screen)).unwrap_or_default()
    }
}

/// Routes for the host page and the pages' assets. The viewer itself is
/// served at the join link, by `invite::page`.
pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/j/{session_id}/{token}/events", get(viewer::events))
        .route("/h/{session_id}/{token}", get(host_page::page))
        .route("/h/{session_id}/{token}/events", get(host_page::events))
        .route("/h/{session_id}/{token}/answer", post(host_page::answer))
        .route("/h/{session_id}/{token}/seen", post(host_page::seen))
        .route("/h/{session_id}/{token}/command", post(host_page::command))
        .route("/h/{session_id}/{token}/revoke", post(host_page::revoke))
}

/// Assets carry no secret, so they are cached briefly and not limited.
pub(crate) fn assets() -> Router<AppState> {
    Router::new()
        .route(
            "/static/duet.js",
            get(|| async { asset("text/javascript; charset=utf-8", SCRIPT) }),
        )
        .route(
            "/static/duet.css",
            get(|| async { asset("text/css; charset=utf-8", STYLE) }),
        )
        // Browsers ask for it; the pages have no icon.
        .route(
            "/favicon.ico",
            get(|| async { axum::http::StatusCode::NO_CONTENT }),
        )
}

fn asset(content_type: &'static str, body: &'static str) -> Response {
    let mut response = (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        body,
    )
        .into_response();
    secure(response.headers_mut());
    response
}

/// Headers every web answer carries.
pub(crate) fn secure(headers: &mut HeaderMap) {
    let set = |headers: &mut HeaderMap, name: HeaderName, value: &'static str| {
        headers.insert(name, HeaderValue::from_static(value));
    };
    set(headers, header::CONTENT_SECURITY_POLICY, CSP);
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(headers, header::REFERRER_POLICY, "no-referrer");
    set(headers, header::X_FRAME_OPTIONS, "DENY");
    if !headers.contains_key(header::CACHE_CONTROL) {
        set(headers, header::CACHE_CONTROL, "no-store");
    }
}

/// An HTML page with the security headers.
pub(crate) fn html(status: axum::http::StatusCode, body: String) -> Response {
    let mut response = (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::VARY, "Accept"),
        ],
        body,
    )
        .into_response();
    secure(response.headers_mut());
    response
}

/// Whether a request for the join link comes from a browser. Agents ask
/// for markdown or plain text, or for anything; only a request naming
/// HTML and neither of those gets the page, so agents keep getting the
/// instructions.
pub(crate) fn wants_html(headers: &HeaderMap) -> bool {
    let Some(accept) = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let types: Vec<&str> = accept
        .split(',')
        .map(|part| part.split(';').next().unwrap_or_default().trim())
        .collect();
    types.contains(&"text/html")
        && !types
            .iter()
            .any(|kind| matches!(*kind, "text/markdown" | "text/plain" | "text/x-markdown"))
}

/// Text made safe to put in HTML, in elements and in quoted attributes.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// A page from its template: each `{{name}}` becomes its value, escaped.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    values
        .iter()
        .fold(template.to_owned(), |page, (name, value)| {
            page.replace(&format!("{{{{{name}}}}}"), &escape(value))
        })
}

/// What both pages show of the session.
#[derive(Serialize)]
pub(crate) struct Snapshot {
    label: String,
    mode: Mode,
    view: View,
    expires_secs: u64,
    locked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    screen: Option<screen::Grid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    conversation: Option<String>,
}

pub(crate) fn snapshot(session: &SharedSession) -> Snapshot {
    let guard = lock(session);
    let (screen, conversation) = match guard.view {
        View::Screen => (Some(screen::grid(guard.screen.screen())), None),
        View::Conversation => (None, Some(guard.conversation.clone())),
    };
    Snapshot {
        label: guard.label.clone(),
        mode: guard.mode,
        view: guard.view,
        expires_secs: guard
            .expires_at
            .saturating_duration_since(std::time::Instant::now())
            .as_secs(),
        locked: guard.guests.locked,
        screen,
        conversation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_covers_elements_and_attributes() {
        assert_eq!(
            escape(r#"<img src=x onerror="a('b')">&amp;"#),
            "&lt;img src=x onerror=&quot;a(&#39;b&#39;)&quot;&gt;&amp;amp;"
        );
        assert_eq!(escape("plain text"), "plain text");
        let page = fill(
            "<h1>{{label}}</h1><a title=\"{{label}}\">",
            &[("label", "\"><script>x</script>")],
        );
        assert!(!page.contains("<script>"), "{page}");
        assert_eq!(
            page,
            "<h1>&quot;&gt;&lt;script&gt;x&lt;/script&gt;</h1>\
             <a title=\"&quot;&gt;&lt;script&gt;x&lt;/script&gt;\">"
        );
    }

    #[test]
    fn browsers_get_html_and_agents_markdown() {
        let accept = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT, HeaderValue::from_static(value));
            wants_html(&headers)
        };
        assert!(accept(
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"
        ));
        assert!(!accept("text/markdown, text/html, */*"));
        assert!(!accept("text/plain;q=0.9, text/html"));
        assert!(!accept("*/*"));
        assert!(!accept("application/json"));
        assert!(!wants_html(&HeaderMap::new()));
    }

    #[test]
    fn the_policy_forbids_inline_code_and_framing() {
        let mut headers = HeaderMap::new();
        secure(&mut headers);
        let csp = headers
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(csp.contains("default-src 'none'"));
        assert!(csp.contains("script-src 'self';"));
        assert!(!csp.contains("unsafe"));
        assert!(csp.contains("frame-ancestors 'none'"));
        assert_eq!(
            headers.get(header::X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff"))
        );
        assert_eq!(
            headers.get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
    }

    #[test]
    fn templates_have_no_inline_code() {
        for page in [viewer::TEMPLATE, host_page::TEMPLATE] {
            assert!(!page.contains("<script>"), "inline script");
            assert!(!page.contains("style="), "inline style");
            for handler in ["onclick", "onerror", "onload", "javascript:"] {
                assert!(!page.contains(handler), "inline handler {handler}");
            }
            assert!(page.contains(r#"<script src="/static/duet.js" defer></script>"#));
        }
    }
}
