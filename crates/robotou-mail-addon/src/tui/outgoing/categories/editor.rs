use super::*;
use robotou_mail::rules::{Condition, MAX_CONDITIONS};

struct Row {
    field: usize,
    value: Field,
}
impl Row {
    fn new(field: MatchField, value: &str) -> Self {
        Self {
            field: FIELDS.iter().position(|f| *f == field).unwrap(),
            value: Field::line(value),
        }
    }
    fn condition(&self) -> Condition {
        let field = FIELDS[self.field];
        Condition {
            field,
            value: if field.needs_value() {
                self.value.text.trim().to_owned()
            } else {
                String::new()
            },
        }
    }
}

pub(super) struct Editor {
    rows: Vec<Row>,
    action: usize,
    folder: Field,
    any: bool,
    paused: bool,
    stop: bool,
    focus: usize,
    pub(super) index: Option<usize>,
}
impl Editor {
    pub(super) fn new(category: Option<&str>, saved: Option<&Rule>, index: Option<usize>) -> Self {
        let mut result = Self {
            rows: vec![Row::new(MatchField::Category, category.unwrap_or(""))],
            action: 0,
            folder: Field::line(""),
            any: false,
            paused: false,
            stop: false,
            focus: 0,
            index,
        };
        if let Some(r) = saved {
            result.rows = r
                .conditions()
                .map(|(field, value)| Row::new(field, value))
                .collect();
            result.action = EFFECTS.iter().position(|e| *e == r.effect).unwrap();
            result.folder.set(&r.destination);
            result.any = r.any;
            result.paused = r.paused;
            result.stop = r.stop;
        }
        result
    }
    pub(super) fn active(&mut self) -> Option<&mut Field> {
        if self.focus == self.rows.len() * 2 + 1 {
            return Some(&mut self.folder);
        }
        if self.focus % 2 == 1 {
            return Some(&mut self.rows.get_mut(self.focus / 2)?.value);
        }
        None
    }
    fn visible(&self, at: usize) -> bool {
        if at.is_multiple_of(2) {
            return true;
        }
        match self.rows.get(at / 2) {
            Some(row) => FIELDS[row.field].needs_value(),
            None => EFFECTS[self.action] == Effect::Move,
        }
    }
    fn build(&self) -> Rule {
        let mut conditions = self.rows.iter().map(Row::condition);
        let first = conditions.next().unwrap();
        Rule {
            field: first.field,
            value: first.value,
            additional: conditions.collect(),
            any: self.any,
            paused: self.paused,
            effect: EFFECTS[self.action],
            destination: if EFFECTS[self.action] == Effect::Move {
                self.folder.text.trim().to_owned()
            } else {
                String::new()
            },
            stop: self.stop,
        }
    }
    pub(super) fn key(&mut self, k: KeyEvent, category: Option<&str>) -> Option<Rule> {
        let k = robotou_core::suggest::form_key(k);
        let end = self.rows.len() * 2;
        let forward = k.code == KeyCode::Right;
        match k.code {
            KeyCode::Enter => return Some(self.build()),
            KeyCode::F(3) if self.rows.len() < MAX_CONDITIONS => {
                self.focus = end;
                self.rows.push(Row::new(MatchField::Subject, ""));
            }
            KeyCode::F(4) if self.rows.len() > 1 => {
                let i = (self.focus / 2).min(self.rows.len() - 1);
                self.rows.remove(i);
                self.focus = i.min(self.rows.len() - 1) * 2;
            }
            KeyCode::F(5) => self.any = !self.any,
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => loop {
                self.focus = step(
                    self.focus,
                    end + 3,
                    matches!(k.code, KeyCode::Tab | KeyCode::Down),
                );
                if self.visible(self.focus) {
                    break;
                }
            },
            KeyCode::Left | KeyCode::Right if self.focus < end && self.focus.is_multiple_of(2) => {
                let row = &mut self.rows[self.focus / 2];
                row.field = step(row.field, FIELDS.len(), forward);
                row.value.set(if row.field == 0 {
                    category.unwrap_or("")
                } else {
                    ""
                });
            }
            KeyCode::Left | KeyCode::Right if self.focus == end => {
                self.action = step(self.action, EFFECTS.len(), forward)
            }
            KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right if self.focus == end + 2 => {
                self.stop = !self.stop
            }
            _ => {
                if let Some(f) = self.active() {
                    f.key(&k);
                }
            }
        }
        None
    }
    pub(super) fn draw(&self, jp: bool, lines: &mut Vec<Line<'static>>) -> usize {
        let tr = |key: &'static str| translate(jp, key);
        lines.push(Line::raw(tr(
            "Tab Next · ← → Choose · Enter Test rule · Esc Back",
        )));
        lines.push(Line::raw(tr(
            "F3 Add condition · F4 Remove condition · F5 All / Any",
        )));
        lines.push(Line::raw(format!(
            "{} · {}/{}",
            tr(if self.any {
                "Match any condition"
            } else {
                "Match all conditions"
            }),
            self.rows.len(),
            MAX_CONDITIONS
        )));
        let end = self.rows.len() * 2;
        let mut focus = 0;
        for i in 0..end + 3 {
            if !self.visible(i) {
                continue;
            }
            let mark = if self.focus == i { "›" } else { " " };
            if let Some(row) = self.rows.get(i / 2) {
                if i.is_multiple_of(2) {
                    lines.push(Line::raw(format!(
                        "{mark} {} · {}",
                        i / 2 + 1,
                        tr(condition(FIELDS[row.field]))
                    )));
                } else {
                    lines.extend(row.value.draw(i == self.focus));
                }
            } else if i == end {
                lines.push(Line::raw(format!(
                    "{mark} {}",
                    tr(effect(EFFECTS[self.action]))
                )));
            } else if i == end + 1 {
                lines.push(Line::raw(format!("{mark} {}", tr("Destination folder"))));
                lines.extend(self.folder.draw(i == self.focus));
            } else {
                lines.push(Line::raw(format!(
                    "{mark} [{}] {}",
                    if self.stop { "x" } else { " " },
                    tr("Stop on match")
                )));
            }
            if i == self.focus {
                focus = lines.len() - 1;
            }
        }
        focus
    }
}
