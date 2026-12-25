use super::*;
use robotou_core::suggest::{Action, Candidate, SuggestionList};
use std::collections::BTreeSet;

pub(super) struct Form {
    original: Person,
    pub discard: bool,
    pub fields: Vec<Draft>,
    pub at: usize,
    pub choices: SuggestionList,
    // One entry per pair of fields after the core fields.
    relations: Vec<bool>,
}

impl Form {
    pub fn new(p: Person, rows: &[Person]) -> Self {
        let mut fields: Vec<_> = p.fields.iter().cloned().map(Draft::new).collect();
        let mut relations = vec![];
        for (label, value) in &p.extras {
            fields.extend([Draft::new(label.clone()), Draft::new(value.clone())]);
            relations.push(false);
        }
        for (peer, label) in &p.links {
            let name = rows
                .iter()
                .find(|r| r.id() == *peer)
                .map(Person::label)
                .unwrap_or_default();
            fields.extend([Draft::new(label.clone()), Draft::new(name)]);
            relations.push(true);
        }
        Self {
            original: p,
            discard: false,
            fields,
            relations,
            at: 0,
            choices: Default::default(),
        }
    }
    pub fn changed(&self, rows: &[Person]) -> bool {
        let initial = Self::new(self.original.clone(), rows);
        self.relations != initial.relations
            || self
                .fields
                .iter()
                .map(Draft::value)
                .ne(initial.fields.iter().map(Draft::value))
    }
    pub fn label(&self, index: usize) -> &'static str {
        if index < LABELS.len() {
            return LABELS[index];
        }
        match (
            self.relations[(index - LABELS.len()) / 2],
            index.is_multiple_of(2),
        ) {
            (true, true) => "Relationship",
            (true, false) => "Contact",
            (false, true) => "Field name",
            (false, false) => "Value",
        }
    }
    pub fn dropdown(&self) -> bool {
        matches!(self.at, COMPANY | AVATAR) || self.label(self.at) == "Contact"
    }
    pub fn focus(&mut self, i: usize) {
        self.choices.close();
        self.at = i;
    }
    pub fn suggest(&mut self, rows: &[Person], all: bool) {
        let typed = if all {
            String::new()
        } else {
            self.fields[self.at].value()
        };
        let list = match self.at {
            COMPANY => rows
                .iter()
                .map(|p| p.fields[COMPANY].clone())
                .filter(|v| !v.is_empty())
                .collect::<BTreeSet<_>>(),
            AVATAR => {
                self.choices.path(
                    &self.fields[self.at].value(),
                    &std::env::current_dir().unwrap_or_default(),
                    false,
                );
                return;
            }
            _ if self.label(self.at) == "Contact" => rows
                .iter()
                .filter(|r| r.id() != self.original.id())
                .map(Person::label)
                .collect(),
            _ => return,
        };
        self.choices.values(
            &typed,
            list.into_iter().map(|v| Candidate {
                label: v.clone(),
                value: v,
                folder: false,
            }),
        );
        self.choices.open();
    }
    pub fn apply(&mut self, action: Action) -> bool {
        match action {
            Action::Ignored => false,
            Action::Consumed => true,
            Action::Accept(c) => {
                self.fields[self.at] = Draft::new(c.value);
                if c.folder {
                    self.suggest(&[], false);
                }
                true
            }
        }
    }
    pub fn add(&mut self, relation: bool) {
        self.focus(self.fields.len());
        self.fields
            .extend([Draft::new(String::new()), Draft::new(String::new())]);
        self.relations.push(relation);
    }
    pub fn remove(&mut self) {
        if self.at >= LABELS.len() {
            let start = self.at / 2 * 2;
            self.fields.drain(start..start + 2);
            self.relations.remove((start - LABELS.len()) / 2);
            self.focus(start.min(self.fields.len() - 1));
        }
    }
    pub fn key(&mut self, k: KeyEvent, rows: &[Person]) -> Result<()> {
        let action = self.choices.key(&k);
        if self.apply(action) {
            return Ok(());
        }
        match k.code {
            K::Down | K::Enter | K::Tab => self.focus((self.at + 1) % self.fields.len()),
            K::BackTab | K::Up => self.focus((self.at + self.fields.len() - 1) % self.fields.len()),
            K::F(3) => self.add(false),
            K::F(4) => self.add(true),
            code => {
                self.fields[self.at].edit(code)?;
                if self.at != AVATAR && matches!(code, K::Char(_) | K::Backspace | K::Delete) {
                    self.suggest(rows, false)
                }
            }
        }
        Ok(())
    }
    pub fn save(&mut self, db: &Connection, rows: &[Person]) -> Result<i64> {
        let values: Vec<_> = self
            .fields
            .iter()
            .map(|d| d.value().trim().to_owned())
            .collect();
        let mut p = Person {
            key: self.original.key,
            fields: std::array::from_fn(|i| values[i].clone()),
            ..Default::default()
        };
        if p.fields[0].is_empty() {
            self.focus(0);
            anyhow::bail!(tr("Enter a contact name"));
        }
        for (i, &relation) in self.relations.iter().enumerate() {
            let index = LABELS.len() + i * 2;
            let (name, value) = (&values[index], &values[index + 1]);
            if name.is_empty() || value.is_empty() {
                self.focus(index + usize::from(!name.is_empty()));
                anyhow::bail!(tr("Complete both fields or remove the pair"));
            }
            if relation {
                let Some(peer) = rows
                    .iter()
                    .find(|r| r.id() != p.id() && r.label() == *value)
                else {
                    self.focus(index + 1);
                    self.suggest(rows, true);
                    anyhow::bail!(tr("Choose a different contact from the list"));
                };
                if p.links.contains(&(peer.id(), name.clone())) {
                    self.focus(index);
                    anyhow::bail!(tr("Duplicate relationship"));
                }
                p.links.push((peer.id(), name.clone()));
            } else {
                p.extras.push((name.clone(), value.clone()));
            }
        }
        let replace = p.fields[AVATAR] != self.original.fields[AVATAR];
        let result = store::save(db, &p, replace);
        if replace && result.is_err() {
            self.focus(AVATAR);
        }
        result
    }
}
