//! Section shortcuts and incremental search over the form's existing rows.
//! Never index values: these can contain credentials and private paths.
use super::*;

#[derive(Default)]
pub(super) struct Navigation {
    pub(super) search: Option<Search>,
    sidebar: Vec<(u16, usize)>,
    sidebar_end: u16,
}

pub(super) struct Search {
    query: String,
    start: usize,
    matches: Vec<usize>,
    current: usize,
}

impl Form {
    pub fn searching(&self) -> bool {
        self.navigation.search.is_some()
    }

    pub fn navigation_line(&self) -> String {
        if let Some(search) = &self.navigation.search {
            let total = search.matches.len();
            let index = (search.current + 1).min(total);
            format!(" / {index}/{total}  {}▏", search.query)
        } else {
            t!("Ctrl+F Search settings · [ ] Sections")
        }
    }

    fn sections(&self) -> impl Iterator<Item = (usize, &'static str)> + '_ {
        self.rows.iter().enumerate().filter_map(|(i, row)| {
            if let Row::Heading(name) = row {
                self.selectable(i + 1).then_some((i + 1, *name))
            } else {
                None
            }
        })
    }

    fn jump(&mut self, row: usize) -> Outcome {
        self.armed = false;
        let outcome = self.leave_to(row);
        if self.selected == row {
            self.scroll = row.saturating_sub(1);
        }
        outcome
    }

    pub(super) fn section_step(&mut self, forward: bool) -> Outcome {
        let sections: Vec<_> = self.sections().map(|(row, _)| row).collect();
        let Some(current) = sections.iter().rposition(|&row| row <= self.selected) else {
            return Outcome::None;
        };
        let next = if forward {
            current + 1
        } else {
            current + sections.len() - 1
        };
        self.jump(sections[next % sections.len()])
    }

    pub(super) fn start_search(&mut self) {
        self.armed = false;
        self.suggestions.close();
        self.show_languages(true);
        self.navigation.search = Some(Search {
            start: self.selected,
            query: String::new(),
            matches: Vec::new(),
            current: 0,
        });
        self.update_search("");
    }

    /// Live refresh must not turn the next query key into a setting change.
    /// Dynamic sections may insert/remove rows before either end of the jump.
    pub(super) fn reload_search(&mut self, text: &str) {
        let mut search = self.navigation.search.take().expect("active search");
        let old = std::mem::take(&mut self.rows);
        let previous = self.selected;
        self.reload(text);
        self.show_languages(true);
        let remap = |index| {
            let before = old.get(index)?;
            self.rows.iter().position(|row| match (before, row) {
                (Row::Field(a), Row::Field(b)) => a.path == b.path,
                _ => before == row,
            })
        };
        search.start = remap(search.start).unwrap_or(self.selected);
        let selected = remap(previous);
        self.navigation.search = Some(search);
        self.update_search("");
        if let (Some(search), Some(row)) = (&mut self.navigation.search, selected) {
            if let Some(index) = search.matches.iter().position(|&i| i == row) {
                search.current = index;
                self.selected = row;
            }
        }
    }

    pub fn update_search(&mut self, text: &str) {
        let Some(search) = &mut self.navigation.search else {
            return;
        };
        let room = 128usize.saturating_sub(search.query.chars().count());
        search
            .query
            .extend(text.chars().filter(|c| !c.is_control()).take(room));
        let query = search.query.trim().to_lowercase();
        let mut heading = "";
        search.matches.clear();
        for (i, row) in self.rows.iter().enumerate() {
            let terms = match row {
                Row::Heading(name) => {
                    heading = name;
                    continue;
                }
                Row::Button(label, _, _) => format!("{label} {}", tr(label)),
                Row::Field(field) => {
                    let path = field
                        .path
                        .iter()
                        .filter_map(|seg| match seg {
                            Seg::Key(key) => Some(key.as_str()),
                            Seg::Index(_) => None,
                        })
                        .collect::<Vec<_>>()
                        .join(".");
                    format!(
                        "{path} {} {} {} {}",
                        field.label,
                        tr(&field.label),
                        field.help,
                        tr(field.help)
                    )
                }
            };
            let haystack = format!("{heading} {} {terms}", tr(heading)).to_lowercase();
            if query.split_whitespace().all(|word| haystack.contains(word)) {
                search.matches.push(i);
            }
        }
        search.current = if query.is_empty() {
            search
                .matches
                .iter()
                .position(|&i| i == search.start)
                .unwrap_or(0)
        } else {
            0
        };
        self.selected = search
            .matches
            .get(search.current)
            .copied()
            .unwrap_or(search.start);
    }

    pub(super) fn search_key(&mut self, key: &KeyEvent) -> Outcome {
        let Some(search) = &mut self.navigation.search else {
            return Outcome::Ignored;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Enter => {
                if key.code == KeyCode::Esc {
                    self.selected = search.start;
                }
                self.finish_search();
            }
            KeyCode::Backspace => {
                search.query.pop();
                self.update_search("");
            }
            KeyCode::Down | KeyCode::Tab | KeyCode::Up | KeyCode::BackTab
                if !search.matches.is_empty() =>
            {
                let len = search.matches.len();
                let step = if matches!(key.code, KeyCode::Up | KeyCode::BackTab) {
                    len - 1
                } else {
                    1
                };
                search.current = (search.current + step) % len;
                self.selected = search.matches[search.current];
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.update_search(&c.to_string());
            }
            _ => {}
        }
        Outcome::None
    }

    pub(super) fn sidebar_click(&mut self, ev: &MouseEvent) -> Option<Outcome> {
        if ev.column >= self.navigation.sidebar_end {
            return None;
        }
        let row = self
            .navigation
            .sidebar
            .iter()
            .find(|(y, _)| *y == ev.row)
            .map(|&(_, row)| row);
        Some(row.map_or(Outcome::None, |row| self.jump(row)))
    }

    pub(super) fn render_sidebar(
        &mut self,
        area: Rect,
        origin: (u16, u16),
        buf: &mut Buffer,
    ) -> Rect {
        self.navigation.sidebar.clear();
        self.navigation.sidebar_end = 0;
        if area.width < 96 || area.height < 5 {
            return area;
        }
        let width = 28;
        self.navigation.sidebar_end = (area.x + width).saturating_sub(origin.0);
        let sections: Vec<_> = self.sections().collect();
        let current = sections
            .iter()
            .rposition(|(i, _)| *i <= self.selected)
            .unwrap_or(0);
        let height = area.height as usize;
        let first = current
            .saturating_sub(height / 2)
            .min(sections.len().saturating_sub(height));
        for (i, &(row, name)) in sections.iter().enumerate().skip(first).take(height) {
            let y = area.y + (i - first) as u16;
            let style = if i == current {
                Style::default()
                    .bg(Color::Cyan)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            let mark = if i == current { "›" } else { " " };
            Paragraph::new(format!("{mark} {}", tr(name)))
                .style(style)
                .render(Rect::new(area.x, y, width - 2, 1), buf);
            self.navigation
                .sidebar
                .push((y.saturating_sub(origin.1), row));
        }
        for y in area.y..area.bottom() {
            buf[(area.x + width - 2, y)]
                .set_symbol("│")
                .set_fg(Color::DarkGray);
        }
        Rect::new(area.x + width, area.y, area.width - width, area.height)
    }
}
