//! `tma replay --serve`: a minimal player page on this machine.
//!
//! The server listens on loopback only, under a random path, and answers
//! only requests naming a loopback host (no DNS rebinding), so neither
//! other machines nor other sites can read the recording. The page draws
//! frames the server renders as plain text; it never runs recorded bytes
//! through a terminal emulator in the browser.

use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Kind,
    timeline::{Playhead, Timeline, clean},
};

const PAGE: &str = include_str!("../../assets/replay/index.html");
const SCRIPT: &str = include_str!("../../assets/replay/app.js");
const STYLE: &str = include_str!("../../assets/replay/app.css");

/// Playheads kept: a few viewers each play on without seeking the
/// others back to the start.
const HEADS: usize = 4;

#[derive(Clone)]
struct Shared {
    timeline: Arc<Timeline>,
    /// Least recently used first.
    heads: Arc<Mutex<Vec<Playhead>>>,
}

pub(crate) async fn run(timeline: Timeline, port: u16) -> anyhow::Result<()> {
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
    let addr = listener.local_addr()?;
    let mut secret = [0_u8; 16];
    getrandom::fill(&mut secret).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    let base = format!("/{}", hex::encode(secret));
    eprintln!(
        "tma: replaying `{}` at http://{addr}{base}/ (this machine only; Ctrl-C stops)",
        clean(&timeline.title)
    );
    axum::serve(listener, router(timeline, &base))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

fn router(timeline: Timeline, base: &str) -> Router {
    let shared = Shared {
        timeline: Arc::new(timeline),
        heads: Arc::new(Mutex::new(Vec::new())),
    };
    Router::new()
        .route(
            &format!("{base}/"),
            get(|| async { asset(PAGE, "text/html; charset=utf-8") }),
        )
        .route(
            &format!("{base}/app.js"),
            get(|| async { asset(SCRIPT, "text/javascript; charset=utf-8") }),
        )
        .route(
            &format!("{base}/app.css"),
            get(|| async { asset(STYLE, "text/css; charset=utf-8") }),
        )
        .route(&format!("{base}/info"), get(info))
        .route(&format!("{base}/frame"), get(frame))
        .layer(middleware::from_fn(loopback_only))
        .with_state(shared)
}

fn asset(body: &'static str, kind: &'static str) -> Response {
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

/// Refuse requests whose `Host` is not this machine, then add headers
/// that keep the page to itself.
async fn loopback_only(request: Request, next: Next) -> Response {
    if !loopback_host(request.headers()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let set = |headers: &mut HeaderMap, name, value: &'static str| {
        headers.insert(name, HeaderValue::from_static(value));
    };
    set(
        headers,
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
         frame-ancestors 'none'",
    );
    set(headers, header::CACHE_CONTROL, "no-store");
    set(headers, header::REFERRER_POLICY, "no-referrer");
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    response
}

fn loopback_host(headers: &HeaderMap) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    };
    matches!(name, "127.0.0.1" | "localhost" | "[::1]")
}

async fn info(State(shared): State<Shared>) -> Json<Value> {
    let timeline = &shared.timeline;
    let events: Vec<Value> = timeline
        .events()
        .map(|(t, text)| json!({ "t": t, "text": clean(text) }))
        .collect();
    Json(json!({
        "title": clean(&timeline.title),
        "kind": match timeline.kind {
            Kind::Screen => "screen",
            Kind::Conversation => "conversation",
        },
        "duration": timeline.duration(),
        "events": events,
    }))
}

#[derive(Deserialize)]
struct At {
    t: f64,
}

async fn frame(
    State(shared): State<Shared>,
    Query(at): Query<At>,
) -> Result<Json<Value>, StatusCode> {
    if !at.t.is_finite() {
        return Err(StatusCode::BAD_REQUEST);
    }
    // Seeking back replays from the start: CPU work, off the runtime.
    tokio::task::spawn_blocking(move || {
        let mut head = take_head(&shared, at.t);
        head.seek(&shared.timeline, at.t);
        let frame = render(&shared.timeline, &head);
        let mut heads = shared
            .heads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if heads.len() >= HEADS {
            heads.remove(0);
        }
        heads.push(head);
        Json(frame)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

/// The playhead closest before `t` (the cheapest to move there), else a
/// new one.
fn take_head(shared: &Shared, t: f64) -> Playhead {
    let mut heads = shared
        .heads
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let best = heads
        .iter()
        .enumerate()
        .filter(|(_, head)| head.at() <= t)
        .max_by(|(_, a), (_, b)| a.at().total_cmp(&b.at()))
        .map(|(index, _)| index);
    match best {
        Some(index) => heads.remove(index),
        None => Playhead::new(&shared.timeline),
    }
}

pub(crate) fn render(timeline: &Timeline, head: &Playhead) -> Value {
    let text = match timeline.kind {
        Kind::Screen => head.screen().contents(),
        Kind::Conversation => head.conversation().to_owned(),
    };
    json!({
        "t": head.at(),
        "text": clean(&text),
        "event": head.event().map(|(t, text)| json!({ "t": t, "text": clean(text) })),
    })
}

#[cfg(test)]
pub(crate) fn test_router(timeline: Timeline, base: &str) -> Router {
    router(timeline, base)
}
