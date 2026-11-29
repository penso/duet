//! A terminal screen as the web pages draw it: rows of styled runs.
//!
//! Nothing here is HTML. Runs carry plain text that the page puts in the
//! document with `textContent`, and colors that are always `#rrggbb` made
//! here from the cell's color, so terminal output (untrusted) never
//! becomes markup or CSS of its own.

use serde::Serialize;
use vt100::{Cell, Color, Screen};

/// One run of cells sharing a style.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Run {
    pub(crate) t: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bg: Option<String>,
    /// Bold, italic, underline, and dim, as `b`, `i`, `u`, `d`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) s: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Grid {
    pub(crate) cols: u16,
    pub(crate) rows: Vec<Vec<Run>>,
    /// Row and column of the cursor, unless it is hidden.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cursor: Option<(u16, u16)>,
}

#[derive(PartialEq, Eq)]
struct Style {
    fg: Option<String>,
    bg: Option<String>,
    s: String,
}

fn style(cell: &Cell) -> Style {
    let (mut fg, mut bg) = (color(cell.fgcolor()), color(cell.bgcolor()));
    if cell.inverse() {
        // The page's own colors stand in for the defaults.
        (fg, bg) = (
            Some(bg.unwrap_or_else(|| DEFAULT_BG.into())),
            Some(fg.unwrap_or_else(|| DEFAULT_FG.into())),
        );
    }
    let flags = [
        (cell.bold(), 'b'),
        (cell.italic(), 'i'),
        (cell.underline(), 'u'),
        (cell.dim(), 'd'),
    ];
    Style {
        fg,
        bg,
        s: flags.iter().filter(|(on, _)| *on).map(|(_, c)| c).collect(),
    }
}

/// The page's default colors, used for inverse video.
const DEFAULT_FG: &str = "#d7dae0";
const DEFAULT_BG: &str = "#14161a";

/// The 16 basic colors, as most terminals draw them.
const BASIC: [(u8, u8, u8); 16] = [
    (0x1d, 0x1f, 0x21),
    (0xcc, 0x66, 0x66),
    (0xb5, 0xbd, 0x68),
    (0xf0, 0xc6, 0x74),
    (0x81, 0xa2, 0xbe),
    (0xb2, 0x94, 0xbb),
    (0x8a, 0xbe, 0xb7),
    (0xc5, 0xc8, 0xc6),
    (0x66, 0x66, 0x66),
    (0xd5, 0x4e, 0x53),
    (0xb9, 0xca, 0x4a),
    (0xe7, 0xc5, 0x47),
    (0x7a, 0xa6, 0xda),
    (0xc3, 0x97, 0xd8),
    (0x70, 0xc0, 0xb1),
    (0xea, 0xea, 0xea),
];

pub(crate) fn color(color: Color) -> Option<String> {
    let (r, g, b) = match color {
        Color::Default => return None,
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Idx(index) => indexed(index),
    };
    Some(format!("#{r:02x}{g:02x}{b:02x}"))
}

/// xterm's 256-color palette: 16 basic, a 6×6×6 cube, 24 grays.
fn indexed(index: u8) -> (u8, u8, u8) {
    match index {
        0..=15 => BASIC[usize::from(index)],
        16..=231 => {
            let n = index - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (level(n / 36), level((n / 6) % 6), level(n % 6))
        },
        232..=255 => {
            let v = 8 + (index - 232) * 10;
            (v, v, v)
        },
    }
}

/// Cells after the last one with content or a background are dropped, so
/// short lines stay short.
pub(crate) fn grid(screen: &Screen) -> Grid {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let rows = (0..rows)
        .map(|row| {
            let mut runs: Vec<Run> = Vec::new();
            let mut current: Option<Style> = None;
            let mut kept = 0;
            for col in 0..cols {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let text = match cell.contents() {
                    "" => " ",
                    text => text,
                };
                let cell_style = style(cell);
                if current.as_ref() != Some(&cell_style) {
                    runs.push(Run {
                        t: String::new(),
                        fg: cell_style.fg.clone(),
                        bg: cell_style.bg.clone(),
                        s: cell_style.s.clone(),
                    });
                    current = Some(cell_style);
                }
                if let Some(run) = runs.last_mut() {
                    run.t.push_str(text);
                    if cell.has_contents() || run.bg.is_some() {
                        kept = runs.len();
                    }
                }
            }
            runs.truncate(kept);
            if let Some(last) = runs.last_mut()
                && last.bg.is_none()
            {
                last.t.truncate(last.t.trim_end().len());
            }
            runs
        })
        .collect();
    let cursor = (!screen.hide_cursor()).then(|| screen.cursor_position());
    Grid { cols, rows, cursor }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(bytes: &[u8]) -> vt100::Parser {
        let mut parser = vt100::Parser::new(
            std::num::NonZeroU16::MIN.saturating_add(4),
            std::num::NonZeroU16::MIN.saturating_add(39),
            0,
        );
        parser.process(bytes);
        parser
    }

    #[test]
    fn markup_in_output_stays_text() {
        let parser = screen(b"<script>alert(1)</script>\r\n\x1b[31;1mred\x1b[0m plain");
        let grid = grid(parser.screen());
        assert_eq!(grid.cols, 40);
        let first = &grid.rows[0];
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].t, "<script>alert(1)</script>");
        let second = &grid.rows[1];
        assert_eq!(second[0].t, "red");
        assert_eq!(second[0].fg.as_deref(), Some("#cc6666"));
        assert_eq!(second[0].s, "b");
        assert_eq!(second[1].t, " plain");
        assert!(grid.rows[2].is_empty(), "empty rows send nothing");
    }

    #[test]
    fn colors_are_always_hex() {
        assert_eq!(color(Color::Default), None);
        assert_eq!(color(Color::Rgb(1, 2, 255)).as_deref(), Some("#0102ff"));
        assert_eq!(color(Color::Idx(16)).as_deref(), Some("#000000"));
        assert_eq!(color(Color::Idx(231)).as_deref(), Some("#ffffff"));
        assert_eq!(color(Color::Idx(232)).as_deref(), Some("#080808"));
        assert_eq!(color(Color::Idx(255)).as_deref(), Some("#eeeeee"));
        let parser = screen(b"\x1b[7minv\x1b[0m");
        let grid = grid(parser.screen());
        assert_eq!(grid.rows[0][0].bg.as_deref(), Some(DEFAULT_FG));
    }
}
