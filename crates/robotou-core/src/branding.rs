//! Small text branding shared by terminal-facing robotou views.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// The carrot engineer (leaves, round glasses, work jacket) used where a bitmap
/// icon is not available. Mirrors `assets/icon/robotou.png`.
pub const CARROT_ART: [&str; 6] = [
    "   \\\\|//",
    "  .-'''-.",
    "  ( o-o )",
    "  d[=|=]b",
    "   \\___/",
    "     V",
];

/// Plain text form for command-line output.
pub fn carrot_text() -> String {
    CARROT_ART.join("\n")
}

/// Coloured terminal-cell form for the TUI.
pub fn carrot_lines() -> Vec<Line<'static>> {
    let leaves = Style::default().fg(Color::LightGreen);
    let carrot = Style::default().fg(Color::LightRed);
    let glasses = Style::default().fg(Color::Yellow);
    let jacket = Style::default().fg(Color::DarkGray);
    vec![
        Line::styled(CARROT_ART[0], leaves),
        Line::styled(CARROT_ART[1], carrot),
        Line::from(vec![
            Span::styled("  ( ", carrot),
            Span::styled("o-o", glasses),
            Span::styled(" )", carrot),
        ]),
        Line::from(vec![
            Span::styled("  d", carrot),
            Span::styled("[=|=]", jacket),
            Span::styled("b", carrot),
        ]),
        Line::styled(CARROT_ART[4], carrot),
        Line::styled(CARROT_ART[5], carrot),
    ]
}

/// Coloured form for a terminal's standard output (ANSI escapes), drawn from the
/// same cells as [`carrot_lines`].
pub fn carrot_ansi() -> String {
    carrot_lines()
        .iter()
        .map(|line| {
            let mut out = String::new();
            for span in &line.spans {
                out.push_str(ansi(span.style.fg.or(line.style.fg)));
                out.push_str(&span.content);
            }
            out.push_str("\x1b[0m");
            out
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ansi(color: Option<Color>) -> &'static str {
    match color {
        Some(Color::LightGreen) => "\x1b[92m",
        Some(Color::LightRed) => "\x1b[91m",
        Some(Color::Yellow) => "\x1b[33m",
        Some(Color::DarkGray) => "\x1b[90m",
        _ => "\x1b[0m",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn terminal_art_stays_small_and_plain_text_matches() {
        assert!(CARROT_ART.len() <= 6);
        assert!(CARROT_ART.iter().all(|line| line.width() <= 16));
        assert_eq!(carrot_text().lines().collect::<Vec<_>>(), CARROT_ART);
        for (line, plain) in carrot_lines().iter().zip(CARROT_ART) {
            let text: String = line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert_eq!(text, plain);
        }
        let stripped: String = {
            let mut out = String::new();
            let ansi = carrot_ansi();
            let mut chars = ansi.chars();
            while let Some(c) = chars.next() {
                if c == '\x1b' {
                    for c in chars.by_ref() {
                        if c == 'm' {
                            break;
                        }
                    }
                } else {
                    out.push(c);
                }
            }
            out
        };
        assert_eq!(stripped, carrot_text());
    }
}
