use super::*;
use robotou_mail::rules::{
    Change, Edit, Effect, Evaluation, MatchField, Panel, Proposal, Report, Results, Rule, Verdict,
};

mod editor;
use editor::Editor;
const FIELDS: [MatchField; 17] = [
    MatchField::Category,
    MatchField::From,
    MatchField::To,
    MatchField::Cc,
    MatchField::Subject,
    MatchField::Body,
    MatchField::ListId,
    MatchField::Folder,
    MatchField::HasAttachment,
    MatchField::NoAttachment,
    MatchField::LargerThan,
    MatchField::SmallerThan,
    MatchField::Read,
    MatchField::Unread,
    MatchField::Starred,
    MatchField::Unstarred,
    MatchField::Answered,
];
const EFFECTS: [Effect; 4] = [Effect::Star, Effect::Read, Effect::Unread, Effect::Move];
fn condition(field: MatchField) -> &'static str {
    match field {
        MatchField::Category => "Category",
        MatchField::From => "Sender contains",
        MatchField::To => "To contains",
        MatchField::Cc => "Cc contains",
        MatchField::Subject => "Subject contains",
        MatchField::Body => "Body contains",
        MatchField::ListId => "List ID contains",
        MatchField::Folder => "Folder",
        MatchField::HasAttachment => "Has an attachment",
        MatchField::NoAttachment => "No attachments",
        MatchField::LargerThan => "Larger than (bytes)",
        MatchField::SmallerThan => "Smaller than (bytes)",
        MatchField::Read => "Is read",
        MatchField::Unread => "Is unread",
        MatchField::Starred => "Is starred",
        MatchField::Unstarred => "Is not starred",
        MatchField::Answered => "Has been replied to",
    }
}
fn effect(action: Effect) -> &'static str {
    match action {
        Effect::Star => "Would star",
        Effect::Read => "Would mark read",
        Effect::Unread => "Would mark unread",
        Effect::Move => "Would move to",
    }
}
fn verdict(v: Verdict) -> &'static str {
    match v {
        Verdict::Match => "Matches",
        Verdict::Miss => "No match",
        Verdict::Unknown => "Insufficient data",
        Verdict::Paused => "Preview paused",
        Verdict::Stopped => "Skipped after a match",
    }
}
fn summary(jp: bool, r: &Rule) -> String {
    let tr = |k: &'static str| translate(jp, k);
    let mut parts = vec![];
    if !r.additional.is_empty() {
        parts.push(tr(if r.any {
            "Match any condition"
        } else {
            "Match all conditions"
        }));
    }
    for (field, value) in r.conditions() {
        parts.push(tr(condition(field)));
        if !value.is_empty() {
            parts.push(value);
        }
    }
    parts.push(tr(effect(r.effect)));
    if r.effect == Effect::Move {
        parts.push(&r.destination);
    }
    if r.stop {
        parts.push(tr("Stop on match"));
    }
    if r.paused {
        parts.push(tr("Preview paused"));
    }
    parts.join(" · ")
}
fn describe(jp: bool, item: &Evaluation) -> String {
    let text = summary(jp, &item.rule);
    if item.verdict == Verdict::Paused {
        text
    } else {
        format!("{text} · {}", translate(jp, verdict(item.verdict)))
    }
}
pub(in crate::tui) fn badge(panel: &Panel) -> Option<String> {
    let Some(category) = panel.category() else {
        return Some(format!("▾ {}", t!("Bayesian categories")));
    };
    let kind = if panel.label.is_some() {
        t!("Your label")
    } else {
        t!("Suggested category")
    };
    Some(format!(
        "▾ {} · {kind} · {category}",
        t!("Bayesian categories")
    ))
}

fn step(i: usize, n: usize, forward: bool) -> usize {
    let n = n.max(1);
    (i + if forward { 1 } else { n - 1 }) % n
}
enum Mode {
    Confirm,
    History,
    Loading(std::sync::mpsc::Receiver<Option<Report>>),
    Report(Option<Report>),
    Labels,
    Name(Box<Field>),
    Rules,
    New(Box<Editor>),
    Trial,
    DeleteCategory,
    Clear,
}
// Presets are choices only. They never count as training examples until selected.
fn choices(panel: &Panel) -> Vec<(&str, usize)> {
    let mut names: Vec<_> = panel
        .categories
        .iter()
        .map(|c| (c.name.as_str(), c.count))
        .collect();
    for name in ["Work", "Personal", "Travel"].map(robotou_core::i18n::tr) {
        if !names.iter().any(|(old, _)| *old == name) {
            names.push((name, 0));
        }
    }
    names
}

#[derive(Default)]
struct Picker {
    bounds: Rect,
    hits: Vec<(Rect, KeyCode, Option<usize>)>,
    scroll: Option<usize>,
    max: usize,
}

pub(super) struct Categories {
    anchor: Option<Rect>,
    picker: Picker,
    message: Identity,
    panel: Panel,
    mode: Mode,
    at: usize,
}
impl Categories {
    pub(super) fn dropdown(&self) -> bool {
        self.anchor.is_some()
            && matches!(
                self.mode,
                Mode::Labels | Mode::Name(_) | Mode::DeleteCategory
            )
    }
    pub(super) fn tick(&mut self) -> bool {
        let Mode::Loading(rx) = &self.mode else {
            return false;
        };
        self.mode = match rx.try_recv() {
            Ok(report) => Mode::Report(report),
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(_) => Mode::Report(None),
        };
        true
    }
    pub(super) fn reporting(&self) -> bool {
        matches!(
            self.mode,
            Mode::Confirm | Mode::History | Mode::Report(_) | Mode::Loading(_)
        )
    }
    pub(super) fn report_lines(&self, jp: bool) -> Vec<Line<'static>> {
        let tr = |k: &'static str| translate(jp, k);
        let mut lines = vec![Line::raw(tr("↑ ↓ Scroll · Esc Back"))];
        if matches!(self.mode, Mode::Confirm) {
            lines.push(Line::styled(
                tr("This will change your mailbox. Check the account, conditions and action."),
                Style::default().fg(Color::Yellow),
            ));
            if let Some(r) = self.panel.rules.get(self.at) {
                lines.push(Line::raw(format!(
                    "#{} · {}",
                    self.at + 1,
                    summary(jp, &r.rule)
                )));
            }
            lines.push(Line::raw(tr("The first Inbox sync sets the starting point. Only later arrivals qualify until you lock or close Mail.")));
            lines.push(Line::raw(tr(
                "Only enabled rules run, in order. Changing rules or training turns them all off.",
            )));
            lines.push(Line::raw(tr(
                "Up to 10 new messages per sync, each up to 1 MiB. A move ends processing.",
            )));
            if self
                .panel
                .automation
                .history
                .first()
                .is_some_and(|r| r.outcome == robotou_mail::rules::Outcome::Unknown)
            {
                lines.push(Line::raw(tr(
                    "Unknown · Check the mailbox before enabling again",
                )));
            }
            lines.push(Line::raw(format!(
                "y {} · Esc {}",
                tr("Enable for new mail"),
                tr("Cancel")
            )));
            return lines;
        }
        if matches!(self.mode, Mode::History) {
            use robotou_mail::rules::Outcome;
            lines.push(Line::raw(tr("Recent rule activity")));
            if self.panel.automation.history.is_empty() {
                lines.push(Line::raw(tr("No rule activity yet.")));
            }
            for r in &self.panel.automation.history {
                let state = tr(match r.outcome {
                    Outcome::Applied => "Applied",
                    Outcome::Failed => "Failed",
                    Outcome::Skipped => "Skipped",
                    Outcome::Unknown => "Unknown · Check the mailbox before enabling again",
                });
                let date = chrono::DateTime::from_timestamp(r.time, 0)
                    .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
                    .unwrap_or_default();
                lines.push(Line::raw(format!(
                    "{date} · UID {}/{} · v{} #{} · {} {} · {state}",
                    r.epoch,
                    r.uid,
                    r.revision,
                    r.index + 1,
                    tr(effect(r.effect)),
                    r.destination
                )));
            }
            return lines;
        }
        let r = match &self.mode {
            Mode::Report(Some(r)) => r,
            Mode::Report(None) => {
                lines.push(Line::raw(tr("Check the values or reopen this message.")));
                return lines;
            }
            _ => {
                lines.push(Line::raw(tr("Evaluating local examples…")));
                return lines;
            }
        };
        lines.push(Line::styled(
            tr("Leave-one-out evaluation"),
            Style::default().fg(Color::Cyan),
        ));
        lines.push(Line::raw(tr("Each label is hidden in turn. A single category or the only example of a category is skipped.")));
        let ratio = |n: usize, d: usize| {
            if d == 0 {
                "—".to_owned()
            } else {
                format!("{:.1}% ({n}/{d})", 100.0 * n as f64 / d as f64)
            }
        };
        let total = &r.total;
        let guesses = total.correct + total.wrong;
        lines.push(Line::raw(format!(
            "{} · {}    {} · {}",
            tr("Suggestion accuracy"),
            ratio(total.correct, guesses),
            tr("Suggestion coverage"),
            ratio(guesses, guesses + total.abstained)
        )));
        lines.push(Line::raw(tr("Correct / Wrong / No suggestion / Skipped")));
        let counts = |name: &str, c: &Results| {
            Line::raw(format!(
                "{name} · {} / {} / {} / {}",
                c.correct, c.wrong, c.abstained, c.skipped
            ))
        };
        lines.push(counts(tr("All categories"), total));
        for (name, c) in &r.categories {
            lines.push(counts(name, c));
        }
        lines.push(Line::styled(
            format!("{} · {}", tr("Batch preview"), r.trials.len()),
            Style::default().fg(Color::Cyan),
        ));
        if r.trials.is_empty() {
            lines.push(Line::raw(tr(
                "Add messages to the test batch to preview saved rules.",
            )));
            return lines;
        }
        if r.matches.is_empty() {
            lines.push(Line::raw(tr("No preview rules yet.")));
        }
        if r.proposed_index.is_some() {
            lines.push(Line::raw(tr("Saved → Proposed · No changes saved")));
        }
        for (i, (count, rule)) in r.matches.iter().zip(&r.rules).enumerate() {
            let before = r
                .previous_matches
                .as_ref()
                .map(|v| format!("{} → ", v.get(i).map_or("—".to_owned(), usize::to_string)))
                .unwrap_or_default();
            if r.proposed_index == Some(i) {
                if let Some(saved) = self.panel.rules.get(i) {
                    lines.push(Line::raw(format!(
                        "#{} · {} →",
                        i + 1,
                        summary(jp, &saved.rule)
                    )));
                }
            }
            lines.push(Line::raw(format!(
                "#{} · {} {before}{count}/{} · {}",
                i + 1,
                tr("Matches"),
                r.trials.len(),
                summary(jp, rule)
            )));
        }
        for (i, item) in r.trials.iter().enumerate() {
            let name = match &item.category {
                Some(s) => format!(
                    "{} · {s}",
                    tr(if item.manual {
                        "Your label"
                    } else {
                        "Suggested category"
                    })
                ),
                None => tr("No suggestion").to_owned(),
            };
            lines.push(Line::raw(format!(
                "{} · {} · {} · {name}",
                i + 1,
                item.folder,
                item.subject
            )));
            if !item.verdicts.is_empty() {
                lines.push(Line::raw(
                    item.verdicts
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            let before = item
                                .previous
                                .as_ref()
                                .map(|v| {
                                    format!("{} → ", v.get(i).map_or("—", |v| tr(verdict(*v))))
                                })
                                .unwrap_or_default();
                            format!("#{} {before}{}", i + 1, tr(verdict(*v)))
                        })
                        .collect::<Vec<_>>()
                        .join(" · "),
                ));
            }
        }
        lines
    }

    fn select(&mut self) {
        self.at = self
            .panel
            .categories
            .iter()
            .position(|c| Some(c.name.as_str()) == self.panel.category())
            .unwrap_or(0);
    }
    pub(super) fn paste(&mut self, s: &str) {
        match &mut self.mode {
            Mode::Name(f) => f.paste(s),
            Mode::New(e) => {
                if let Some(f) = e.active() {
                    f.paste(s)
                }
            }
            _ => (),
        }
    }
    pub(super) fn entering(&self) -> bool {
        matches!(self.mode, Mode::New(_) | Mode::Name(_))
    }
    pub(super) fn mouse(&mut self, ev: MouseEvent) -> Option<KeyEvent> {
        if !matches!(
            self.mode,
            Mode::Labels | Mode::Name(_) | Mode::DeleteCategory
        ) {
            return None;
        }
        let offset = self.picker.scroll.unwrap_or(0);
        match ev.kind {
            MouseEventKind::ScrollDown => {
                self.picker.scroll = Some((offset + WHEEL_STEP).min(self.picker.max))
            }
            MouseEventKind::ScrollUp => {
                self.picker.scroll = Some(offset.saturating_sub(WHEEL_STEP))
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(&(_, key, choice)) = self
                    .picker
                    .hits
                    .iter()
                    .find(|(area, _, _)| area.contains((ev.column, ev.row).into()))
                else {
                    if self.dropdown() && !self.picker.bounds.contains((ev.column, ev.row).into()) {
                        return Some(KeyCode::Esc.into());
                    }
                    return None;
                };
                if let Some(i) = choice {
                    self.at = i;
                }
                return Some(key.into());
            }
            _ => {}
        }
        None
    }

    pub(super) fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        account: &str,
        jp: bool,
        error: bool,
    ) {
        let tr = |k: &'static str| translate(jp, k);
        self.picker.hits.clear();
        let origin = (area.x, area.y);
        let mut actions = Vec::new();
        let p = &self.panel;
        let mut lines = vec![Line::styled(
            format!(
                "{} · {} · {account} · F2 日本語",
                tr("Bayesian categories"),
                tr("Local categories")
            ),
            Style::default().fg(Color::Cyan),
        )];
        if !p.automation.enabled.is_empty() {
            lines.push(Line::styled(
                format!(
                    "{} · {} · A {}",
                    tr("Automatic rules"),
                    p.automation.enabled.len(),
                    tr("Stop all automatic rules")
                ),
                Style::default().fg(Color::Yellow),
            ));
            if p.automation.waiting {
                lines.push(Line::raw(tr("Waiting for the first Inbox sync")));
            }
        }
        if error {
            lines.push(Line::styled(
                tr("Check the values or reopen this message."),
                Style::default().fg(Color::Red),
            ))
        }
        if self.dropdown() {
            lines.remove(0);
        }
        if let Some(name) = p.category().filter(|_| !self.dropdown()) {
            lines.push(Line::raw(format!(
                "{} · {name}",
                tr(if p.label.is_some() {
                    "Your label"
                } else {
                    "Suggested category"
                })
            )));
            if let Some(s) = &p.suggestion {
                lines.push(Line::raw(format!(
                    "{} · {}",
                    tr("Clues"),
                    s.terms.join(" · ")
                )))
            }
        }
        let mut focus = 0;
        match &self.mode {
            Mode::Confirm | Mode::History | Mode::Loading(_) | Mode::Report(_) => {
                unreachable!("report uses the scrollable viewer")
            }
            Mode::Labels => {
                if !self.dropdown() {
                    lines.push(Line::raw(tr("Click a category to apply or change it.")));
                }
                if let Some(target) = p.filing_folder() {
                    actions.push((lines.len(), KeyCode::Char('m'), None));
                    lines.push(Line::styled(
                        format!("[ m · {} → {target} ]", tr("Confirm and move")),
                        Style::default().fg(Color::Green),
                    ));
                }
                for (key, label) in [
                    (KeyCode::Esc, "Back"),
                    (KeyCode::Char('n'), "New category"),
                    (KeyCode::Char('d'), "Delete category"),
                    (KeyCode::Char('u'), "Forget this label"),
                ] {
                    if key == KeyCode::Char('d') && p.categories.get(self.at).is_none() {
                        continue;
                    }
                    if key == KeyCode::Char('u') && p.label.is_none() {
                        continue;
                    }
                    actions.push((lines.len(), key, None));
                    lines.push(Line::styled(
                        format!("[ {} ]", tr(label)),
                        Style::default().fg(Color::Cyan),
                    ));
                }
                for (i, (name, count)) in choices(p).into_iter().enumerate() {
                    let active = p.label.as_deref() == Some(name);
                    let cursor = if i == self.at {
                        focus = lines.len();
                        "›"
                    } else {
                        " "
                    };
                    let mark = if active { "✓" } else { "○" };
                    let suffix = if count == 0 {
                        String::new()
                    } else {
                        format!(" ({count})")
                    };
                    let color = if active { Color::Green } else { Color::Cyan };
                    if !active || self.dropdown() {
                        actions.push((lines.len(), KeyCode::Enter, Some(i)));
                    }
                    let remove = if self.dropdown() && count > 0 {
                        "  ×"
                    } else {
                        ""
                    };
                    lines.push(Line::styled(
                        format!("{cursor} {mark} {name}{suffix}{remove}"),
                        Style::default().fg(color),
                    ));
                }
                if !self.dropdown() {
                    lines.push(Line::raw(tr(
                        "Only your labels train this account. Saving a preview does not enable it.",
                    )));
                    if p.categories.len() < 2 {
                        lines.push(Line::raw(tr(
                            "Label examples in at least two categories to get suggestions.",
                        )))
                    } else if p.category().is_none() {
                        lines.push(Line::raw(tr("No clear suggestion. Choose a category.")))
                    }
                    lines.push(Line::raw(tr(
                        "↑ ↓ Choose · Enter Label · n New category · u Forget label",
                    )));
                    lines.push(Line::raw(tr(
                        "r Test rule · p Preview rules · Delete Clear training · Esc Back",
                    )));
                    lines.push(Line::raw(format!(
                        "{} · {}/{}",
                        tr("Test batch · This session only"),
                        p.batch.count,
                        p.batch.limit
                    )));
                    let mut actions = vec![];
                    if p.batch.selected || p.batch.count < p.batch.limit {
                        actions.push(format!(
                            "b {}",
                            tr(if p.batch.selected {
                                "Remove from test batch"
                            } else {
                                "Add to test batch"
                            })
                        ));
                    }
                    if p.batch.count > 0 {
                        actions.push(format!("B {}", tr("Clear test batch")));
                    }
                    actions.push(format!("e {}", tr("Evaluate and preview batch")));
                    lines.push(Line::raw(actions.join(" · ")));
                }
            }
            Mode::Name(f) => {
                lines.push(Line::raw(tr("New category")));
                lines.extend(f.draw(true));
                actions.push((lines.len(), KeyCode::Enter, None));
                lines.push(Line::styled(
                    format!("[ {} ]", tr("Label this message")),
                    Style::default().fg(Color::Cyan),
                ));
                focus = lines.len();
                actions.push((lines.len(), KeyCode::Esc, None));
                lines.push(Line::styled(
                    format!("[ {} ]", tr("Cancel")),
                    Style::default().fg(Color::Cyan),
                ));
            }
            Mode::DeleteCategory => {
                let category = &p.categories[self.at];
                lines.push(Line::raw(format!(
                    "{account} · {} ({})",
                    category.name, category.count
                )));
                lines.push(Line::raw(tr(
                    "Remove these labels? Messages and rules will stay.",
                )));
                for (key, label) in [
                    (KeyCode::Esc, "Cancel"),
                    (KeyCode::Char('y'), "Delete category"),
                ] {
                    actions.push((lines.len(), key, None));
                    lines.push(Line::styled(
                        format!("[ {} ]", tr(label)),
                        Style::default().fg(if key == KeyCode::Esc {
                            Color::Cyan
                        } else {
                            Color::Red
                        }),
                    ));
                }
            }
            Mode::Clear => {
                lines.push(Line::raw(tr(
                    "Forget all labels for this account? Preview rules will stay.",
                )));
                lines.push(Line::raw(format!(
                    "y {} · Esc {}",
                    tr("Clear training"),
                    tr("Cancel")
                )));
            }
            Mode::Rules => {
                lines.push(Line::raw(tr("Rule preview for this message")));
                lines.push(Line::raw(tr(
                    "↑ ↓ Choose · r Test rule · m Move earlier · Delete Remove preview · Esc Back",
                )));
                lines.push(Line::raw(tr(
                    "Enter Edit rule · Space Pause or resume preview",
                )));
                lines.push(Line::raw(tr(
                    "a Enable or turn off · A Stop all · h Activity",
                )));
                lines.push(Line::raw(tr("Only enabled rules run, in order. Changing rules or training turns them all off.")));
                if p.rules.is_empty() {
                    lines.push(Line::raw(tr("No preview rules yet.")))
                }
                for (i, r) in p.rules.iter().enumerate() {
                    let mark = if i == self.at {
                        focus = lines.len();
                        "›"
                    } else {
                        " "
                    };
                    let status = if p.automation.enabled.contains(&i) {
                        format!(" · {}", tr("Automatic this session"))
                    } else {
                        String::new()
                    };
                    lines.push(Line::raw(format!(
                        "{mark} {} · {}{status}",
                        i + 1,
                        describe(jp, r)
                    )));
                }
            }
            Mode::Trial => {
                if p.batch.count > 0 {
                    lines.push(Line::raw(format!("e {}", tr("Compare on test batch"))));
                }
                if let Some(r) = &p.trial {
                    lines.push(Line::raw(describe(jp, r)))
                }
                lines.push(Line::raw(format!(
                    "Ctrl+S {} · Enter {} · Esc {}",
                    tr(if p.trial_index.is_some() {
                        "Replace preview"
                    } else {
                        "Save preview only"
                    }),
                    tr("Edit rule"),
                    tr("Discard preview")
                )));
            }
            Mode::New(e) => focus = e.draw(jp, &mut lines),
        }
        let mut rows = Vec::new();
        let mut scroll = 0;
        if area.width == 0 {
            return;
        }
        let area = if let Some(anchor) = self
            .anchor
            .filter(|_| self.dropdown() && area.width >= 12 && area.height >= 5)
        {
            let width = area.width.min(46);
            let required = lines
                .iter()
                .map(|line| wrap_styled_line(line, width - 2).len())
                .sum::<usize>();
            let height = area.height.min((required + 2).min(18) as u16);
            let rect = Rect::new(
                area.x + anchor.x.min(area.width - width),
                area.y + anchor.bottom().min(area.height - height),
                width,
                height,
            );
            let block = robotou_core::theme::window_block().title(tr("Bayesian categories"));
            let inner = block.inner(rect);
            Clear.render(rect, buf);
            block.render(rect, buf);
            inner
        } else {
            area
        };
        self.picker.bounds = Rect::new(
            area.x - origin.0,
            area.y - origin.1,
            area.width,
            area.height,
        );
        let mut offsets = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            offsets.push(rows.len());
            rows.extend(wrap_styled_line(line, area.width));
            if i == focus {
                scroll = rows.len().saturating_sub(area.height as usize)
            }
        }
        offsets.push(rows.len());
        self.picker.max = rows.len().saturating_sub(area.height as usize);
        scroll = self.picker.scroll.unwrap_or(scroll).min(self.picker.max);
        self.picker.scroll = Some(scroll);
        for (line, key, choice) in actions {
            for (y, row) in rows
                .iter()
                .enumerate()
                .take(offsets[line + 1])
                .skip(offsets[line])
            {
                if y >= scroll && y - scroll < area.height as usize {
                    let width = row.width().min(area.width as usize) as u16;
                    if self.dropdown()
                        && choice.is_some_and(|i| i < p.categories.len())
                        && y + 1 == offsets[line + 1]
                        && width > 0
                    {
                        self.picker.hits.push((
                            Rect::new(
                                area.x - origin.0 + width - 1,
                                area.y - origin.1 + (y - scroll) as u16,
                                1,
                                1,
                            ),
                            KeyCode::Char('d'),
                            choice,
                        ));
                    }
                    self.picker.hits.push((
                        Rect::new(
                            area.x - origin.0,
                            area.y - origin.1 + (y - scroll) as u16,
                            width,
                            1,
                        ),
                        key,
                        choice,
                    ));
                }
            }
        }
        Paragraph::new(rows)
            .scroll((scroll as u16, 0))
            .render(area, buf);
    }
    pub(super) fn key(
        &mut self,
        k: KeyEvent,
        open: &mut Open,
        index: usize,
        local: &Arc<Local>,
    ) -> Option<bool> {
        self.picker = Picker::default();
        let code = k.code;
        if code == KeyCode::Esc {
            if matches!(self.mode, Mode::Labels) {
                return Some(true);
            }
            if matches!(self.mode, Mode::Confirm | Mode::History) {
                self.mode = Mode::Rules;
                return Some(false);
            }
            if self.reporting() && self.panel.trial.is_some() {
                self.mode = Mode::Trial;
                return Some(false);
            }
            self.panel.trial = None;
            self.panel.trial_index = None;
            self.mode = Mode::Labels;
            self.select();
            return Some(false);
        }
        let filing = matches!(self.mode, Mode::Labels)
            && code == KeyCode::Char('m')
            && k.modifiers.is_empty();
        if filing
            && (k.kind != ratatui::crossterm::event::KeyEventKind::Press
                || self.panel.filing_folder().is_none()
                || open
                    .pending_mutations
                    .iter()
                    .any(|m| m.account_index == index && m.action_kind == "move messages"))
        {
            return Some(false);
        }
        let edit = match (&mut self.mode, code) {
            (Mode::Labels, _) if filing => Edit::Label {
                name: self.panel.category()?.to_owned(),
            },
            (Mode::Rules, KeyCode::Char('a')) if !self.panel.rules.is_empty() => {
                if !self.panel.automation.enabled.contains(&self.at) {
                    if !self.panel.rules.get(self.at)?.rule.paused {
                        self.mode = Mode::Confirm;
                    }
                    return Some(false);
                }
                Edit::Automatic {
                    index: self.at,
                    enabled: false,
                }
            }
            (Mode::Confirm, KeyCode::Char('y')) => Edit::Automatic {
                index: self.at,
                enabled: true,
            },
            (Mode::Labels | Mode::Rules | Mode::History, KeyCode::Char('A')) => {
                local.stop_automation();
                self.panel.automation.enabled.clear();
                self.panel.automation.waiting = false;
                return Some(false);
            }
            (Mode::Rules, KeyCode::Char('h')) => {
                let View::Read(r) = &open.view else {
                    return None;
                };
                self.panel = local.categories_for(&self.message, &r.raw, None)?;
                self.at = self.at.min(self.panel.rules.len().saturating_sub(1));
                self.mode = Mode::History;
                return Some(false);
            }
            (Mode::Labels, KeyCode::Char('b'))
                if self.panel.batch.selected || self.panel.batch.count < self.panel.batch.limit =>
            {
                Edit::Select {
                    selected: !self.panel.batch.selected,
                }
            }
            (Mode::Labels, KeyCode::Char('B')) if self.panel.batch.count > 0 => Edit::ClearBatch,
            (Mode::Labels | Mode::Rules | Mode::Trial, KeyCode::Char('e')) => {
                let proposal = self.panel.trial.as_ref().map(|trial| Proposal {
                    index: self.panel.trial_index,
                    rule: trial.rule.clone(),
                });
                let local = Arc::clone(local);
                let revision = self.panel.revision;
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::Builder::new()
                    .name("mail-category-report".into())
                    .spawn(move || {
                        let _ = tx.send(local.preview_report(revision, proposal));
                    })
                    .ok()?;
                self.mode = Mode::Loading(rx);
                return Some(false);
            }
            (Mode::Name(f), KeyCode::Enter) => Edit::Label {
                name: f.text.trim().to_owned(),
            },
            (Mode::Name(f), _) => {
                f.key(&k);
                return Some(false);
            }
            (Mode::Labels, KeyCode::Char('n')) => {
                self.mode = Mode::Name(Box::new(Field::line("")));
                return Some(false);
            }
            (Mode::Labels, KeyCode::Enter) => {
                let name = choices(&self.panel).get(self.at)?.0;
                if self.panel.label.as_deref() == Some(name) {
                    return Some(self.anchor.is_some());
                }
                Edit::Label {
                    name: name.to_owned(),
                }
            }
            (Mode::Labels, KeyCode::Char('d')) | (Mode::Labels, KeyCode::Delete)
                if self.anchor.is_some() || code == KeyCode::Char('d') =>
            {
                if self.at < self.panel.categories.len() {
                    self.mode = Mode::DeleteCategory;
                }
                return Some(false);
            }
            (Mode::DeleteCategory, KeyCode::Char('y')) => Edit::DeleteCategory {
                name: self.panel.categories.get(self.at)?.name.clone(),
            },
            (Mode::Labels, KeyCode::Char('u')) if self.panel.label.is_some() => Edit::Forget,
            (Mode::Labels, KeyCode::Delete) if !self.panel.categories.is_empty() => {
                self.mode = Mode::Clear;
                return Some(false);
            }
            (Mode::Clear, KeyCode::Char('y')) => Edit::ClearTraining,
            (Mode::Labels, KeyCode::Char('p')) => {
                self.mode = Mode::Rules;
                self.at = 0;
                return Some(false);
            }
            (Mode::Labels | Mode::Rules, KeyCode::Char('r')) => {
                self.mode = Mode::New(Box::new(Editor::new(self.panel.category(), None, None)));
                return Some(false);
            }
            (Mode::Rules, KeyCode::Char(' ')) if !self.panel.rules.is_empty() => Edit::Pause {
                index: self.at,
                paused: !self.panel.rules.get(self.at)?.rule.paused,
            },
            (Mode::Rules | Mode::Trial, KeyCode::Enter) => {
                let (item, index) = if matches!(self.mode, Mode::Rules) {
                    (self.panel.rules.get(self.at)?, Some(self.at))
                } else {
                    (self.panel.trial.as_ref()?, self.panel.trial_index)
                };
                self.mode = Mode::New(Box::new(Editor::new(
                    self.panel.category(),
                    Some(&item.rule),
                    index,
                )));
                return Some(false);
            }
            (Mode::New(e), _) => {
                let Some(rule) = e.key(k, self.panel.category()) else {
                    return Some(false);
                };
                if let Some(index) = e.index {
                    Edit::TestReplacement { index, rule }
                } else {
                    Edit::Preview { rule }
                }
            }
            (Mode::Trial, _) if robotou_core::keymap::control(&k, 's') => {
                let rule = self.panel.trial.as_ref()?.rule.clone();
                if let Some(index) = self.panel.trial_index {
                    Edit::Replace { index, rule }
                } else {
                    Edit::Save { rule }
                }
            }
            (Mode::Rules, KeyCode::Delete) => Edit::Remove { index: self.at },
            (Mode::Rules, KeyCode::Char('m')) if self.at > 0 => Edit::Earlier { index: self.at },
            (Mode::Rules | Mode::Labels, KeyCode::Down | KeyCode::Up) => {
                let n = if matches!(self.mode, Mode::Rules) {
                    self.panel.rules.len()
                } else {
                    choices(&self.panel).len()
                };
                self.at = step(self.at, n, code == KeyCode::Down);
                return Some(false);
            }
            _ => return Some(false),
        };
        let mailbox = open.boxes.get_mut(index)?;
        let View::Read(r) = &mut open.view else {
            return None;
        };
        if r.account != index
            || r.folder != self.message.folder
            || r.uid_validity != self.message.epoch
            || r.uid != self.message.uid
            || mailbox.uid_validity != r.uid_validity
            || mailbox.folder != r.folder
        {
            return None;
        }
        let close = self.dropdown()
            && matches!(
                edit,
                Edit::Label { .. } | Edit::Forget | Edit::DeleteCategory { .. }
            );
        let new_mode = match edit {
            Edit::Preview { .. } | Edit::TestReplacement { .. } => Mode::Trial,
            Edit::Save { .. }
            | Edit::Automatic { .. }
            | Edit::Pause { .. }
            | Edit::Replace { .. }
            | Edit::Remove { .. }
            | Edit::Earlier { .. } => Mode::Rules,
            _ => Mode::Labels,
        };
        let earlier = matches!(edit, Edit::Earlier { .. });
        let saved = matches!(edit, Edit::Save { .. });
        let destination = filing
            .then(|| self.panel.filing_folder().map(str::to_owned))
            .flatten();
        self.panel = local.categories_for(
            &self.message,
            &r.raw,
            Some(Change {
                key: self.panel.key.clone(),
                revision: self.panel.revision,
                edit,
            }),
        )?;
        if let Some(row) = mailbox.messages.iter_mut().find(|m| m.uid == r.uid) {
            row.category = self.panel.category().map(str::to_owned);
        }
        r.layout.category = badge(&self.panel);
        r.layout.width = 0;
        r.layout.category_hit = None;
        if let Some(to) = destination {
            if mailbox
                .folders
                .iter()
                .any(|f| f.name == r.folder && f.shown == to)
            {
                return Some(true);
            }
            if !mailbox.worker.send(Request::Move {
                ensure_category: true,
                junk: None,
                batch: None,
                folder: r.folder.clone(),
                uid_validity: r.uid_validity,
                uids: vec![r.uid],
                to,
            }) {
                return None;
            }
            MailPane::track_mutation(open, index, "move messages");
            open.view = View::List;
            return Some(true);
        }
        if close {
            return Some(true);
        }
        self.mode = new_mode;
        if matches!(self.mode, Mode::Labels) {
            self.select()
        } else if matches!(self.mode, Mode::Rules) {
            let last = self.panel.rules.len().saturating_sub(1);
            self.at = if saved {
                last
            } else if earlier {
                self.at - 1
            } else {
                self.at.min(last)
            };
        }
        Some(false)
    }
}
impl MailPane {
    pub(in crate::tui) fn show_categories(&mut self, index: usize, message: Identity) {
        self.show_categories_at(index, message, None);
    }
    pub(in crate::tui) fn show_categories_at(
        &mut self,
        index: usize,
        message: Identity,
        anchor: Option<Rect>,
    ) {
        let Some(open) = self.open_mut() else { return };
        let View::Read(r) = &open.view else { return };
        let Some(local) = open.boxes.get(index).and_then(|b| b.worker.local()) else {
            self.warn(t!("Cannot open encrypted mail data."));
            return;
        };
        let Some(panel) = local.categories_for(&message, &r.raw, None) else {
            self.warn(t!("Cannot open encrypted mail data."));
            return;
        };
        let mut categories = Categories {
            anchor,
            picker: Picker::default(),
            message,
            panel,
            mode: Mode::Labels,
            at: 0,
        };
        categories.select();
        self.outgoing = Some(Tools::new(
            local,
            index,
            Page::Categories(Box::new(categories)),
        ));
    }
}
