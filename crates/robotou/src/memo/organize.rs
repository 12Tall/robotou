//! Metadata is independent of Markdown. Deleting a folder only removes memberships.
use super::*;
pub(super) fn metadata(db: &Connection, id: i64) -> Result<(String, String)> {
    Ok(db.query_row("SELECT COALESCE((SELECT name FROM folders JOIN memo_folders ON folder=id WHERE memo=?1),''),
    COALESCE((SELECT group_concat(tag,', ') FROM memo_tags WHERE memo=?1),'')",[id],|r|Ok((r.get(0)?,r.get(1)?)))?)
}
enum Edit {
    Browse,
    Name(Option<i64>, Input),
    Assign(Key, [Input; 2], usize),
    Delete(i64),
}
pub(super) struct Panel {
    items: Vec<(Option<i64>, String)>,
    at: usize,
    height: u16,
    edit: Edit,
}
fn clean(input: &Input) -> Result<String> {
    let s = input.text().trim().to_owned();
    ensure!(
        s.len() <= 512 && !s.chars().any(char::is_control),
        "{}",
        tr("Use one short line")
    );
    Ok(s)
}
fn field(left: String) -> Input {
    Input {
        left,
        ..Default::default()
    }
}
impl Notebook {
    pub(super) fn start_organize(&mut self, assign: bool) -> Result<()> {
        let db = self.db()?;
        let mut items = vec![(None, String::new())];
        items.extend(
            db.prepare("SELECT id,name FROM folders ORDER BY name")?
                .query_map([], |r| Ok((Some(r.get(0)?), r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
        items.extend(
            db.prepare("SELECT DISTINCT tag FROM memo_tags ORDER BY tag")?
                .query_map([], |r| Ok((None, r.get(0)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
        let edit = if assign {
            let Some(&(key, _, _)) = self.rows.get(self.selected) else {
                return Ok(());
            };
            let (folder, tags) = metadata(db, key.0)?;
            Edit::Assign(key, [field(folder), field(tags)], 0)
        } else {
            Edit::Browse
        };
        self.note.clear();
        self.mode = Mode::Organize(Panel {
            items,
            at: 0,
            edit,
            height: 0,
        });
        Ok(())
    }
    pub(super) fn organize(&mut self, k: K) -> Result<()> {
        let Mode::Organize(p) = &mut self.mode else {
            return Ok(());
        };
        self.note.clear();
        let db = self.db.as_ref().context(tr("No local profile"))?;
        let (id, name) = p.items[p.at].clone();
        let mut reload = false;
        match &mut p.edit {
            Edit::Browse => match k {
                K::Esc => (),
                K::Enter => {
                    self.folder = id;
                    self.tag = if id.is_none() { name } else { String::new() };
                    self.selected = 0;
                }
                K::Up => {
                    p.at = p.at.saturating_sub(1);
                    return Ok(());
                }
                K::Down => {
                    p.at = (p.at + 1).min(p.items.len() - 1);
                    return Ok(());
                }
                K::Char('n') => {
                    p.edit = Edit::Name(None, Input::default());
                    return Ok(());
                }
                K::F(2) if id.is_some() => {
                    p.edit = Edit::Name(id, field(name));
                    return Ok(());
                }
                K::Delete if id.is_some() => {
                    p.edit = Edit::Delete(id.unwrap());
                    return Ok(());
                }
                _ => return Ok(()),
            },
            Edit::Name(target, input) => match k {
                K::Esc => {
                    p.edit = Edit::Browse;
                    return Ok(());
                }
                K::Enter | K::F(10) => {
                    let value = clean(input)?;
                    ensure!(!value.is_empty(), "{}", tr("Enter a folder name"));
                    if let Some(fid) = target {
                        personal::changed(db.execute(
                            "UPDATE folders SET name=? WHERE id=? AND name=?",
                            params![value, *fid, name],
                        )?)?;
                    } else {
                        db.execute("INSERT INTO folders(name) VALUES(?)", [value])?;
                    }
                    reload = true;
                }
                _ => {
                    input.edit(k);
                    return Ok(());
                }
            },
            Edit::Delete(fid) => match k {
                K::Char('y') => {
                    personal::changed(db.execute(
                        "DELETE FROM folders WHERE id=? AND name=?",
                        params![*fid, name],
                    )?)?;
                    if self.folder == Some(*fid) {
                        self.folder = None;
                    }
                    reload = true;
                }
                K::Esc | K::Char('n') => {
                    p.edit = Edit::Browse;
                    return Ok(());
                }
                _ => return Ok(()),
            },
            Edit::Assign(Key(mid, rev), fields, at) => match k {
                K::Esc => (),
                K::Tab | K::BackTab | K::Up | K::Down | K::Enter => {
                    *at = 1 - *at;
                    return Ok(());
                }
                K::F(10) => {
                    let folder = clean(&fields[0])?;
                    let tags = clean(&fields[1])?;
                    let tx = db.unchecked_transaction()?;
                    personal::changed(tx.execute(
                        "UPDATE memos SET revision=revision+1 WHERE id=? AND revision=?",
                        [*mid, *rev],
                    )?)?;
                    tx.execute("DELETE FROM memo_folders WHERE memo=?", [*mid])?;
                    if !folder.is_empty() {
                        tx.execute("INSERT OR IGNORE INTO folders(name) VALUES(?)", [&folder])?;
                        tx.execute(
                            "INSERT INTO memo_folders SELECT ?,id FROM folders WHERE name=?",
                            params![*mid, folder],
                        )?;
                    }
                    tx.execute("DELETE FROM memo_tags WHERE memo=?", [*mid])?;
                    for tag in tags
                        .split([',', '，'])
                        .map(|t| t.trim().trim_start_matches('#').trim())
                        .filter(|t| !t.is_empty())
                    {
                        tx.execute(
                            "INSERT OR IGNORE INTO memo_tags VALUES(?,?)",
                            params![*mid, tag],
                        )?;
                    }
                    tx.commit()?;
                }
                _ => {
                    fields[*at].edit(k);
                    return Ok(());
                }
            },
        }
        self.mode = Mode::Browse;
        self.refresh();
        if reload {
            self.start_organize(false)?
        }
        Ok(())
    }
}
impl Panel {
    pub(super) fn is_typing(&self) -> bool {
        matches!(self.edit, Edit::Name(..) | Edit::Assign(..))
    }
    pub(super) fn hints(&self) -> Vec<(&'static str, &'static str)> {
        match self.edit {
            Edit::Browse => {
                let mut keys = vec![("Enter", "Open"), ("n", "New folder")];
                if self.items.get(self.at).is_some_and(|(id, _)| id.is_some()) {
                    keys.extend([("F2", "Rename"), ("Delete", "Delete")]);
                }
                keys.push(("Esc", "Back"));
                keys
            }
            Edit::Name(..) => vec![("Ctrl+S", "Save"), ("Esc", "cancel")],
            Edit::Assign(..) => vec![("Ctrl+S", "Save"), ("Tab", "Next"), ("Esc", "cancel")],
            Edit::Delete(_) => vec![("y", "Delete"), ("Esc", "cancel")],
        }
    }
    pub fn paste(&mut self, s: &str) {
        let input = match &mut self.edit {
            Edit::Name(_, i) => i,
            Edit::Assign(_, f, at) => &mut f[*at],
            _ => return,
        };
        input.left.extend(s.chars().filter(|c| !c.is_control()));
    }
    pub fn draw(&mut self, a: Rect, b: &mut Buffer, hits: &mut Vec<(Rect, K)>, note: &str) {
        self.height = a.height;
        hits.clear();
        if a.is_empty() {
            return;
        }
        let accent = Style::default().fg(Color::Cyan);
        let mut lines = vec![Line::styled(tr("Folders and tags"), accent)];
        let actions: &[(K, &str)] = match self.edit {
            Edit::Browse => &[
                (K::Enter, "Open"),
                (K::Char('n'), "New folder"),
                (K::F(2), "Rename"),
                (K::Delete, "Delete"),
                (K::Esc, "Back"),
            ],
            Edit::Delete(_) => &[(K::Esc, "Cancel"), (K::Char('y'), "Delete")],
            Edit::Assign(..) => &[(K::F(10), "Save"), (K::Esc, "Cancel"), (K::Tab, "Next")],
            Edit::Name(..) => &[(K::F(10), "Save"), (K::Esc, "Cancel")],
        };
        let mut bar = Line::default();
        for &(k, title) in actions {
            if matches!(k, K::F(2) | K::Delete) && self.items[self.at].0.is_none() {
                continue;
            }
            let s = Span::styled(
                format!(" {} ", tr(title)),
                Style::default().bg(Color::DarkGray),
            );
            if bar.width() + s.width() > usize::from(a.width) {
                continue;
            }
            hits.push((Rect::new(bar.width() as u16, 1, s.width() as u16, 1), k));
            bar.push_span(s);
            bar.push_span(" ");
        }
        lines.push(bar);
        lines.push(Line::styled(note, Style::default().fg(Color::Yellow)));
        match &self.edit {
            Edit::Browse => {
                let first = (self.at + 1).saturating_sub(a.height.saturating_sub(3) as usize);
                for (i, (id, name)) in self
                    .items
                    .iter()
                    .enumerate()
                    .skip(first)
                    .take(a.height as usize)
                {
                    let label = if i == 0 {
                        t!("All memos")
                    } else if id.is_some() {
                        format!("▸ {name}")
                    } else {
                        format!("#{name}")
                    };
                    lines.push(Line::styled(
                        label,
                        if self.at == i {
                            accent.bg(Color::DarkGray)
                        } else {
                            Style::default()
                        },
                    ));
                }
            }
            Edit::Name(_, input) => {
                lines.push(Line::raw(format!("{}  {}", tr("Folder"), input.shown())))
            }
            Edit::Delete(_) => lines.push(Line::raw(t!(
                "Delete folder “{name}” and keep its memos?",
                name = self.items[self.at].1
            ))),
            Edit::Assign(_, fields, at) => {
                for (i, label) in ["Folder", "Tags (comma separated)"].iter().enumerate() {
                    let active = i == *at;
                    let text = if active {
                        fields[i].shown()
                    } else {
                        fields[i].text()
                    };
                    if !active {
                        hits.push((Rect::new(0, lines.len() as u16, a.width, 1), K::Tab));
                    }
                    lines.push(Line::styled(
                        format!("{}  {text}", tr(label)),
                        if active { accent } else { Style::default() },
                    ));
                }
                lines.push(Line::styled(
                    self.items
                        .iter()
                        .filter(|(id, _)| id.is_some())
                        .map(|(_, name)| name.as_str())
                        .collect::<Vec<_>>()
                        .join(" · "),
                    Style::default().fg(Color::DarkGray),
                ));
            }
        }
        Paragraph::new(lines).render(a, b);
    }
    pub fn click(&mut self, row: u16) -> bool {
        let height = self.height;
        if row < 3 || !matches!(self.edit, Edit::Browse) {
            return false;
        }
        let index =
            (self.at + 1).saturating_sub(height.saturating_sub(3) as usize) + usize::from(row - 3);
        if index >= self.items.len() {
            return false;
        }
        self.at = index;
        true
    }
}
