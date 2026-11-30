//! What the agent makes the host terminal do cannot hide the approval bar
//! or answer it: a scroll region with origin mode never moves the bar's
//! rows, and the terminal's replies on stdin are never taken for keys.

use tokio::sync::oneshot;

use super::*;

const ROWS: u16 = 24;
const COLS: u16 = 80;

#[test]
fn origin_mode_never_moves_the_bar() -> std::io::Result<()> {
    // A question that wraps over three rows of the bar.
    let text = format!(
        "guest wants to send prompt \"FIRST {} MIDDLE {} LAST\"",
        "a".repeat(52),
        "b".repeat(34)
    );
    for region in [(1, 5), (3, 24), (2, 24)] {
        let mut overlay = Overlay::new(ROWS, COLS);
        let mut out = Vec::new();
        for row in 1..=ROWS {
            overlay.output(
                &mut out,
                format!("\x1b[{row};1Hprogram row {row}").as_bytes(),
            )?;
        }
        let (top, bottom) = region;
        overlay.output(&mut out, format!("\x1b[{top};{bottom}r\x1b[?6h").as_bytes())?;
        let (reply, mut answer) = oneshot::channel();
        overlay.ask(
            &mut out,
            Question {
                text: text.clone(),
                reply,
            },
        )?;
        let bar = overlay.lines(ROWS, COLS);
        overlay.output(&mut out, b"\x1b[1;1H")?;
        let mut terminal = parser(ROWS, COLS);
        terminal.process(&out);
        let rows: Vec<String> = terminal.screen().rows(0, COLS).collect();
        let shown = &rows[rows.len() - bar.len()..];
        assert!(
            shown
                .iter()
                .map(|row| row.trim_end())
                .eq(bar.iter().map(|line| line.trim_end())),
            "region {region:?}: the bar is not whole on the bottom rows:\n{}",
            rows.join("\n")
        );
        // The program's origin mode is its own again: home is its region's
        // first row.
        terminal.process(b"\x1b[1;1H");
        assert_eq!(terminal.screen().cursor_position().0, top - 1, "{region:?}");
        overlay.arm_now();
        overlay.key(&mut Vec::new(), b"y")?;
        assert_eq!(answer.try_recv().ok(), Some(Answer::Once));
    }
    Ok(())
}

/// A terminal's reply to the agent's query, split across reads, never
/// answers a question; the person's own key does.
#[test]
fn a_split_terminal_reply_never_answers() -> std::io::Result<()> {
    let mut overlay = Overlay::new(ROWS, COLS);
    let mut out = Vec::new();
    let (reply, mut answer) = oneshot::channel();
    overlay.ask(
        &mut out,
        Question {
            text: "guest Bob (codex, g2) asks for mode bypass".into(),
            reply,
        },
    )?;
    overlay.arm_now();
    for read in [&b"\x1b[24;80"[..], b"R", b"\x1b[?1;2$", b"y", b"yes"] {
        overlay.key(&mut out, read)?;
        assert!(answer.try_recv().is_err(), "{read:?} answered");
    }
    std::thread::sleep(Duration::from_millis(60));
    overlay.key(&mut out, b"n")?;
    assert_eq!(answer.try_recv().ok(), Some(Answer::Deny));
    Ok(())
}
