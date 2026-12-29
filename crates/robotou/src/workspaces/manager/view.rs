//! Drawing and hit testing use the same cells, including in narrow terminals.
use super::*;
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Clear, Paragraph},
    Frame,
};
use robotou_core::{cells, hitmap::contains, i18n::tr, theme, ScrollPosition, Scrollbar};

struct Layout {
    tabs: Rect,
    field: Rect,
    list: Rect,
    note: Rect,
    buttons: Rect,
}
fn row(area: Rect, n: u16) -> Rect {
    Rect::new(
        area.x,
        area.y.saturating_add(n),
        area.width,
        u16::from(n < area.height),
    )
}
fn part(area: Rect, i: usize, count: usize) -> Rect {
    let start = area.width * i as u16 / count as u16;
    let end = area.width * (i + 1) as u16 / count as u16;
    Rect::new(
        area.x + start,
        area.y,
        end.saturating_sub(start),
        area.height,
    )
}
impl Layout {
    fn new(area: Rect, editing: bool) -> Self {
        let inner = theme::window_block().inner(area);
        let bottom = inner.height.saturating_sub(if editing { 1 } else { 2 });
        let note = bottom.saturating_sub(if editing { 3 } else { 1 });
        Self {
            tabs: row(inner, 0),
            field: row(inner, 1),
            list: Rect::new(inner.x, inner.y + 2, inner.width, note.saturating_sub(2)),
            note: Rect::new(inner.x, inner.y + note, inner.width, bottom - note),
            buttons: Rect::new(
                inner.x,
                inner.y + bottom,
                inner.width,
                inner.height - bottom,
            ),
        }
    }
    fn button(&self, i: usize, count: usize) -> Rect {
        let columns = (count - (i / 4) * 4).min(4);
        part(row(self.buttons, (i / 4) as u16), i % 4, columns)
    }
    fn first(&self, selected: usize) -> usize {
        (selected + 1).saturating_sub(usize::from(self.list.height))
    }
}

impl Action {
    fn label(self, st: &PickerState) -> (&'static str, &'static str) {
        match self {
            New if st.focus == Focus::Search => ("Ctrl+N", "New"),
            New => ("n", "New"),
            SaveAs => ("Ctrl+S", "Save as"),
            Folder => ("Ctrl+O", "Folder"),
            Host => ("Ctrl+H", "Host"),
            Open => ("Enter", "Open"),
            Rename => ("F2", "Rename"),
            Close => ("Ctrl+W", "Close"),
            Delete => ("Del", "Delete"),
            Forget => ("Del", "Remove"),
            Prune => ("Ctrl+P", "Prune"),
            Submit => (
                "Ctrl+S",
                match st.form.as_ref().map(|f| f.action) {
                    Some(New) => "Create",
                    Some(Rename) => "Rename",
                    _ => "Save",
                },
            ),
            Cancel => ("Esc", "Cancel"),
        }
    }
}

fn button(frame: &mut Frame, rect: Rect, caption: &str, selected: bool) {
    let style = if selected {
        theme::header_style(true).add_modifier(Modifier::BOLD | Modifier::REVERSED)
    } else {
        theme::header_style(false)
    };
    frame.render_widget(
        Paragraph::new(cells::cut(caption, rect.width as usize))
            .centered()
            .style(style),
        rect,
    );
}

impl Field {
    fn start(&self, width: u16) -> usize {
        let mut start = self.cursor;
        let mut used = 0;
        for (i, c) in self.text[..self.cursor].char_indices().rev() {
            used += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
            if used >= usize::from(width) {
                break;
            }
            start = i;
        }
        start
    }
    fn click(&mut self, area: Rect, x: u16) {
        let start = self.start(area.width);
        let s = &self.text[start..];
        let i = cells::char_at(s, usize::from(x.saturating_sub(area.x)));
        self.cursor = start + s.char_indices().nth(i).map_or(s.len(), |(i, _)| i);
        self.select_all = false;
    }
    fn draw(&self, frame: &mut Frame, area: Rect, focused: bool, placeholder: &str) {
        if area.is_empty() {
            return;
        }
        let start = self.start(area.width);
        let style = if self.select_all && focused {
            Style::default().add_modifier(Modifier::REVERSED)
        } else if self.text.is_empty() {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default()
        };
        let value = if self.text.is_empty() {
            placeholder
        } else {
            &self.text[start..]
        };
        frame.render_widget(
            Paragraph::new(cells::cut(value, area.width as usize)).style(style),
            area,
        );
        if focused {
            frame.set_cursor_position((
                area.x + cells::width(&self.text[start..self.cursor]) as u16,
                area.y,
            ));
        }
    }
}

impl PickerState {
    pub(crate) fn render(&self, frame: &mut Frame, screen: Rect) -> Option<Scrollbar> {
        let area = crate::ui::popup_area(screen);
        let l = Layout::new(area, self.form.is_some());
        frame.render_widget(Clear, area);
        let title = match self.form.as_ref().map(|form| form.action) {
            Some(New) => "New session",
            Some(SaveAs) => "Save session as…",
            Some(Rename) => "Rename session…",
            _ => "Session manager",
        };
        frame.render_widget(
            theme::window_block().title(format!(" {} ", tr(title))),
            area,
        );
        let actions = self.actions();
        for (i, &action) in actions.iter().enumerate() {
            let rect = l.button(i, actions.len());
            let (key, label) = action.label(self);
            let label = tr(label);
            let mut caption = format!("{key} {label}");
            if cells::width(&caption) > usize::from(rect.width.saturating_sub(1)) {
                caption = label.to_owned();
            }
            button(frame, rect, &caption, self.focus == Focus::Button(action));
        }
        if let Some(form) = &self.form {
            let label = match form.action {
                Rename => format!("{} →", form.original),
                SaveAs => format!("{} · {}", tr("Save current session as"), form.original),
                _ => t!("Session name"),
            };
            frame.render_widget(
                Paragraph::new(cells::cut(&label, l.tabs.width as usize))
                    .style(theme::header_style(true)),
                l.tabs,
            );
            form.field.draw(
                frame,
                l.field,
                self.focus == Focus::Name,
                tr("Session name"),
            );
            let (note, color) = if let Some(error) = &self.note {
                (error.as_str(), Color::Yellow)
            } else {
                (
                    tr("Use letters A-Z, digits, dots, _ or -. Names cannot start with folder-."),
                    Color::DarkGray,
                )
            };
            frame.render_widget(
                Paragraph::new(note)
                    .wrap(ratatui::widgets::Wrap { trim: true })
                    .style(Style::default().fg(color)),
                l.note,
            );
            return None;
        }
        for (i, label) in ["All", "Running", "Saved", "Recent"]
            .into_iter()
            .enumerate()
        {
            button(
                frame,
                part(l.tabs, i, 4),
                tr(label),
                SCOPES[i] == self.scope,
            );
        }
        self.query.draw(
            frame,
            l.field,
            self.focus == Focus::Search,
            tr("Ctrl+F  Search sessions and paths"),
        );
        let matches = self.matches();
        let visible = usize::from(l.list.height);
        let first = l.first(self.selected);
        let bar = Scrollbar::new(l.list, ScrollPosition::new(matches.len(), visible, first));
        let content = robotou_core::scrollbar::content_area(l.list, bar.is_some());
        if matches.is_empty() {
            frame.render_widget(
                Paragraph::new(tr("No matches · Click New to create a session"))
                    .wrap(ratatui::widgets::Wrap { trim: true }),
                content,
            );
        }
        for (i, &index) in matches.iter().enumerate().skip(first).take(visible) {
            let style = if i == self.selected {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            let text = cells::cut(&self.choices[index].label(), usize::from(content.width));
            frame.render_widget(
                Paragraph::new(text).style(style),
                row(content, (i - first) as u16),
            );
        }
        if let Some(scroll) = bar {
            let (track, thumb) = theme::scrollbar_styles(true);
            scroll.draw(frame.buffer_mut(), track, thumb);
        }
        let note = self.note.as_deref().unwrap_or_else(|| {
            tr(match self.row() {
                Some(Choice::Recent { .. }) => "Remove only forgets this recent path.",
                Some(Choice::Running { .. } | Choice::Session { open: true, .. }) => {
                    "Running · Close keeps the saved session."
                }
                Some(Choice::Session { .. }) => "Saved · Delete requires confirmation.",
                None => "← → Filter · F5 Refresh",
            })
        });
        frame.render_widget(
            Paragraph::new(cells::cut(note, l.note.width as usize)).style(Style::default().fg(
                if self.note.is_some() {
                    Color::Yellow
                } else {
                    Color::Cyan
                },
            )),
            l.note,
        );
        bar
    }
}

impl App {
    pub(crate) fn manager_click(&mut self, mut st: PickerState, x: u16, y: u16, clicks: u8) {
        let area = crate::ui::popup_area(self.screen);
        let l = Layout::new(area, st.form.is_some());
        let hit = |r| contains(r, x, y);
        if !hit(area) {
            if !st.back() {
                return;
            }
        } else if hit(l.buttons) {
            let actions = st.actions();
            for (i, &a) in actions.iter().enumerate() {
                if clicks == 1 && hit(l.button(i, actions.len())) {
                    return self.manager_action(st, a);
                }
            }
        } else if hit(l.field) {
            if let Some(form) = &mut st.form {
                st.focus = Focus::Name;
                form.field.click(l.field, x);
            } else {
                st.focus = Focus::Search;
                st.query.click(l.field, x);
            }
        } else if st.form.is_none() {
            if hit(l.tabs) {
                for (i, scope) in SCOPES.into_iter().enumerate() {
                    if hit(part(l.tabs, i, 4)) {
                        st.filter(scope);
                    }
                }
            } else if hit(l.list) {
                let i = l.first(st.selected) + usize::from(y - l.list.y);
                if i < st.matches().len() {
                    let same = i == st.selected;
                    st.choose(i);
                    if clicks == 2 && same {
                        return self.manager_action(st, Open);
                    }
                }
            }
        }
        self.show_manager(st);
    }
}
