//! Local address book. Keep the selection attached to the displayed snapshot
//! while asynchronous inbox updates may reorder the live index.
use super::*;
use ratatui::widgets::{Clear, Paragraph, Widget, Wrap};
use robotou_mail::contacts::{Book, Change, Contact, Snapshot};

pub(super) fn label(c: &Contact) -> String {
    let source = if c.manual {
        tr("Saved contact")
    } else if c.use_count > 0 {
        tr("Sent to")
    } else {
        tr("From headers")
    };
    let mut parts = vec![c.address.as_str()];
    if !c.name.is_empty() {
        parts.push(&c.name);
    }
    parts.push(source);
    if c.blocked {
        parts.push(tr("Blocked"));
    }
    format!("{}{}", if c.pinned { "★ " } else { "" }, parts.join(" · "))
}

enum Input {
    Search,
    Address,
    Name(String),
}

pub(super) struct Directory {
    account: String,
    book: Arc<Book>,
    data: Arc<Snapshot>,
    matches: Vec<usize>,
    query: String,
    cursor: ListCursor,
    header_rows: u16,
    input: Option<(Input, Field)>,
    confirm: Option<(String, Change)>,
    failed: bool,
}

impl MailPane {
    pub(super) fn show_contacts(&mut self) {
        let State::Open(o) = &self.state else { return };
        if !matches!(o.view, View::List)
            || self.part != Part::Whole
            || !self.pane_actions_available()
        {
            return;
        }
        let Some(book) = o.boxes[o.current].worker.contacts() else {
            return;
        };
        let Some(data) = book.snapshot() else {
            self.warn(t!("Could not open or save contacts."));
            return;
        };
        self.contact_view = Some(Box::new(Directory {
            account: o.vault.accounts[o.current].address.clone(),
            book,
            matches: (0..data.contacts.len()).collect(),
            data,
            query: String::new(),
            cursor: ListCursor::default(),
            header_rows: 0,
            input: None,
            confirm: None,
            failed: false,
        }));
    }

    pub(super) fn contact_key(&mut self, key: KeyEvent) {
        let Some(v) = &mut self.contact_view else {
            return;
        };
        if key.kind == KeyEventKind::Release {
            return;
        }
        if let Some((kind, mut field)) = v.input.take() {
            match key.code {
                KeyCode::Esc => v.failed = false,
                KeyCode::Enter => match kind {
                    Input::Search => {
                        v.query = field.text.trim().to_lowercase();
                        v.filter();
                    }
                    Input::Address => {
                        v.input = Some((Input::Name(field.text.trim().into()), Field::line("")))
                    }
                    Input::Name(address) => {
                        if !v.apply(Change::Save {
                            address: address.clone(),
                            name: field.text.to_string(),
                        }) {
                            v.input = Some((Input::Name(address), field));
                        }
                    }
                },
                _ => {
                    field.key(&key);
                    v.input = Some((kind, field));
                }
            }
            return;
        }
        if key.code == KeyCode::Char('L') {
            self.lock_on_purpose();
            return;
        }
        if let Some((_, change)) = v.confirm.take() {
            if key.code == KeyCode::Char('y')
                && key.kind == KeyEventKind::Press
                && key.modifiers.is_empty()
            {
                v.apply(change);
            }
            return;
        }
        if v.cursor.handle_key(&key, v.matches.len()) || key.kind != KeyEventKind::Press {
            return;
        }
        v.failed = false;
        match key.code {
            KeyCode::Esc if !v.query.is_empty() => {
                v.query.clear();
                v.filter();
            }
            KeyCode::Esc => self.contact_view = None,
            _ if robotou_core::keymap::control(&key, 'f') => {
                v.input = Some((Input::Search, Field::line(&v.query)))
            }
            KeyCode::Char('n') => v.input = Some((Input::Address, Field::line(""))),
            KeyCode::Char('l') => {
                v.apply(Change::Learning {
                    enabled: !v.data.learning,
                });
            }
            KeyCode::Char('D') => {
                v.confirm = Some((
                    t!("Clear learned addresses? Saved, pinned and blocked contacts will stay."),
                    Change::Clear,
                ))
            }
            _ => {
                let Some(&i) = v.matches.get(v.cursor.selected) else {
                    return;
                };
                let c = &v.data.contacts[i];
                let address = c.address.clone();
                match key.code {
                    KeyCode::Enter => v.input = Some((Input::Name(address), Field::line(&c.name))),
                    KeyCode::Char('p') => {
                        v.apply(Change::Pin {
                            address,
                            pinned: !c.pinned,
                        });
                    }
                    KeyCode::Char('b') => {
                        v.apply(Change::Block {
                            address,
                            blocked: !c.blocked,
                        });
                    }
                    KeyCode::Delete => {
                        v.confirm = Some((
                            t!("Forget {address}?", address = &address),
                            Change::Forget { address },
                        ))
                    }
                    _ => {}
                }
            }
        }
    }
}

impl Directory {
    pub(super) fn editing(&self) -> bool {
        self.input.is_some()
    }
    pub(super) fn paste(&mut self, text: &str) {
        if let Some((_, field)) = &mut self.input {
            field.paste(text);
        }
    }

    fn filter(&mut self) {
        self.matches = self
            .data
            .contacts
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                self.query.is_empty()
                    || c.name.to_lowercase().contains(&self.query)
                    || c.address.to_lowercase().contains(&self.query)
            })
            .map(|(i, _)| i)
            .collect();
        self.cursor = ListCursor::default();
    }

    fn apply(&mut self, change: Change) -> bool {
        let Some(data) = self.book.change(change) else {
            self.failed = true;
            return false;
        };
        let selected = self
            .matches
            .get(self.cursor.selected)
            .map(|&i| self.data.contacts[i].address.clone());
        self.data = data;
        self.failed = false;
        self.filter();
        if let Some(address) = selected {
            self.cursor.selected = self
                .matches
                .iter()
                .position(|&i| self.data.contacts[i].address == address)
                .unwrap_or_default();
        }
        true
    }

    pub(super) fn mouse(&mut self, mut ev: MouseEvent) {
        if self.input.is_some() || self.confirm.is_some() || ev.row < self.header_rows {
            return;
        }
        ev.row -= self.header_rows;
        self.cursor
            .mouse(&ev, false, &(0..self.matches.len()).collect::<Vec<_>>());
    }

    pub(super) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        Clear.render(area, buf);
        let mut rows = vec![Line::styled(
            format!("{} · {}", tr("Contacts"), self.account),
            Style::default().fg(Color::Cyan),
        )];
        if let Some((prompt, _)) = &self.confirm {
            rows.push(Line::raw(prompt.clone()));
            rows.push(Line::raw(t!("y Confirm · Esc Cancel")));
        } else if let Some((kind, field)) = &self.input {
            rows.push(Line::raw(match kind {
                Input::Name(addr) => format!("{} · {addr}", tr("Display name")),
                Input::Address => t!("Email address"),
                Input::Search => t!("Search contacts"),
            }));
            rows.extend(field.draw(true));
            rows.push(Line::raw(t!("Enter Accept · Esc Cancel")));
        } else {
            rows.push(Line::raw(t!(
                "Ctrl+F Search · n Add · Enter Edit name · p Pin/unpin · b Block/unblock"
            )));
            rows.push(Line::raw(t!(
                "Delete Forget · D Clear learned · Esc Back · L Lock"
            )));
            let learning = if self.data.learning {
                tr("Pause learning")
            } else {
                tr("Resume learning")
            };
            rows.push(Line::raw(format!(
                "l {learning} · {} / {}",
                self.matches.len(),
                self.query
            )));
        }
        if self.failed {
            rows.push(Line::raw(t!("Could not open or save contacts.")));
        }
        if self.input.is_some() || self.confirm.is_some() {
            Paragraph::new(rows)
                .wrap(Wrap { trim: false })
                .render(area, buf);
            return;
        }
        let n = area.height.min(rows.len() as u16);
        self.header_rows = n;
        Paragraph::new(rows).render(Rect { height: n, ..area }, buf);
        let list = Rect::new(area.x, area.y + n, area.width, area.height - n);
        if list.height == 0 {
            return;
        }
        if self.matches.is_empty() {
            Paragraph::new(t!("No contacts found.")).render(list, buf);
            return;
        }
        // Format only the visible page, even for a full directory.
        let page = list.height as usize;
        self.cursor.page = page;
        self.cursor.top = self
            .cursor
            .top
            .min(self.cursor.selected)
            .max((self.cursor.selected + 1).saturating_sub(page));
        let rows: Vec<_> = self
            .matches
            .iter()
            .enumerate()
            .skip(self.cursor.top)
            .take(page)
            .map(|(pos, &i)| {
                let row = Line::raw(label(&self.data.contacts[i]));
                if pos == self.cursor.selected {
                    row.style(Style::default().add_modifier(Modifier::REVERSED))
                } else {
                    row
                }
            })
            .collect();
        Paragraph::new(rows).render(list, buf);
    }
}
