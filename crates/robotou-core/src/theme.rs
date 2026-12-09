//! Colours for highlight captures. The map from capture name to style lives here, not in the
//! editor, so that other panes (the SQL tab later) can reuse it.

use ratatui::style::{Color, Modifier, Style};

/// Track and thumb styles for a scrollbar. The different characters keep it legible without
/// colour; an unfocused pane stays quiet.
pub fn scrollbar_styles(focused: bool) -> (Style, Style) {
    let track = Style::default().fg(Color::Indexed(if focused { 240 } else { 237 }));
    let thumb = Style::default().fg(if focused {
        Color::Gray
    } else {
        Color::DarkGray
    });
    (track, thumb)
}

/// Style for a highlight capture such as `keyword`, `function.macro` or `diff.plus`.
///
/// An exact name wins over the group: the group is the part before the first `.`, so
/// `function.call` falls back to `function`. Unknown names get the default style.
pub fn style_for_capture(name: &str) -> Style {
    let exact = match name {
        "function.macro" | "attribute" => Some(Style::default().fg(Color::LightMagenta)),
        "constant.builtin" => Some(Style::default().fg(Color::Cyan)),
        "text.title" => Some(
            Style::default()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::BOLD),
        ),
        "text.emphasis" => Some(Style::default().add_modifier(Modifier::ITALIC)),
        "text.strong" => Some(Style::default().add_modifier(Modifier::BOLD)),
        "text.uri" | "text.reference" => Some(
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::UNDERLINED),
        ),
        "diff.plus" => Some(Style::default().fg(Color::Green)),
        "diff.minus" => Some(Style::default().fg(Color::Red)),
        "diff.hunk" => Some(Style::default().fg(Color::Cyan)),
        "diff.header" => Some(Style::default().add_modifier(Modifier::BOLD)),
        _ => None,
    };
    if let Some(style) = exact {
        return style;
    }
    let group = name.split('.').next().unwrap_or(name);
    match group {
        "keyword" => Style::default().fg(Color::Magenta),
        "function" => Style::default().fg(Color::Blue),
        "type" => Style::default().fg(Color::Yellow),
        "module" => Style::default().fg(Color::LightYellow),
        "string" => Style::default().fg(Color::Green),
        "comment" => Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC),
        "number" | "constant" => Style::default().fg(Color::Cyan),
        "property" => Style::default().fg(Color::LightBlue),
        "tag" => Style::default().fg(Color::Red),
        "constructor" => Style::default().fg(Color::Yellow),
        "escape" => Style::default().fg(Color::LightGreen),
        "text" => Style::default().fg(Color::LightBlue),
        _ => Style::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_exact_names_resolve() {
        assert_eq!(style_for_capture("keyword").fg, Some(Color::Magenta));
        assert_eq!(
            style_for_capture("keyword.control").fg,
            Some(Color::Magenta)
        );
        assert_eq!(style_for_capture("function.call").fg, Some(Color::Blue));
        assert_eq!(style_for_capture("type.builtin").fg, Some(Color::Yellow));
        assert_eq!(style_for_capture("string").fg, Some(Color::Green));
        assert_eq!(style_for_capture("number").fg, Some(Color::Cyan));
        assert_eq!(
            style_for_capture("function.macro").fg,
            Some(Color::LightMagenta)
        );
        assert_eq!(style_for_capture("comment").fg, Some(Color::DarkGray));
        assert!(style_for_capture("comment")
            .add_modifier
            .contains(Modifier::ITALIC));
        assert_eq!(style_for_capture("punctuation.bracket"), Style::default());
        assert_eq!(style_for_capture("variable"), Style::default());
        assert_eq!(style_for_capture("diff.plus").fg, Some(Color::Green));
        assert_eq!(style_for_capture("diff.minus").fg, Some(Color::Red));
    }
}
