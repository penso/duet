//! Relay-wide counters, served in the Prometheus text format. They never
//! name a session, a guest, or an address.

use std::{
    fmt::Write as _,
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{extract::State, http::header, response::IntoResponse};

use crate::AppState;

/// Why a request was refused before it reached a session.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Refusal {
    RelayFull,
    TooManySessionsFromIp,
    SessionRate,
    GuestRate,
    TooManyGuests,
}

impl Refusal {
    const ALL: [Self; 5] = [
        Self::RelayFull,
        Self::TooManySessionsFromIp,
        Self::SessionRate,
        Self::GuestRate,
        Self::TooManyGuests,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::RelayFull => "relay_full",
            Self::TooManySessionsFromIp => "sessions_per_ip",
            Self::SessionRate => "session_rate",
            Self::GuestRate => "guest_rate",
            Self::TooManyGuests => "guests_per_session",
        }
    }
}

#[derive(Default)]
pub(crate) struct Metrics {
    sessions_opened: AtomicU64,
    sessions_idle_closed: AtomicU64,
    guest_calls: AtomicU64,
    host_bytes: AtomicU64,
    refused: [AtomicU64; Refusal::ALL.len()],
}

impl Metrics {
    pub(crate) fn session_opened(&self) {
        self.sessions_opened.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn session_idle_closed(&self) {
        self.sessions_idle_closed.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn guest_call(&self) {
        self.guest_calls.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn host_bytes(&self, bytes: usize) {
        self.host_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub(crate) fn refused(&self, why: Refusal) {
        self.refused[why as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn render(&self, sessions_live: usize) -> String {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let mut out = String::new();
        let mut metric = |name: &str, kind: &str, help: &str, value: u64| {
            let _ = writeln!(
                out,
                "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {value}"
            );
        };
        metric(
            "duet_sessions_live",
            "gauge",
            "Sessions open now.",
            sessions_live as u64,
        );
        metric(
            "duet_sessions_opened_total",
            "counter",
            "Sessions opened.",
            get(&self.sessions_opened),
        );
        metric(
            "duet_sessions_idle_closed_total",
            "counter",
            "Sessions closed for being idle.",
            get(&self.sessions_idle_closed),
        );
        metric(
            "duet_guest_calls_total",
            "counter",
            "Guest MCP requests served.",
            get(&self.guest_calls),
        );
        metric(
            "duet_host_bytes_total",
            "counter",
            "Bytes received from hosts.",
            get(&self.host_bytes),
        );
        let _ = writeln!(
            out,
            "# HELP duet_refused_total Requests refused by a limit.\n# TYPE duet_refused_total counter"
        );
        for why in Refusal::ALL {
            let _ = writeln!(
                out,
                "duet_refused_total{{reason=\"{}\"}} {}",
                why.label(),
                get(&self.refused[why as usize])
            );
        }
        out
    }
}

pub(crate) async fn healthz() -> &'static str {
    "ok\n"
}

pub(crate) async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        state.metrics.render(state.sessions.len()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_prometheus_text() {
        let metrics = Metrics::default();
        metrics.session_opened();
        metrics.refused(Refusal::GuestRate);
        metrics.refused(Refusal::GuestRate);
        metrics.host_bytes(10);
        let text = metrics.render(1);
        assert!(text.contains("\nduet_sessions_live 1\n"), "{text}");
        assert!(text.contains("\nduet_sessions_opened_total 1\n"), "{text}");
        assert!(
            text.contains("duet_refused_total{reason=\"guest_rate\"} 2\n"),
            "{text}"
        );
        assert!(
            text.contains("duet_refused_total{reason=\"relay_full\"} 0\n"),
            "{text}"
        );
        assert!(text.contains("\nduet_host_bytes_total 10\n"), "{text}");
    }
}
