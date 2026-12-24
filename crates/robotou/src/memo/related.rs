//! Read only links created explicitly by the planner. Never import another
//! plugin's schema or create its database just to show the list.
use super::*;
use robotou_core::list::{render_rows, ListCursor};

struct Item {
    command: &'static str,
    id: i64,
    label: String,
}

pub(super) struct Related {
    source: i64,
    items: Vec<Item>,
    cursor: ListCursor,
}

impl Related {
    fn load(base: &std::path::Path, source: i64) -> Result<Self> {
        use rusqlite::OpenFlags as Flags;
        let mut items = vec![];
        const TASKS: &str = "SELECT t.id,t.title,t.done,t.due FROM memo_sources s
            JOIN tasks t ON t.id=s.item WHERE s.memo=? ORDER BY t.done,t.due,t.id";
        const EVENTS: &str = "SELECT e.id,e.spec FROM memo_sources s
            JOIN events e ON e.id=s.item WHERE s.memo=? ORDER BY e.spec,e.id";
        for (addon, command, sql) in [
            ("todo", "personal.open_task", TASKS),
            ("calendar", "personal.open_event", EVENTS),
        ] {
            if !crate::addons::is_enabled(addon) {
                continue;
            }
            let path = base.join(addon).join("local.sqlite3");
            if !path.try_exists()? {
                continue;
            }
            let db = Connection::open_with_flags(
                path,
                Flags::SQLITE_OPEN_READ_ONLY | Flags::SQLITE_OPEN_NOFOLLOW,
            )?;
            db.busy_timeout(Duration::from_millis(100))?;
            db.execute_batch("PRAGMA trusted_schema=OFF;")?;
            if !db.table_exists(None, "memo_sources")? {
                continue;
            }
            let mut stmt = db.prepare(sql)?;
            let mut rows = stmt.query([source])?;
            while let Some(row) = rows.next()? {
                let id = row.get(0)?;
                let title: String = row.get(1)?;
                let label = if addon == "todo" {
                    let status = if row.get::<_, bool>(2)? { "☑" } else { "☐" };
                    let due = row.get::<_, Option<String>>(3)?.unwrap_or_default();
                    format!("{status} {due}  {title}")
                } else {
                    format!("▣ {}", crate::calendar::linked_event_label(&title)?)
                };
                items.push(Item { command, id, label });
            }
        }
        Ok(Self {
            source,
            items,
            cursor: Default::default(),
        })
    }
    pub(super) fn draw(&mut self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        buf.set_stringn(
            area.x,
            area.y,
            format!("‹  {}", tr("Linked tasks and events")),
            area.width.into(),
            Style::default().fg(Color::LightCyan),
        );
        if area.height < 2 {
            return;
        }
        let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        let rows = self
            .items
            .iter()
            .map(|item| Line::raw(item.label.clone()))
            .collect();
        render_rows(body, buf, rows, self.cursor.selected, &mut self.cursor);
    }
}

impl Notebook {
    pub(super) fn related(&mut self) {
        let Some((key, _)) = self.preview.as_ref() else {
            return;
        };
        let Some(base) = self.root.as_deref().and_then(|r| r.parent()) else {
            return;
        };
        match Related::load(base, key.0) {
            Ok(list) if list.items.is_empty() => self.note = tr("No linked tasks or events").into(),
            Ok(list) => {
                self.hits.clear();
                self.note.clear();
                self.mode = Mode::Related(list);
            }
            Err(_) => self.note = tr("Cannot read linked items").into(),
        }
    }
    pub(super) fn related_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.modifiers.intersects(M::CONTROL | M::ALT | M::SUPER) {
            return Handled::No;
        }
        let Mode::Related(list) = &mut self.mode else {
            return Handled::No;
        };
        match key.code {
            K::Esc => self.mode = Mode::Browse,
            K::Enter => {
                let item = &list.items[list.cursor.selected];
                ctx.run(
                    item.command,
                    vec![list.source.to_string(), item.id.to_string()],
                );
                self.mode = Mode::Browse;
            }
            _ if list.cursor.handle_key(&key, list.items.len()) => {}
            _ => return Handled::No,
        }
        Handled::Yes
    }
    pub(super) fn related_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let Mode::Related(list) = &mut self.mode else {
            return Handled::No;
        };
        match ev.kind {
            MouseEventKind::ScrollUp => self.related_key(K::Up.into(), ctx),
            MouseEventKind::ScrollDown => self.related_key(K::Down.into(), ctx),
            MouseEventKind::Down(MouseButton::Left) if ev.row == 0 => {
                self.related_key(K::Esc.into(), ctx)
            }
            MouseEventKind::Down(MouseButton::Left) if ev.row > 0 => {
                let i = list.cursor.top + usize::from(ev.row - 1);
                if i < list.items.len() {
                    list.cursor.selected = i;
                    return self.related_key(K::Enter.into(), ctx);
                }
                Handled::Yes
            }
            _ => Handled::No,
        }
    }
}
