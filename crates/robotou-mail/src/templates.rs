//! Templates contain literal subject and body text. No recipients, headers,
//! attachment references or executable substitutions are stored.
use crate::offline::{Local, Owner, Revision};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub struct Template {
    pub revision: Revision,
    pub name: String,
    pub subject: String,
    pub body: String,
}
#[derive(Serialize, Deserialize)]
struct Library {
    owner: Owner,
    seconds: u8,
    items: Vec<Template>,
}

impl Local {
    fn library<T>(&self, write: bool, apply: impl FnOnce(&mut Library) -> Option<T>) -> Option<T> {
        self.records(
            "templates",
            "RTO-TEMPLATES-1\n",
            "robotou/mail/templates/v1",
            write,
            |all: &mut Vec<Library>| {
                if !all.iter().any(|l| l.owner == self.owner) {
                    all.push(Library {
                        owner: self.owner.clone(),
                        seconds: 10,
                        items: vec![],
                    });
                }
                apply(all.iter_mut().find(|l| l.owner == self.owner)?)
            },
        )
    }
    pub fn undo_seconds(&self) -> Option<u8> {
        self.library(false, |l| (l.seconds <= 30).then_some(l.seconds))
    }
    pub fn set_undo_seconds(&self, seconds: u8) -> Option<()> {
        if seconds > 30 {
            return None;
        }
        self.library(true, |l| {
            l.seconds = seconds;
            Some(())
        })
    }
    pub fn templates(&self) -> Option<Vec<Template>> {
        self.library(false, |l| Some(std::mem::take(&mut l.items)))
    }
    pub fn remove_template(&self, rev: &Revision) -> Option<()> {
        self.library(true, |l| {
            let at = l.items.iter().position(|t| t.revision == *rev)?;
            l.items.remove(at);
            Some(())
        })
    }
    pub fn save_template(
        &self,
        prior: Option<&Revision>,
        name: &str,
        subject: &str,
        body: &str,
    ) -> Option<Revision> {
        let name = name.trim();
        if name.is_empty()
            || name.len() > 256
            || name.chars().any(char::is_control)
            || subject.len() > 4096
            || subject.contains(['\r', '\n'])
            || body.len() > 256 * 1024
        {
            return None;
        }
        self.library(true, |l| {
            let revision = if let Some(rev) = prior {
                let at = l.items.iter().position(|t| t.revision == *rev)?;
                l.items.remove(at);
                Revision {
                    id: rev.id.clone(),
                    version: rev.version.checked_add(1)?,
                }
            } else {
                Revision {
                    id: robotou_core::capability::random_text(18),
                    version: 1,
                }
            };
            if l.items.len() >= 64 || l.items.iter().any(|t| t.name.eq_ignore_ascii_case(name)) {
                return None;
            }
            l.items.insert(
                0,
                Template {
                    revision: revision.clone(),
                    name: name.into(),
                    subject: subject.into(),
                    body: body.into(),
                },
            );
            Some(revision)
        })
    }
    pub fn preview_template(&self, rev: &Revision, to: &str) -> Option<Template> {
        let mut t = self.templates()?.into_iter().find(|t| t.revision == *rev)?;
        let name = crate::compose::parse_addresses(to)
            .ok()
            .and_then(|v| v.into_iter().next())
            .map(|m| m.name)
            .filter(|n| !n.is_empty() && !n.chars().any(char::is_control));
        let date = chrono::Local::now().format("%Y-%m-%d").to_string();
        let expand = |s: &str| {
            s.replace("{{date}}", &date)
                .replace("{{name}}", name.as_deref().unwrap_or("{{name}}"))
        };
        t.subject = expand(&t.subject);
        t.body = expand(&t.body);
        Some(t)
    }
}
