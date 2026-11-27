//! `tma share`: run an agent in a local PTY and stream it to a relay.

use std::{
    ffi::OsString,
    io::{IsTerminal, Read, Write},
    path::Path,
    time::Duration,
};

use anyhow::{Context, bail};
use futures_util::{SinkExt, StreamExt};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use tma_protocol::{
    Mode,
    wire::{HOST_PATH, HostMessage, MAX_FRAME_BYTES, RelayMessage, TermSize},
};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use crate::invite;

pub(crate) struct ShareArgs {
    pub(crate) relay: String,
    pub(crate) mode: Mode,
    pub(crate) ttl: Duration,
    pub(crate) agent: Vec<OsString>,
}

/// Output chunks waiting for the relay. Bounded, so a stuck relay slows
/// the stream instead of growing memory.
const OUTPUT_QUEUE: usize = 1_024;

const RESIZE_POLL: Duration = Duration::from_millis(250);

pub(crate) async fn run(args: ShareArgs) -> anyhow::Result<i32> {
    let Some(program) = args.agent.first() else {
        bail!("missing agent command");
    };
    let label = Path::new(program).file_name().map_or_else(
        || "agent".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let interactive = std::io::stdin().is_terminal();
    let size = terminal_size();

    let relay = args.relay.trim_end_matches('/');
    let ws_url = websocket_url(relay)?;
    let config = WebSocketConfig::default().max_message_size(Some(MAX_FRAME_BYTES));
    let (mut socket, _) =
        tokio_tungstenite::connect_async_with_config(&ws_url, Some(config), false)
            .await
            .with_context(|| format!("could not reach the relay at {relay}"))?;
    let open = HostMessage::Open {
        mode: args.mode,
        ttl_secs: args.ttl.as_secs(),
        size,
        label: label.clone(),
    };
    socket
        .send(Message::Text(serde_json::to_string(&open)?.into()))
        .await?;
    let join_path = match socket.next().await {
        Some(Ok(Message::Text(text))) => match serde_json::from_str(&text)? {
            RelayMessage::Opened { join_path, .. } => join_path,
            RelayMessage::Error { message } => bail!("relay refused the session: {message}"),
        },
        other => bail!("relay closed before opening the session: {other:?}"),
    };

    let link = format!("{relay}{join_path}");
    eprint!("{}", invite::banner(&label, args.mode, args.ttl, &link));
    if interactive {
        eprint!("Press Enter to start {label} (Ctrl-C to cancel) ");
        tokio::task::spawn_blocking(|| std::io::stdin().read_line(&mut String::new())).await??;
    }

    let pty = native_pty_system().openpty(pty_size(size))?;
    let mut command = CommandBuilder::new(program);
    command.args(&args.agent[1..]);
    command.cwd(std::env::current_dir()?);
    let mut child = pty
        .slave
        .spawn_command(command)
        .with_context(|| format!("could not start {label}"))?;
    drop(pty.slave);
    let master = pty.master;
    let mut reader = master.try_clone_reader()?;
    let mut writer = master.take_writer()?;

    let _raw = interactive.then(RawMode::enable).transpose()?;

    // PTY output: to our terminal first, then to the relay.
    let (output_tx, mut output_rx) = mpsc::channel::<Vec<u8>>(OUTPUT_QUEUE);
    std::thread::spawn(move || {
        let mut stdout = std::io::stdout();
        let mut buf = [0_u8; 16 * 1024];
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            let chunk = &buf[..n];
            if stdout
                .write_all(chunk)
                .and_then(|()| stdout.flush())
                .is_err()
            {
                break;
            }
            // The relay may be gone; keep the local session working.
            let _ = output_tx.blocking_send(chunk.to_vec());
        }
    });
    // Our keyboard: to the agent. Ends with the process.
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0_u8; 4 * 1024];
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            if writer
                .write_all(&buf[..n])
                .and_then(|()| writer.flush())
                .is_err()
            {
                break;
            }
        }
    });

    let mut exit = tokio::task::spawn_blocking(move || child.wait());
    let mut resize = tokio::time::interval(RESIZE_POLL);
    let mut current = size;
    let mut relay_up = true;
    let status = loop {
        tokio::select! {
            status = &mut exit => break status??,
            Some(chunk) = output_rx.recv(), if relay_up => {
                relay_up = socket.send(Message::Binary(chunk.into())).await.is_ok();
            },
            _ = resize.tick() => {
                let now = terminal_size();
                if now != current {
                    current = now;
                    master.resize(pty_size(now))?;
                    if relay_up {
                        let resize = serde_json::to_string(&HostMessage::Resize { size: now })?;
                        relay_up = socket.send(Message::Text(resize.into())).await.is_ok();
                    }
                }
            },
            incoming = socket.next(), if relay_up => {
                relay_up = matches!(incoming, Some(Ok(_)));
            },
        }
    };
    drop(_raw);
    let _ = socket.close(None).await;
    eprintln!("\r\ntma: {label} exited; the share is closed.");
    Ok(i32::try_from(status.exit_code()).unwrap_or(1))
}

fn websocket_url(relay: &str) -> anyhow::Result<String> {
    let rest = if let Some(rest) = relay.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = relay.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        bail!("relay must be an http:// or https:// URL, got `{relay}`");
    };
    Ok(format!("{rest}{HOST_PATH}"))
}

fn terminal_size() -> TermSize {
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    TermSize { cols, rows }
}

fn pty_size(size: TermSize) -> PtySize {
    PtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// Raw mode for the host's terminal, restored on drop even on error.
struct RawMode;

impl RawMode {
    fn enable() -> std::io::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_urls_map_to_websockets() -> anyhow::Result<()> {
        assert_eq!(
            websocket_url("http://127.0.0.1:7878")?,
            "ws://127.0.0.1:7878/host"
        );
        assert_eq!(
            websocket_url("https://tma.example")?,
            "wss://tma.example/host"
        );
        assert!(websocket_url("tma.example").is_err());
        Ok(())
    }
}
