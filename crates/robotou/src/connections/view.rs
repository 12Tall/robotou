//! One layout for painting and pointer hit testing. No filesystem or SSH calls.
use ratatui::{
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
    Frame,
};
use robotou_core::{cells::cut, hitmap::contains, i18n::tr, t};
use unicode_width::UnicodeWidthStr;

use super::{policy, App, Center};

const ACCENT: Color = Color::LightCyan;
const DIM: Color = Color::DarkGray;
const BASE: Color = Color::Rgb(19, 29, 42);
const SELECTED: Color = Color::Rgb(34, 67, 83);

pub(super) enum Hit {
    Row(usize),
    Key(KeyEvent),
}

struct Layout {
    area: Rect,
    first: usize,
    rows: Rect,
    buttons: Vec<(Rect, String, KeyEvent)>,
}

impl Center {
    fn layout(&self, screen: Rect, app: &App) -> Layout {
        let (i, n) = self.selection(app);
        let w = screen.width.saturating_sub(2).min(100);
        let mut keys = Vec::new();
        let mut add = |label: &str, action: &str, code: KeyCode| {
            keys.push((format!(" {label} {} ", tr(action)), KeyEvent::from(code)));
        };
        if self.draft.is_some() {
            add("Space", "toggle", KeyCode::Char(' '));
            add("Ctrl+S", "Save", KeyCode::Char('s'));
            add("Esc", "cancel", KeyCode::Esc);
            keys[1].1.modifiers = KeyModifiers::CONTROL;
        } else {
            add("Enter", "open", KeyCode::Enter);
            if self.network(app).is_some_and(|s| s.scope.is_some()) {
                add("E", "Workspace route", KeyCode::Char('e'));
            }
            add("G", "Global route", KeyCode::Char('g'));
            if self.network(app).is_some() {
                add("R", "Reconnect", KeyCode::Char('r'));
            }
            add("F5", "refresh", KeyCode::F(5));
            add("Esc", "close", KeyCode::Esc);
        }
        let inner = w.saturating_sub(4);
        let mut x = 0u16;
        let mut y = 0u16;
        let mut buttons = Vec::new();
        for (text, key) in keys {
            let len = (text.width() as u16).min(inner);
            if x > 0 && x + len > inner {
                y += 1;
                x = 0;
            }
            buttons.push((Rect::new(x, y, len, 1), text, key));
            x += len + 1;
        }
        let h = (n.clamp(2, 12) as u16 + 10 + y).min(screen.height.saturating_sub(2));
        let area = Rect::new(
            screen.x + (screen.width - w) / 2,
            screen.y + (screen.height - h) / 2,
            w,
            h,
        );
        let rows = Rect::new(area.x + 2, area.y + 4, inner, h.saturating_sub(10 + y));
        for (r, _, _) in &mut buttons {
            r.x += rows.x;
            r.y += rows.bottom() + 4;
        }
        let first = (i + 1).saturating_sub(usize::from(rows.height));
        Layout {
            area,
            first,
            rows,
            buttons,
        }
    }

    pub(super) fn readable(&self, app: &App) -> bool {
        let rows = self.layout(app.screen, app).rows;
        rows.width >= 24 && rows.height > 0
    }

    pub(super) fn hit(&self, app: &App, x: u16, y: u16) -> Option<Hit> {
        let layout = self.layout(app.screen, app);
        if !contains(layout.area, x, y) {
            return Some(Hit::Key(KeyCode::Esc.into()));
        }
        if layout.rows.height == 0 {
            return None;
        }
        if contains(layout.rows, x, y) {
            let i = layout.first + usize::from(y - layout.rows.y);
            return (i < self.selection(app).1).then_some(Hit::Row(i));
        }
        layout
            .buttons
            .iter()
            .find(|(r, _, _)| contains(*r, x, y))
            .map(|(_, _, key)| Hit::Key(*key))
    }

    fn subtitle(&self, app: &App) -> String {
        if let Some(draft) = &self.draft {
            if draft.scope.is_some() {
                self.tab(app).map(|t| t.place.clone()).unwrap_or_default()
            } else {
                t!("Applies to workspaces without their own route")
            }
        } else {
            let count = app.desk.tabs.len();
            let remote = app.desk.tabs.iter().filter(|s| s.network.is_some()).count();
            t!(
                "{count} workspaces · {remote} SSH · Global route   {route}",
                count,
                remote,
                route = policy(&self.global)
            )
        }
    }

    fn details(&self, app: &App) -> (String, String) {
        let inherited = || t!("Inherit global · {route}", route = policy(&self.global));
        if let Some(draft) = &self.draft {
            let p = if draft.scope.is_some() && draft.names.is_empty() {
                inherited()
            } else {
                policy(&draft.names)
            };
            let info = if draft.devices.is_empty() {
                t!("No network interfaces found")
            } else if self.network(app).is_some_and(|s| s.endpoint.is_some()) {
                t!("TCP setup and failures · last 10 min · selected destination")
            } else {
                t!("Select one to pin or several to balance. Clear to reset.")
            };
            (p, info)
        } else if let Some(tab) = self.tab(app) {
            let desc = if let Some(net) = &tab.network {
                let p = if net.scope.is_none() {
                    policy(&self.global)
                } else {
                    self.custom.as_deref().map(policy).unwrap_or_else(inherited)
                };
                t!("Next connection · {route}", route = p)
            } else {
                t!("Local workspace · use G to change the global SSH route")
            };
            (tab.place.clone(), desc)
        } else {
            (t!("No active workspace"), String::new())
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, screen: Rect, app: &App) {
        let Layout {
            area,
            rows,
            first,
            buttons,
        } = self.layout(screen, app);
        let title = match &self.draft {
            None => "Connection center",
            Some(d) if d.scope.is_some() => "Workspace route",
            _ => "Global route",
        };
        let base = Style::default().bg(BASE).fg(Color::White);
        frame.render_widget(Clear, area);
        frame.render_widget(
            Block::bordered()
                .style(base)
                .border_style(base.fg(ACCENT))
                .title(format!(" {} ", tr(title))),
            area,
        );
        let w = usize::from(rows.width);
        let line = |y| Rect::new(rows.x, y, rows.width, 1);
        if rows.height == 0 || w < 24 {
            if area.height > 2 {
                frame.render_widget(Paragraph::new("Esc").style(base), line(area.y + 1));
            }
            return;
        }
        let (sel, n) = self.selection(app);
        let position = if n == 0 {
            String::new()
        } else {
            format!(" {}/{}", sel + 1, n)
        };
        frame.render_widget(
            Paragraph::new(format!(
                "{}{}",
                pad(&self.subtitle(app), w.saturating_sub(position.len())),
                position
            ))
            .style(base.fg(ACCENT)),
            line(area.y + 1),
        );
        let wide = w >= 68;
        let medium = w >= 48;
        let columns: &[(usize, &str)] = match (self.draft.is_some(), wide, medium) {
            (true, true, _) => &[
                (18, "Interface"),
                (17, "Type"),
                (12, "Status"),
                (9, "Links"),
                (12, "TCP"),
                (9, "Failures"),
            ],
            (true, false, true) => &[
                (18, "Interface"),
                (10, "Status"),
                (8, "Links"),
                (9, "TCP"),
                (7, "Failures"),
            ],
            (true, _, _) => &[(18, "Interface"), (10, "Status")],
            (false, true, _) => &[
                (22, "Workspace"),
                (18, "Host"),
                (14, "Status"),
                (17, "Active route"),
                (8, "IP"),
                (10, "RTT"),
            ],
            (false, false, true) => &[
                (12, "Workspace"),
                (9, "Status"),
                (17, "Active route"),
                (6, "IP"),
                (8, "RTT"),
            ],
            (false, _, _) => &[(14, "Workspace"), (12, "Status"), (16, "Active route")],
        };
        let widths = widths(w, columns);
        let head = columns
            .iter()
            .zip(&widths)
            .map(|((_, title), width)| pad(tr(title), *width))
            .collect::<String>();
        frame.render_widget(
            Paragraph::new(head).style(base.fg(Color::Gray).add_modifier(Modifier::BOLD)),
            line(rows.y - 1),
        );
        for i in (first..n).take(usize::from(rows.height)) {
            let style = if i == sel {
                base.bg(SELECTED).add_modifier(Modifier::BOLD)
            } else {
                base
            };
            let mut fields = Vec::new();
            if let Some(draft) = &self.draft {
                let d = &draft.devices[i];
                let checked = draft.names.contains(&d.name);
                let mark = if checked { "[x]" } else { "[ ]" };
                fields.push((
                    format!("{mark} {}", d.name),
                    if checked { ACCENT } else { Color::Gray },
                ));
                if wide {
                    fields.push((tr(d.kind).into(), Color::Gray));
                }
                fields.push(if d.online {
                    (tr("Online").into(), Color::Green)
                } else {
                    (tr("Offline").into(), DIM)
                });
                if medium {
                    fields.push((d.connections.to_string(), Color::White));
                    fields.push((
                        if d.millis == 0 {
                            "—".into()
                        } else {
                            format!("{} ms", d.millis)
                        },
                        ACCENT,
                    ));
                    fields.push(if d.failures > 0 {
                        (d.failures.to_string(), Color::Yellow)
                    } else if d.millis > 0 {
                        ("0".into(), Color::Gray)
                    } else {
                        ("—".into(), DIM)
                    });
                }
            } else {
                let tab = &app.desk.tabs[i];
                let net = tab.network.as_ref();
                let mark = if tab.id == app.desk.id { "●" } else { " " };
                let dirty = if tab.dirty { "*" } else { "" };
                fields.push((
                    format!("{mark} {}{dirty}", tab.title),
                    if tab.dirty {
                        Color::Yellow
                    } else {
                        Color::White
                    },
                ));
                if wide {
                    fields.push((net.map_or("—", |s| &s.host).into(), Color::Gray));
                }
                fields.push(net.map_or((tr("Local").into(), Color::Cyan), |s| {
                    (tr(s.state).into(), s.color)
                }));
                let active = net.map_or("—", |s| {
                    s.device.as_deref().unwrap_or_else(|| {
                        if s.state == "Connected" {
                            tr("System default")
                        } else {
                            "—"
                        }
                    })
                });
                fields.push((active.into(), ACCENT));
                if medium {
                    fields.push((
                        net.and_then(|s| s.family).unwrap_or("—").into(),
                        Color::Gray,
                    ));
                    fields.push(net.and_then(|s| s.rtt).map_or(("—".into(), DIM), |rtt| {
                        (
                            format!("{} ms", rtt.as_millis()),
                            crate::host_metrics::RttQuality::from_rtt(rtt).color(),
                        )
                    }));
                }
            }
            let cells: Vec<_> = fields
                .into_iter()
                .zip(&widths)
                .map(|((s, c), width)| Span::styled(pad(&s, *width), style.fg(c)))
                .collect();
            frame.render_widget(
                Paragraph::new(Line::from(cells)).style(style),
                line(rows.y + (i - first) as u16),
            );
        }
        let (first, second) = self.details(app);
        let bottom = rows.bottom();
        frame.render_widget(
            Paragraph::new("─".repeat(w)).style(base.fg(DIM)),
            line(bottom),
        );
        frame.render_widget(
            Paragraph::new(cut(&first, w)).style(base.fg(ACCENT)),
            line(bottom + 1),
        );
        frame.render_widget(
            Paragraph::new(cut(&second, w)).style(base),
            line(bottom + 2),
        );
        let error = self
            .network(app)
            .and_then(|s| s.error.as_ref())
            .filter(|_| self.draft.is_none());
        if let Some((msg, c)) = self
            .note
            .as_ref()
            .map(|(s, c)| (s, *c))
            .or_else(|| error.map(|s| (s, Color::Yellow)))
        {
            frame.render_widget(
                Paragraph::new(cut(msg, w)).style(base.fg(c)),
                line(bottom + 3),
            );
        }
        for (index, (r, text, _)) in buttons.iter().enumerate() {
            let primary = if self.draft.is_some() {
                index == 1
            } else {
                index == 0
            };
            let style = if primary {
                base.fg(BASE).bg(ACCENT)
            } else {
                base.fg(Color::White).bg(SELECTED)
            };
            frame.render_widget(Paragraph::new(text.as_str()).style(style), *r);
        }
    }
}

fn pad(value: &str, width: usize) -> String {
    let s = cut(value, width.saturating_sub(1));
    format!("{s}{}", " ".repeat(width.saturating_sub(s.width())))
}

fn widths(w: usize, columns: &[(usize, &str)]) -> Vec<usize> {
    let total = columns.iter().map(|c| c.0).sum::<usize>();
    let mut widths: Vec<_> = columns.iter().map(|c| (c.0 * w / total).min(c.0)).collect();
    widths[0] += w - widths.iter().sum::<usize>();
    widths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desk::Desk;
    use crate::modes::Mode;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn center_layout_preserves_mouse_and_key_targets_on_resize() {
        let desk = Desk::default();
        let mut app = App::new_default();
        desk.sync(&mut app);
        app.open_connections();
        for (w, h) in [(120, 32), (60, 21), (35, 22), (10, 5), (1, 1)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            let Mode::Connections(center) = &app.mode else {
                panic!()
            };
            app.screen = Rect::new(0, 0, w, h);
            term.draw(|f| center.render(f, f.area(), &app)).unwrap();
            if !center.readable(&app) {
                assert!(w < 30);
                continue;
            }
            let layout = center.layout(app.screen, &app);
            for (rect, _, key) in layout.buttons {
                assert!(
                    rect.right() <= layout.area.right() && rect.bottom() < layout.area.bottom()
                );
                assert!(matches!(center.hit(&app,rect.x,rect.y),Some(Hit::Key(k)) if k==key));
            }
            assert!(matches!(
                center.hit(&app, layout.rows.x, layout.rows.y),
                Some(Hit::Row(0))
            ));
            assert!(center.hit(&app, layout.rows.x, layout.rows.y + 1).is_none());
        }
        app.connection_key(KeyCode::Char('g').into());
        assert!(matches!(&app.mode,Mode::Connections(c) if c.draft.is_none()));
        app.connection_key(KeyCode::Esc.into());
        assert!(matches!(app.mode, Mode::Normal));
    }
}
