use super::*;
use robotou_mail::calendar::{Choice, Invitation, Scope, Selection, State as Availability};

pub(super) struct Review {
    card: Invitation,
    message: Identity,
    accounts: Vec<String>,
    sender: usize,
    person: usize,
    alias: bool,
    preview: Option<Choice>,
}
fn choice(c: Choice) -> &'static str {
    match c {
        Choice::Accept => "Accept invitation",
        Choice::Tentative => "Tentative",
        Choice::Decline => "Decline invitation",
    }
}
fn date(value: &str, jp: bool) -> String {
    if (jp || robotou_core::i18n::current() == robotou_core::i18n::Lang::ZhCn)
        && value.get(..10).is_some_and(|v| {
            chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d").is_ok() && v.is_ascii()
        })
    {
        format!(
            "{}年{}月{}日{}",
            &value[..4],
            &value[5..7],
            &value[8..10],
            &value[10..]
        )
    } else {
        value.to_owned()
    }
}
impl Review {
    fn select(&mut self) {
        self.alias = false;
        if let Some(e) = &self.card.event {
            self.person = e
                .attendees
                .iter()
                .position(|a| a.email.eq_ignore_ascii_case(&self.accounts[self.sender]))
                .unwrap_or(0);
        }
    }
    pub(super) fn lines(&self, jp: bool) -> Vec<Line<'static>> {
        let tr = |k: &'static str| translate(jp, k).to_string();
        let mut lines = vec![];
        let mut add = |s: String| lines.push(Line::raw(s));
        let Some(e) = &self.card.event else {
            add(tr(
                "Read only. Export the original message for manual handling.",
            ));
            return lines;
        };
        let scope = tr(match e.scope {
            Scope::Event => "This event",
            Scope::Series => "Entire series",
            Scope::Instance => "Only this occurrence",
        });
        add(format!(
            "{} · {} · {scope}",
            tr(if e.canceled {
                "Canceled meeting"
            } else {
                "Calendar invitation"
            }),
            e.method
        ));
        add(e.title.clone());
        let mut field = |k: &'static str, s: &str| {
            if !s.is_empty() {
                add(format!("{} · {s}", tr(k)))
            }
        };
        field("Organizer", &e.organizer);
        field("Starts", &date(&e.start, jp));
        field(
            if e.all_day {
                "Ends (exclusive)"
            } else {
                "Ends"
            },
            &date(&e.end, jp),
        );
        field("Location", &e.location);
        field("Recurrence", &e.recurrence);
        field("Occurrence", &date(&e.recurrence_id, jp));
        field("Revision", &e.sequence.to_string());
        if let Some(h) = &self.card.previous {
            let status = Status {
                id: h.id.clone(),
                phase: h.phase,
                seconds: 0,
                copy: h.copy,
            };
            let key =
                robotou_core::i18n::with_lang(robotou_core::i18n::Lang::En, || label(&status));
            let state = if h.phase == Phase::UndoWait {
                tr("Check the outbox")
            } else {
                translate(jp, &key).into()
            };
            field(
                "Previous response",
                &format!(
                    "{} · {} · {} · {state}",
                    h.sender,
                    h.attendee,
                    tr(choice(h.choice))
                ),
            );
        }
        if self.preview.is_none() {
            field(
                "Attendees",
                &e.attendees
                    .iter()
                    .map(|a| format!("{} {} {}", a.name, a.email, a.partstat))
                    .collect::<Vec<_>>()
                    .join(", "),
            );
        }
        if self.card.state != Availability::Available {
            add(tr(match self.card.state {
                Availability::Canceled => "Canceled meeting",
                Availability::Pending => "Check the outbox",
                Availability::Stale => "Newer or conflicting invitation. Reply disabled.",
                _ => "Read only. Export the original message for manual handling.",
            }));
            return lines;
        }
        let sender = &self.accounts[self.sender];
        let person = &e.attendees[self.person].email;
        field("Reply from", sender);
        field("Attendee", person);
        if sender.eq_ignore_ascii_case(&e.organizer) {
            add(tr("Tab Account · ] Attendee · PgUp/PgDn Scroll"));
            return lines;
        }
        if let Some(c) = self.preview {
            if self.card.previous.is_some() {
                add(tr("Send another response?"))
            }
            add(tr(choice(c)));
            add(tr("Check the organizer address before sending."));
            add(format!("y {} · Esc {}", tr("Queue response"), tr("Cancel")));
        } else {
            add(tr("Tab Account · ] Attendee · PgUp/PgDn Scroll"));
            if !self.alias && !sender.eq_ignore_ascii_case(person) {
                add(format!("b {}", tr("Use this attendee as my alias")))
            } else {
                add(format!(
                    "a {} · t {} · d {}",
                    tr("Accept invitation"),
                    tr("Tentative"),
                    tr("Decline invitation")
                ))
            }
        }
        lines
    }
    pub(super) fn key(
        &mut self,
        code: KeyCode,
        open: &Open,
        index: usize,
        source: &Arc<Local>,
    ) -> Option<bool> {
        if self.card.state != Availability::Available {
            return Some(false);
        }
        let e = self.card.event.as_ref()?;
        let sender = &self.accounts[self.sender];
        let person = &e.attendees[self.person].email;
        if sender.eq_ignore_ascii_case(&e.organizer) && code != KeyCode::Tab {
            return Some(false);
        }
        if let Some(choice) = self.preview {
            if code != KeyCode::Char('y') {
                return Some(false);
            }
            let View::Read(read) = &open.view else {
                return None;
            };
            let mailbox = open.boxes.get(index)?;
            if read.account != index
                || read.uid != self.message.uid
                || read.uid_validity != self.message.epoch
                || read.folder != self.message.folder
                || mailbox.uid_validity != read.uid_validity
                || mailbox.folder != read.folder
            {
                return None;
            }
            let selection = Selection {
                sender: sender.clone(),
                attendee: person.clone(),
                alias: self.alias,
                choice,
                scope: e.scope,
                digest: self.card.digest.clone(),
                previous: self.card.previous.as_ref().map(|h| h.id.clone()),
            };
            let reply = source.invitation(&read.raw)?.response(selection)?;
            let b = open.boxes.get(self.sender)?;
            b.worker
                .submit_invitation(reply, b.folder_with(Role::Sent), None)?;
            return Some(true);
        }
        match code {
            KeyCode::Tab => {
                self.sender = (self.sender + 1) % self.accounts.len();
                self.select()
            }
            KeyCode::Char(']') => {
                self.alias = false;
                self.person = (self.person + 1) % e.attendees.len()
            }
            KeyCode::Char('b') => self.alias = !sender.eq_ignore_ascii_case(person),
            KeyCode::Char(c @ ('a' | 't' | 'd'))
                if self.alias || sender.eq_ignore_ascii_case(person) =>
            {
                self.preview = Some(match c {
                    'a' => Choice::Accept,
                    't' => Choice::Tentative,
                    _ => Choice::Decline,
                })
            }
            _ => (),
        }
        Some(false)
    }
    pub(super) fn sender(&self) -> usize {
        self.sender
    }
}
impl MailPane {
    pub(in crate::tui) fn invitation_review(&mut self, index: usize, message: Identity) {
        let Some(open) = self.open_mut() else { return };
        let View::Read(r) = &open.view else { return };
        let Some(local) = open.boxes.get(index).and_then(|b| b.worker.local()) else {
            return;
        };
        let Some(card) = local.invitation(&r.raw) else {
            self.warn(t!("No calendar invitation."));
            return;
        };
        let accounts: Vec<_> = open
            .vault
            .accounts
            .iter()
            .map(|a| a.address.clone())
            .collect();
        if message.epoch == 0 || message.uid == 0 || index >= accounts.len() {
            return;
        }
        let mut review = Review {
            card,
            message,
            accounts,
            sender: index,
            person: 0,
            alias: false,
            preview: None,
        };
        review.select();
        self.outgoing = Some(Tools::new(local, index, Page::Invitation(Box::new(review))));
    }
}
