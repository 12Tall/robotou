//! Suggestions only edit a draft. File selection goes through the normal attachment checks.
use super::*;

const COMMANDS: &[&str] = &[
    "/attach",
    "/model",
    "/effort",
    "/permissions",
    "/manual",
    "/full",
    "/workspace",
    "/local",
    "/chats",
    "/new",
    "/review",
];
const MENTIONS: &[&str] = &[
    "@selection",
    "@file",
    "@terminal",
    "@problems",
    "@page",
    "@sql",
];

#[derive(Default)]
pub(super) struct Suggestions {
    pub rows: Vec<(String, bool)>,
    pub index: usize,
    pub dismissed: bool,
    files: Vec<String>,
    pending: Option<mpsc::Receiver<Vec<String>>>,
}

impl AgentPane {
    pub(super) fn token(&self) -> Option<&str> {
        let c = self.active_chat();
        if c.run.batch.is_some()
            || c.awaiting().is_some()
            || c.run.reason_for.is_some()
            || c.cursor != char_len(&c.input)
        {
            return None;
        }
        let token = c.input.rsplit(char::is_whitespace).next()?;
        (token.starts_with('@') || (token.starts_with('/') && token == c.input)).then_some(token)
    }
    pub fn suggest_files(&mut self, files: mpsc::Receiver<Vec<String>>) {
        self.suggestions.pending = Some(files);
    }
    pub(super) fn poll_files(&mut self) -> bool {
        let Some(rx) = self.suggestions.pending.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Ok(files) => self.suggestions.files = files,
            Err(_) => {}
        }
        self.suggestions.pending = None;
        self.update_suggestions();
        true
    }
    pub(super) fn update_suggestions(&mut self) {
        self.suggestions.rows.clear();
        self.suggestions.index = 0;
        if self.suggestions.dismissed {
            return;
        }
        let Some(token) = self.token() else { return };
        let is_file = token.starts_with('@');
        let mut rows = (if is_file { MENTIONS } else { COMMANDS })
            .iter()
            .filter(|s| s.starts_with(token) && **s != token)
            .map(|s| (s.to_string(), false))
            .collect::<Vec<_>>();
        if is_file {
            let query = token[1..].to_lowercase();
            rows.extend(
                self.suggestions
                    .files
                    .iter()
                    .filter(|path| path.to_lowercase().contains(&query))
                    .take(12)
                    .map(|s| (s.clone(), true)),
            );
        }
        self.suggestions.rows = rows;
    }
    pub(super) fn accept_suggestion(&mut self, index: usize, ctx: &mut Ctx) {
        let Some((value, file)) = self.suggestions.rows.get(index).cloned() else {
            return;
        };
        let Some(len) = self.token().map(str::len) else {
            return;
        };
        let chat = self.active_chat_mut();
        chat.input.truncate(chat.input.len() - len);
        if file {
            ctx.run("agent.attach_candidate", vec![value]);
        } else {
            chat.input.push_str(&value);
            if value.starts_with('@') {
                chat.input.push(' ');
            }
        }
        chat.cursor = char_len(&chat.input);
        self.suggestions = Default::default();
    }
    pub(super) fn suggestion_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> bool {
        if key.kind == KeyEventKind::Release || !key.modifiers.is_empty() || self.token().is_none()
        {
            return false;
        }
        let n = self.suggestions.rows.len();
        if n == 0 {
            return false;
        }
        match key.code {
            KeyCode::Down => self.suggestions.index = (self.suggestions.index + 1) % n,
            KeyCode::Up => self.suggestions.index = (self.suggestions.index + n - 1) % n,
            KeyCode::Esc => {
                self.suggestions.rows.clear();
                self.suggestions.dismissed = true;
            }
            KeyCode::Enter
                if self.token().is_some_and(|t| {
                    t.len() == 1 || MENTIONS.contains(&t) || COMMANDS.contains(&t)
                }) =>
            {
                return false
            }
            KeyCode::Tab | KeyCode::Enter => {
                if key.kind == KeyEventKind::Press {
                    self.accept_suggestion(self.suggestions.index, ctx)
                }
            }
            _ => return false,
        }
        true
    }
}
