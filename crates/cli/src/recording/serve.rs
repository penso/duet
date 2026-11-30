//! `duet replay --serve`: a recording in duet's web viewer, on this machine.
//!
//! The page is the relay's viewer (its script and stylesheet, from
//! [`duet_relay::viewer_assets`]) with playback controls: the screen comes as
//! the same text-only states over server-sent events at `<page>/events`,
//! drawn with `textContent`, so recorded bytes never run through a
//! terminal emulator in the browser. One player is shared by every tab.
//!
//! The server listens on loopback only, under a random path, and answers
//! only requests naming a loopback host (no DNS rebinding), so neither
//! other machines nor other sites can read the recording. Controls are
//! JSON posts, which a cross-site form cannot send.

use std::{
    convert::Infallible,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use duet_relay::viewer_assets;
use futures_util::{Stream, stream};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    Kind,
    timeline::{Playhead, Timeline, clean},
};

const PAGE: &str = include_str!("../../assets/replay/index.html");
const CONTROLS: &str = include_str!("../../assets/replay/app.js");
const STYLE: &str = include_str!("../../assets/replay/app.css");

/// How often a stream looks at the clock.
const TICK: Duration = Duration::from_millis(100);

/// Speeds the page may ask for.
const SPEEDS: std::ops::RangeInclusive<f64> = 0.25..=16.0;

/// Where playback is, for every tab at once.
struct Player {
    head: Playhead,
    playing: bool,
    speed: f64,
    /// Playback was at `from` at `since`.
    from: f64,
    since: Instant,
}

impl Player {
    fn position(&self, duration: f64) -> f64 {
        if !self.playing {
            return self.from;
        }
        (self.from + self.since.elapsed().as_secs_f64() * self.speed).min(duration)
    }

    /// Restart the clock at `at`.
    fn rebase(&mut self, at: f64) {
        self.from = at;
        self.since = Instant::now();
    }
}

#[derive(Clone)]
struct Shared {
    timeline: Arc<Timeline>,
    player: Arc<Mutex<Player>>,
}

impl Shared {
    fn player(&self) -> MutexGuard<'_, Player> {
        self.player
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The viewer state at the clock's position now: the same playhead
    /// moves for every tab (back means replaying from the start).
    fn state(&self) -> String {
        let duration = self.timeline.duration();
        let mut player = self.player();
        let at = player.position(duration);
        if player.playing && at >= duration {
            player.playing = false;
            player.rebase(duration);
        }
        player.head.seek(&self.timeline, at);
        render(&self.timeline, &player.head).to_string()
    }
}

pub(crate) async fn run(timeline: Timeline, port: u16) -> anyhow::Result<()> {
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
    let addr = listener.local_addr()?;
    let mut secret = [0_u8; 16];
    getrandom::fill(&mut secret).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    let base = format!("/{}", hex::encode(secret));
    eprintln!(
        "duet: replaying `{}` at http://{addr}{base}/ (this machine only; Ctrl-C stops)",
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
    let player = Player {
        head: Playhead::new(&timeline),
        // From the start, once someone presses play.
        playing: false,
        speed: 1.0,
        from: 0.0,
        since: Instant::now(),
    };
    let shared = Shared {
        timeline: Arc::new(timeline),
        player: Arc::new(Mutex::new(player)),
    };
    let page = || async { asset(PAGE, "text/html; charset=utf-8") };
    Router::new()
        // The viewer's script fetches the page without its slash.
        .route(base, get(page))
        .route(&format!("{base}/"), get(page))
        .route(
            &format!("{base}/duet.js"),
            get(|| async { asset(viewer_assets::SCRIPT, "text/javascript; charset=utf-8") }),
        )
        .route(
            &format!("{base}/duet.css"),
            get(|| async { asset(viewer_assets::STYLE, "text/css; charset=utf-8") }),
        )
        .route(
            &format!("{base}/replay.js"),
            get(|| async { asset(CONTROLS, "text/javascript; charset=utf-8") }),
        )
        .route(
            &format!("{base}/replay.css"),
            get(|| async { asset(STYLE, "text/css; charset=utf-8") }),
        )
        .route(&format!("{base}/info"), get(info))
        .route(&format!("{base}/events"), get(events))
        .route(&format!("{base}/status"), get(status))
        .route(&format!("{base}/control"), post(control))
        .layer(middleware::from_fn(loopback_only))
        .with_state(shared)
}

fn asset(body: &'static str, kind: &'static str) -> Response {
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

/// Refuse requests whose `Host` is not this machine, then add the
/// viewer's own headers.
async fn loopback_only(request: Request, next: Next) -> Response {
    if !loopback_host(request.headers()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let set = |headers: &mut HeaderMap, name, value: &'static str| {
        headers.insert(name, HeaderValue::from_static(value));
    };
    set(headers, header::CONTENT_SECURITY_POLICY, viewer_assets::CSP);
    set(headers, header::CACHE_CONTROL, "no-store");
    set(headers, header::REFERRER_POLICY, "no-referrer");
    set(headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(headers, header::X_FRAME_OPTIONS, "DENY");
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

async fn status(State(shared): State<Shared>) -> Json<Value> {
    let duration = shared.timeline.duration();
    let player = shared.player();
    Json(json!({
        "t": player.position(duration),
        "playing": player.playing,
        "speed": player.speed,
    }))
}

/// One change to playback, from the page.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Control {
    Play,
    Pause,
    Seek(f64),
    Speed(f64),
}

async fn control(State(shared): State<Shared>, Json(control): Json<Control>) -> StatusCode {
    let duration = shared.timeline.duration();
    let mut player = shared.player();
    let at = player.position(duration);
    match control {
        Control::Play => {
            // Play from the end starts over.
            player.rebase(if at >= duration { 0.0 } else { at });
            player.playing = true;
        },
        Control::Pause => {
            player.rebase(at);
            player.playing = false;
        },
        Control::Seek(to) if to.is_finite() => player.rebase(to.clamp(0.0, duration)),
        Control::Speed(speed) if speed.is_finite() => {
            player.rebase(at);
            player.speed = speed.clamp(*SPEEDS.start(), *SPEEDS.end());
        },
        Control::Seek(_) | Control::Speed(_) => return StatusCode::BAD_REQUEST,
    }
    StatusCode::NO_CONTENT
}

/// The viewer's stream: a state whenever the frame changes.
async fn events(
    State(shared): State<Shared>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let frames = stream::unfold((shared, String::new()), |(shared, last)| async move {
        loop {
            let moved = shared.clone();
            // Seeking back replays from the start: CPU work, off the runtime.
            let state = tokio::task::spawn_blocking(move || moved.state())
                .await
                .unwrap_or_default();
            if !state.is_empty() && state != last {
                let event = Event::default().event("state").data(state.clone());
                return Some((Ok(event), (shared, state)));
            }
            tokio::time::sleep(TICK).await;
        }
    });
    Sse::new(frames).keep_alive(KeepAlive::default())
}

/// The state the viewer draws at `head`: the screen as text runs, or the
/// conversation, cleaned of control and invisible characters; with when.
pub(crate) fn render(timeline: &Timeline, head: &Playhead) -> Value {
    let mut state = match timeline.kind {
        Kind::Screen => json!({ "screen": viewer_assets::screen(head.screen()) }),
        Kind::Conversation => json!({ "conversation": clean(head.conversation()) }),
    };
    state["t"] = json!(head.at());
    state
}

#[cfg(test)]
pub(crate) fn test_router(timeline: Timeline, base: &str) -> Router {
    router(timeline, base)
}
