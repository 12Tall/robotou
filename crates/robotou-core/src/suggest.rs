//! A small suggestion list shared by forms. A field owns its text; this owns only candidates,
//! selection, asynchronous path listing, keys, mouse targets and the overlay.

pub mod picker;
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};

use crate::workspace_fs::{FileSystemBackend, RelPath};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Paragraph, Widget};

use crate::cells;
use crate::i18n::tr;

/// Most candidates kept from one folder. The worker may inspect a large folder, but never sends
/// an unbounded result back to the UI.
pub const CANDIDATE_LIMIT: usize = 200;

/// One value a field can take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// What replaces the field's text.
    pub value: String,
    /// What the list shows.
    pub label: String,
    /// A path folder; accepting it immediately lists its contents.
    pub folder: bool,
}

/// What a key or mouse event did to an open list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Ignored,
    Consumed,
    Accept(Candidate),
}

struct Request {
    generation: u64,
    highlight: bool,
    work: Box<dyn FnOnce() -> Listing + Send>,
}

#[derive(Debug, Default)]
struct Listing {
    candidates: Vec<Candidate>,
    whole: bool,
}

#[derive(Debug)]
struct Answer {
    generation: u64,
    candidates: Vec<Candidate>,
    highlight: bool,
    whole: bool,
}

struct Worker {
    newest: Arc<Mutex<Option<Request>>>,
    wake: SyncSender<()>,
    answers: Receiver<Answer>,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker").finish_non_exhaustive()
    }
}

impl Worker {
    fn start() -> Self {
        let newest = Arc::new(Mutex::new(None::<Request>));
        let work = Arc::clone(&newest);
        let (wake, pending) = sync_channel(1);
        let (done, answers) = channel();
        std::thread::spawn(move || {
            while pending.recv().is_ok() {
                let Some(request) = work.lock().unwrap().take() else {
                    continue;
                };
                let listing = (request.work)();
                let answer = Answer {
                    generation: request.generation,
                    candidates: listing.candidates,
                    highlight: request.highlight,
                    whole: listing.whole,
                };
                if done.send(answer).is_err() {
                    break;
                }
            }
        });
        Self {
            newest,
            wake,
            answers,
        }
    }

    fn request(&self, request: Request) {
        *self.newest.lock().unwrap() = Some(request);
        let _ = self.wake.try_send(());
    }
}

#[derive(Debug, Clone, Default)]
struct FileMarks {
    marked: Vec<String>,
    anchor: Option<String>,
    accepted: Vec<Candidate>,
}

/// Filtering, selection and drawing shared by every text field that offers values.
#[derive(Debug, Default)]
pub struct SuggestionList {
    picker: Option<picker::Picker>,
    candidates: Vec<Candidate>,
    selected: Option<usize>,
    moved: bool,
    open: bool,
    whole: bool,
    scroll: usize,
    generation: u64,
    worker: Option<Worker>,
    file_marks: Option<Box<FileMarks>>,
    /// Candidate rows in pane-local coordinates.
    targets: Vec<(Rect, usize)>,
    bar: Option<Box<crate::Scrollbar>>,
    drag: Option<Box<crate::scrollbar::ScrollDrag>>,
}

impl Clone for SuggestionList {
    fn clone(&self) -> Self {
        Self {
            picker: self.picker,
            candidates: self.candidates.clone(),
            selected: self.selected,
            moved: self.moved,
            open: self.open,
            whole: self.whole,
            scroll: self.scroll,
            generation: self.generation,
            worker: None,
            file_marks: self.file_marks.as_ref().map(|marks| {
                Box::new(FileMarks {
                    marked: marks.marked.clone(),
                    anchor: marks.anchor.clone(),
                    accepted: Vec::new(),
                })
            }),
            targets: Vec::new(),
            bar: None,
            drag: None,
        }
    }
}

/// Terminals can report Shift+Tab either as BackTab or as a modified Tab.
/// Normalize before a field or its open suggestions can consume the key.
pub fn form_key(mut key: KeyEvent) -> KeyEvent {
    if key.code == KeyCode::Tab && key.modifiers == KeyModifiers::SHIFT {
        key.code = KeyCode::BackTab;
    }
    key
}

/// The save chord belongs to an active form, never to an unrelated editor.
/// AltGr, modified shortcuts and key repeats must not trigger a submit.
pub fn save_key(key: &KeyEvent) -> bool {
    key.kind == ratatui::crossterm::event::KeyEventKind::Press
        && key.code == KeyCode::Char('s')
        && key.modifiers == KeyModifiers::CONTROL
}

impl SuggestionList {
    /// Open a fixed choice list without sorting/filtering the options. Preview
    /// starts at the stored value. Only acceptance changes the caller's value.
    pub fn choices(&mut self, options: impl IntoIterator<Item = Candidate>, current: usize) {
        self.close();
        self.install(options.into_iter().collect(), false, "", false);
        if self.is_open() {
            self.selected = Some(current.min(self.candidates.len() - 1));
        }
    }

    /// Unlike editable completions, fixed choices own Space and Enter. An
    /// enclosing form can save after first applying a highlighted option.
    pub fn choice_key(&mut self, key: &KeyEvent) -> Action {
        if !self.is_open() {
            return Action::Ignored;
        }
        if save_key(key)
            || (key.modifiers.is_empty() && matches!(key.code, KeyCode::Char(' ') | KeyCode::Enter))
        {
            return self.accept_selected();
        }
        match form_key(*key).code {
            KeyCode::Left | KeyCode::BackTab => self.key(&KeyCode::Up.into()),
            KeyCode::Right => self.key(&KeyCode::Down.into()),
            _ => self.key(key),
        }
    }

    /// Allows file candidates to be marked. Other fields keep the ordinary one-value behavior.
    pub fn allow_file_marks(&mut self) {
        self.file_marks.get_or_insert_default();
    }

    /// How many files are marked, including files hidden by the current filter.
    pub fn marked_len(&self) -> usize {
        self.file_marks
            .as_ref()
            .map_or(0, |marks| marks.marked.len())
    }

    /// Takes the files accepted together by Enter. Empty for ordinary one-value fields.
    pub fn take_accepted_files(&mut self) -> Vec<Candidate> {
        self.file_marks
            .as_mut()
            .map_or_else(Vec::new, |marks| std::mem::take(&mut marks.accepted))
    }

    /// Whether the list is open, including an empty filtered list with hidden marks.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// The visible values, mainly for forms and tests.
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    /// Whether the typed text is already one whole value.
    pub fn is_whole_value(&self) -> bool {
        self.whole
    }

    /// Closes only this list.
    pub fn close(&mut self) {
        self.picker = None;
        self.generation = self.generation.wrapping_add(1);
        self.open = false;
        self.whole = false;
        self.moved = false;
        if let Some(marks) = &mut self.file_marks {
            marks.marked.clear();
            marks.anchor = None;
        }
        self.targets.clear();
        self.bar = None;
        self.drag = None;
    }

    /// Offers fixed values. This is also the entry point Step 2 can use for non-path fields.
    pub fn values(&mut self, typed: &str, values: impl IntoIterator<Item = Candidate>) {
        let typed_lower = typed.to_lowercase();
        let mut candidates: Vec<Candidate> = values
            .into_iter()
            .filter(|c| {
                typed.is_empty()
                    || c.label.to_lowercase().contains(&typed_lower)
                    || c.value.to_lowercase().contains(&typed_lower)
            })
            .collect();
        candidates.sort_by(|a, b| value_order(a, b, &typed_lower));
        candidates.truncate(CANDIDATE_LIMIT);
        self.picker = None;
        self.install(candidates, true, typed, false);
    }

    /// Installs matches already filtered and ranked by their source.
    /// On a background refresh, keep the same value highlighted or clear
    /// the highlight if that choice disappeared. Never silently retarget Tab.
    pub fn ranked_values(&mut self, typed: &str, mut candidates: Vec<Candidate>, refreshing: bool) {
        candidates.truncate(CANDIDATE_LIMIT);
        let moved = self.moved;
        let selection = self
            .selected
            .and_then(|i| self.candidates.get(i))
            .and_then(|c| candidates.iter().position(|item| item.value == c.value));
        self.picker = None;
        self.install(candidates, true, typed, false);
        if refreshing {
            self.selected = selection;
            self.moved = moved && selection.is_some();
        }
    }

    /// Lists a local path on a worker. Relative paths use `cwd`; `~` uses HOME/USERPROFILE.
    pub fn path(&mut self, typed: &str, cwd: &Path, folders_only: bool) {
        self.path_with_highlight(typed, cwd, folders_only, true);
    }

    /// As [`SuggestionList::path`], but with no initial highlight after a folder was accepted.
    pub fn path_after_folder(&mut self, typed: &str, cwd: &Path, folders_only: bool) {
        self.path_with_highlight(typed, cwd, folders_only, false);
    }

    /// Lists a path relative to a workspace through its local or host backend.
    pub fn workspace_path(
        &mut self,
        typed: &str,
        backend: Arc<dyn FileSystemBackend>,
        folders_only: bool,
        after_folder: bool,
    ) {
        let typed = typed.to_string();
        self.request_listing(!after_folder, move || {
            list_workspace_path(&typed, &*backend, folders_only)
        });
        self.picker = Some(picker::Picker {
            remote: true,
            folders_only,
        });
    }

    fn path_with_highlight(
        &mut self,
        typed: &str,
        cwd: &Path,
        folders_only: bool,
        highlight: bool,
    ) {
        let typed = typed.to_string();
        let cwd = cwd.to_path_buf();
        self.request_listing(highlight, move || list_path(&typed, &cwd, folders_only));
        self.picker = Some(picker::Picker {
            remote: false,
            folders_only,
        });
    }

    /// Fetches values on the worker, then applies the same matching and order as fixed values.
    pub fn request_values(
        &mut self,
        typed: &str,
        work: impl FnOnce() -> Vec<Candidate> + Send + 'static,
    ) {
        let typed = typed.to_string();
        self.request_listing(true, move || {
            let typed_lower = typed.to_lowercase();
            let mut candidates: Vec<Candidate> = work()
                .into_iter()
                .filter(|candidate| {
                    typed.is_empty()
                        || candidate.label.to_lowercase().contains(&typed_lower)
                        || candidate.value.to_lowercase().contains(&typed_lower)
                })
                .collect();
            candidates.sort_by(|a, b| value_order(a, b, &typed_lower));
            candidates.truncate(CANDIDATE_LIMIT);
            Listing {
                candidates,
                whole: false,
            }
        });
    }

    /// Starts arbitrary candidate work. One worker per field keeps only its newest queued job.
    pub fn request(
        &mut self,
        highlight: bool,
        work: impl FnOnce() -> Vec<Candidate> + Send + 'static,
    ) {
        self.request_listing(highlight, move || Listing {
            candidates: work(),
            whole: false,
        });
    }

    fn request_listing(
        &mut self,
        highlight: bool,
        work: impl FnOnce() -> Listing + Send + 'static,
    ) {
        self.generation = self.generation.wrapping_add(1);
        self.picker = None;
        self.targets.clear();
        self.bar = None;
        self.drag = None;
        let generation = self.generation;
        let worker = self.worker.get_or_insert_with(Worker::start);
        worker.request(Request {
            generation,
            highlight,
            work: Box::new(work),
        });
        self.candidates.clear();
        self.selected = None;
        self.open = self.marked_len() > 0;
        self.whole = false;
        self.moved = false;
        self.scroll = 0;
    }

    /// Takes a worker answer without waiting. True when the list changed.
    pub fn poll(&mut self, typed: &str) -> bool {
        let Some(worker) = &self.worker else {
            return false;
        };
        loop {
            let answer = match worker.answers.try_recv() {
                Ok(answer) => answer,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return false,
            };
            if answer.generation == self.generation {
                self.install(answer.candidates, answer.highlight, typed, answer.whole);
                return true;
            }
        }
    }

    fn install(&mut self, candidates: Vec<Candidate>, highlight: bool, typed: &str, whole: bool) {
        // A click on the old overlay must never select a newly filtered row.
        self.targets.clear();
        self.bar = None;
        self.drag = None;
        self.whole = whole || candidates.iter().any(|c| c.value == typed);
        self.candidates = candidates;
        self.open = !self.candidates.is_empty() || self.marked_len() > 0;
        self.selected = (!self.candidates.is_empty() && highlight && !self.whole).then_some(0);
        self.moved = false;
        self.scroll = 0;
    }

    /// Opens existing candidates on demand. A caller should also start/restart its candidate
    /// source before this when needed.
    pub fn open(&mut self) {
        self.open = !self.candidates.is_empty();
    }

    /// Handles only list keys. When it returns `Ignored`, the field keeps its old key behavior.
    pub fn key(&mut self, key: &KeyEvent) -> Action {
        if let Some(marks) = &mut self.file_marks {
            marks.accepted.clear();
        }
        let ctrl_space =
            key.code == KeyCode::Char(' ') && key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl_space && (self.file_marks.is_none() || !self.is_open()) {
            self.open();
            return Action::Consumed;
        }
        if !self.is_open() {
            return Action::Ignored;
        }
        match key.code {
            KeyCode::Esc if self.marked_len() > 0 => {
                let marks = self.file_marks.as_mut().expect("marking enabled");
                marks.marked.clear();
                marks.anchor = None;
                return Action::Consumed;
            }
            KeyCode::Enter if self.marked_len() > 0 => return self.accept_marked(),
            KeyCode::Esc => {
                self.close();
                return Action::Consumed;
            }
            _ if self.candidates.is_empty() => return Action::Ignored,
            _ => {}
        }
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Insert | KeyCode::Char(' ')
                if self.file_marks.is_some() && (key.code == KeyCode::Insert || ctrl_space) =>
            {
                if key.kind == ratatui::crossterm::event::KeyEventKind::Press {
                    self.toggle_selected();
                    self.move_selection(1);
                }
                Action::Consumed
            }
            KeyCode::Up => {
                let from = self.selected;
                self.move_selection(-1);
                if self.file_marks.is_some() && shift {
                    self.extend_marks(from);
                }
                Action::Consumed
            }
            KeyCode::Down => {
                let from = self.selected;
                self.move_selection(1);
                if self.file_marks.is_some() && shift {
                    self.extend_marks(from);
                }
                Action::Consumed
            }
            KeyCode::Tab if key.modifiers.is_empty() => self.accept_selected(),
            KeyCode::Enter if self.moved => self.accept_selected(),
            _ => Action::Ignored,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.candidates.len();
        self.selected = Some(match (self.selected, delta.is_negative()) {
            (Some(at), true) => (at + count - 1) % count,
            (Some(at), false) => (at + 1) % count,
            (None, true) => count - 1,
            (None, false) => 0,
        });
        self.moved = true;
    }

    fn selected_file(&self) -> Option<&Candidate> {
        self.selected
            .and_then(|i| self.candidates.get(i))
            .filter(|candidate| !candidate.folder)
    }

    fn toggle_selected(&mut self) {
        let Some(value) = self
            .selected_file()
            .map(|candidate| candidate.value.clone())
        else {
            return;
        };
        let marks = self.file_marks.as_mut().expect("marking enabled");
        if let Some(at) = marks.marked.iter().position(|marked| *marked == value) {
            marks.marked.remove(at);
        } else {
            marks.marked.push(value.clone());
        }
        marks.anchor = Some(value);
    }

    fn extend_marks(&mut self, from: Option<usize>) {
        let Some(to) = self.selected else { return };
        let anchor = self
            .file_marks
            .as_ref()
            .and_then(|marks| marks.anchor.clone());
        let from = anchor
            .as_ref()
            .and_then(|anchor| self.candidates.iter().position(|c| &c.value == anchor))
            .or(from)
            .unwrap_or(to);
        let marks = self.file_marks.as_mut().expect("marking enabled");
        if marks.anchor.is_none() {
            marks.anchor = self
                .candidates
                .get(from)
                .filter(|candidate| !candidate.folder)
                .map(|candidate| candidate.value.clone());
        }
        let (start, end) = if from <= to { (from, to) } else { (to, from) };
        for candidate in &self.candidates[start..=end] {
            if !candidate.folder && !marks.marked.contains(&candidate.value) {
                marks.marked.push(candidate.value.clone());
            }
        }
    }

    fn accept_marked(&mut self) -> Action {
        let mut values = self
            .file_marks
            .as_ref()
            .expect("marking enabled")
            .marked
            .clone();
        if let Some(selected) = self.selected_file() {
            if let Some(at) = values.iter().position(|value| value == &selected.value) {
                values.remove(at);
                values.push(selected.value.clone());
            }
        }
        let candidates = values
            .into_iter()
            .map(|value| {
                self.candidates
                    .iter()
                    .find(|candidate| candidate.value == value)
                    .cloned()
                    .unwrap_or(Candidate {
                        label: value.clone(),
                        value,
                        folder: false,
                    })
            })
            .collect();
        self.close();
        self.file_marks.as_mut().expect("marking enabled").accepted = candidates;
        Action::Consumed
    }

    fn accept_selected(&mut self) -> Action {
        let Some(candidate) = self.selected.and_then(|i| self.candidates.get(i)).cloned() else {
            return Action::Ignored;
        };
        // Descending into another directory must not discard pending attachments.
        if candidate.folder && self.marked_len() > 0 {
            self.targets.clear();
            self.open = false;
        } else {
            self.close();
        }
        Action::Accept(candidate)
    }

    /// Clicks take a row; the wheel scrolls its highlight. Coordinates are pane-local.
    pub fn mouse(&mut self, ev: &MouseEvent) -> Action {
        if !self.is_open() || self.candidates.is_empty() {
            return Action::Ignored;
        }
        if let (Some(drag), Some(bar), MouseEventKind::Drag(MouseButton::Left)) = (
            self.drag.as_deref().copied(),
            self.bar.as_deref().copied(),
            ev.kind,
        ) {
            let region = crate::ScrollbarRegion::new(
                crate::ScrollbarPart::FieldSuggestions,
                self.generation,
                bar,
            );
            match drag.first_at(region, ev.row) {
                Some(first) => self.set_first(first, bar.position.shown),
                None => self.drag = None,
            }
            return Action::Consumed;
        }
        if ev.kind == MouseEventKind::Up(MouseButton::Left) && self.drag.take().is_some() {
            return Action::Consumed;
        }
        match ev.kind {
            MouseEventKind::Down(button)
                if self.bar.as_deref().is_some_and(|bar| {
                    ev.column == bar.track.x && bar.track.contains((ev.column, ev.row).into())
                }) =>
            {
                let bar = *self.bar.as_deref().expect("checked above");
                if button == MouseButton::Left && bar.on_thumb(ev.column, ev.row) {
                    let region = crate::ScrollbarRegion::new(
                        crate::ScrollbarPart::FieldSuggestions,
                        self.generation,
                        bar,
                    );
                    self.drag = crate::scrollbar::ScrollDrag::start(region, ev.row).map(Box::new);
                } else if button == MouseButton::Left {
                    self.set_first(bar.page_at(ev.row), bar.position.shown);
                }
                Action::Consumed
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(&(rect, index)) = self
                    .targets
                    .iter()
                    .find(|(r, _)| r.contains((ev.column, ev.row).into()))
                else {
                    return Action::Ignored;
                };
                let from = self.selected;
                self.selected = Some(index);
                self.moved = true;
                if self.file_marks.is_some()
                    && self.picker.is_some()
                    && !self.candidates[index].folder
                {
                    if ev.modifiers.contains(KeyModifiers::SHIFT) {
                        self.extend_marks(from);
                        return Action::Consumed;
                    }
                    if ev.modifiers.contains(KeyModifiers::CONTROL)
                        || ev.column - rect.x < 4
                        || self.marked_len() > 0
                    {
                        self.toggle_selected();
                        return Action::Consumed;
                    }
                }
                self.accept_selected()
            }
            MouseEventKind::ScrollUp => {
                let at = self.selected.unwrap_or(0).saturating_sub(3);
                self.selected = Some(at);
                self.moved = true;
                Action::Consumed
            }
            MouseEventKind::ScrollDown => {
                let at = self
                    .selected
                    .unwrap_or(0)
                    .saturating_add(3)
                    .min(self.candidates.len() - 1);
                self.selected = Some(at);
                self.moved = true;
                Action::Consumed
            }
            _ => Action::Ignored,
        }
    }

    fn set_first(&mut self, first: usize, shown: usize) {
        self.scroll = first.min(self.candidates.len().saturating_sub(shown));
        if let Some(selected) = self.selected {
            if selected < self.scroll {
                self.selected = Some(self.scroll);
            } else if selected >= self.scroll + shown.max(1) {
                self.selected = Some(
                    (self.scroll + shown.max(1) - 1).min(self.candidates.len().saturating_sub(1)),
                );
            }
        }
        self.moved = true;
    }

    /// Draws over `screen`, below `field` when possible and above it otherwise. Both rectangles
    /// use buffer coordinates; mouse targets are stored relative to `screen`.
    pub fn render(&mut self, screen: Rect, field: Rect, origin: (u16, u16), buf: &mut Buffer) {
        self.targets.clear();
        self.bar = None;
        if !self.is_open() || screen.width == 0 || screen.height < 2 {
            return;
        }
        let wanted_rows = self.candidates.len().min(8) as u16;
        let wanted_rows = if self.picker.is_some() && screen.width >= 72 {
            wanted_rows.max(4 + self.marked_len().min(4) as u16)
        } else {
            wanted_rows
        };
        let below = screen.bottom().saturating_sub(field.bottom());
        let above = field.y.saturating_sub(screen.y);
        let available = below.max(above);
        if available == 0 {
            return;
        }
        // A two-row border alone would make the highlighted value invisible.
        let compact = available <= 2 || screen.width < 4;
        let height = if compact {
            wanted_rows.max(1).min(available)
        } else {
            (wanted_rows + 2).min(available)
        };
        let widest = self
            .candidates
            .iter()
            .map(|c| crate::cells::width(&c.label))
            .max()
            .unwrap_or(1)
            .saturating_add(4) as u16;
        let width = if self.picker.is_some() {
            screen.width.min(94)
        } else {
            widest.max(field.width.min(24)).min(screen.width)
        };
        let current = self
            .selected
            .and_then(|i| self.candidates.get(i))
            .map(|c| (c.value.as_str(), c.folder));
        let x = field
            .x
            .min(screen.right().saturating_sub(width))
            .max(screen.x);
        let y = if below >= height {
            field.bottom()
        } else {
            field.y.saturating_sub(height).max(screen.y)
        };
        let area = Rect::new(x, y, width, height);
        let mut block = Block::bordered().border_style(Style::default().fg(Color::Cyan));
        if let Some(kind) = self.picker {
            block = block.title(format!(" {} ", kind.title()));
            if width < 72 {
                if let Some((path, _)) = current {
                    block = block.title_bottom(Line::styled(
                        picker::abbreviate(path, width.saturating_sub(2) as usize),
                        Style::default().fg(Color::LightCyan),
                    ));
                }
            }
        }
        if self.marked_len() > 0 {
            block = block.title(format!(
                " {} ",
                tr("{n} marked").replace("{n}", &self.marked_len().to_string())
            ));
        }
        Clear.render(area, buf);
        let inner = if compact {
            area
        } else {
            let inner = block.inner(area);
            block.render(area, buf);
            inner
        };
        let inner = if self.picker.is_some() && !compact {
            picker::split(
                buf,
                inner,
                width >= 72,
                current,
                tr("Choose a row"),
                self.file_marks
                    .as_ref()
                    .map_or(&[], |m| m.marked.as_slice()),
            )
        } else {
            inner
        };
        let rows = usize::from(inner.height);
        if self.candidates.is_empty() {
            return;
        }

        if let Some(selected) = self.selected {
            if selected < self.scroll {
                self.scroll = selected;
            } else if selected >= self.scroll + rows {
                self.scroll = selected + 1 - rows;
            }
        }
        self.scroll = self
            .scroll
            .min(self.candidates.len().saturating_sub(rows.max(1)));
        let absolute_bar = crate::Scrollbar::new(
            inner,
            crate::ScrollPosition::new(self.candidates.len(), rows, self.scroll),
        );
        let content = crate::scrollbar::content_area(inner, self.candidates.len() > rows);
        self.bar = absolute_bar.map(|bar| {
            Box::new(crate::Scrollbar {
                track: Rect::new(
                    bar.track.x.saturating_sub(origin.0),
                    bar.track.y.saturating_sub(origin.1),
                    bar.track.width,
                    bar.track.height,
                ),
                thumb: Rect::new(
                    bar.thumb.x.saturating_sub(origin.0),
                    bar.thumb.y.saturating_sub(origin.1),
                    bar.thumb.width,
                    bar.thumb.height,
                ),
                position: bar.position,
            })
        });
        let mut lines = Vec::new();
        for (n, (index, candidate)) in self
            .candidates
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(rows)
            .enumerate()
        {
            let style = if self.selected == Some(index) {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else if candidate.folder {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            let marked = self
                .file_marks
                .as_ref()
                .is_some_and(|marks| marks.marked.contains(&candidate.value));
            if self.picker.is_some() {
                lines.push(picker::row(
                    &candidate.label,
                    candidate.folder,
                    self.selected == Some(index),
                    (self.file_marks.is_some() && !candidate.folder).then_some(marked),
                    usize::from(content.width),
                ));
            } else {
                let mark = if marked { "✓ " } else { "  " };
                lines.push(Line::styled(
                    format!(
                        "{mark}{}",
                        cells::cut(&candidate.label, content.width.saturating_sub(2) as usize)
                    ),
                    style,
                ));
            }
            self.targets.push((
                Rect::new(
                    content.x.saturating_sub(origin.0),
                    content.y.saturating_add(n as u16).saturating_sub(origin.1),
                    content.width,
                    1,
                ),
                index,
            ));
        }
        Paragraph::new(lines).render(content, buf);
        if let Some(bar) = absolute_bar {
            let (track, thumb) = crate::theme::scrollbar_styles(true);
            bar.draw(buf, track, thumb);
        }
    }

    /// Text for a form's hint row while the list is visible.
    pub fn hints(&self) -> Option<String> {
        self.is_open().then(|| {
            if self.file_marks.is_some() {
                tr("↑↓ choose · Insert mark · Enter take · Esc clear/close").to_string()
            } else {
                tr("↑↓ choose · Tab fill in · Enter choose · Esc close").to_string()
            }
        })
    }
}

fn value_order(a: &Candidate, b: &Candidate, typed_lower: &str) -> Ordering {
    let a_start = a.label.to_lowercase().starts_with(typed_lower);
    let b_start = b.label.to_lowercase().starts_with(typed_lower);
    b.folder
        .cmp(&a.folder)
        .then(b_start.cmp(&a_start))
        .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
        .then_with(|| a.label.cmp(&b.label))
}

/// Splits a typed path at its last accepted separator. Kept public for platform-neutral tests.
pub fn split_path<'a>(text: &'a str, separators: &[char]) -> (&'a str, &'a str, char) {
    let split = text
        .char_indices()
        .rev()
        .find(|(_, c)| separators.contains(c))
        .map_or(0, |(at, c)| at + c.len_utf8());
    let separator = text[..split]
        .chars()
        .rev()
        .find(|c| separators.contains(c))
        .unwrap_or(std::path::MAIN_SEPARATOR);
    let (dir, name) = text.split_at(split);
    (dir, name, separator)
}

fn list_path(text: &str, cwd: &Path, folders_only: bool) -> Listing {
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let (dir, typed, separator) = if text == "~" {
        ("~/", "", '/')
    } else {
        split_path(text, separators)
    };
    let Some(folder) = folder_of(dir, cwd, separators) else {
        return Listing::default();
    };
    let whole = text.chars().last().is_some_and(|c| separators.contains(&c))
        && std::fs::metadata(&folder).is_ok_and(|metadata| metadata.is_dir());
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Listing {
            candidates: Vec::new(),
            whole,
        };
    };
    let smart_insensitive = cfg!(windows) || typed.chars().all(|c| !c.is_uppercase());
    let needle = if smart_insensitive {
        typed.to_lowercase()
    } else {
        typed.to_string()
    };
    let mut found = Vec::new();
    for entry in entries.flatten().take(100_000) {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') && !typed.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().map_or_else(
            |_| std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()),
            |kind| {
                kind.is_dir()
                    || kind.is_symlink()
                        && std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())
            },
        );
        if folders_only && !is_dir {
            continue;
        }
        let hay = if smart_insensitive {
            name.to_lowercase()
        } else {
            name.clone()
        };
        if !needle.is_empty() && !hay.contains(&needle) {
            continue;
        }
        let suffix = if is_dir {
            separator.to_string()
        } else {
            String::new()
        };
        found.push(Candidate {
            value: format!("{dir}{name}{suffix}"),
            label: format!("{name}{suffix}"),
            folder: is_dir,
        });
    }
    found.sort_by(|a, b| value_order(a, b, &needle));
    found.truncate(CANDIDATE_LIMIT);
    Listing {
        candidates: found,
        whole,
    }
}

fn list_workspace_path(text: &str, backend: &dyn FileSystemBackend, folders_only: bool) -> Listing {
    let (dir, typed, _) = split_path(text, &['/']);
    let normalized = dir.trim_start_matches("./").trim_end_matches('/');
    let Ok(folder) = RelPath::parse(normalized) else {
        return Listing::default();
    };
    let Ok(entries) = backend.list_dir_all(&folder) else {
        return Listing::default();
    };
    let whole = text.ends_with('/');
    let smart_insensitive = typed.chars().all(|c| !c.is_uppercase());
    let needle = if smart_insensitive {
        typed.to_lowercase()
    } else {
        typed.to_string()
    };
    let mut found = Vec::new();
    for entry in entries.into_iter().take(100_000) {
        if entry.name.starts_with('.') && !typed.starts_with('.') {
            continue;
        }
        if folders_only && !entry.is_dir {
            continue;
        }
        let hay = if smart_insensitive {
            entry.name.to_lowercase()
        } else {
            entry.name.clone()
        };
        if !needle.is_empty() && !hay.contains(&needle) {
            continue;
        }
        let suffix = if entry.is_dir { "/" } else { "" };
        found.push(Candidate {
            value: format!("{dir}{}{suffix}", entry.name),
            label: format!("{}{suffix}", entry.name),
            folder: entry.is_dir,
        });
    }
    found.sort_by(|a, b| value_order(a, b, &needle));
    found.truncate(CANDIDATE_LIMIT);
    Listing {
        candidates: found,
        whole,
    }
}

fn folder_of(dir: &str, cwd: &Path, separators: &[char]) -> Option<PathBuf> {
    if dir.is_empty() {
        return Some(cwd.to_path_buf());
    }
    if let Some(rest) = dir.strip_prefix('~') {
        if !rest.is_empty() && !rest.starts_with(separators) {
            return None;
        }
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
        return Some(PathBuf::from(home).join(rest.trim_start_matches(separators)));
    }
    let path = PathBuf::from(dir);
    Some(if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    fn wait(list: &mut SuggestionList, typed: &str) {
        let start = Instant::now();
        while !list.poll(typed) {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn reverse_tab_never_accepts_an_editable_completion() {
        let mut list = SuggestionList::default();
        let item = Candidate {
            value: "alpha".into(),
            label: "alpha".into(),
            folder: false,
        };
        list.values("a", [item.clone()]);
        for code in [KeyCode::Tab, KeyCode::BackTab] {
            let key = KeyEvent::new(code, KeyModifiers::SHIFT);
            assert_eq!(form_key(key).code, KeyCode::BackTab);
            assert_eq!(list.key(&key), Action::Ignored);
        }
        assert_eq!(list.key(&KeyCode::Tab.into()), Action::Accept(item));
    }

    #[test]
    fn short_overlay_shows_the_highlight_and_rejects_stale_mouse_targets() {
        let mut list = SuggestionList::default();
        let items = ["alpha", "beta"].map(|s| Candidate {
            value: s.into(),
            label: s.into(),
            folder: false,
        });
        list.values("a", items.clone());
        let area = Rect::new(7, 9, 20, 2);
        let mut buf = Buffer::empty(area);
        list.render(area, Rect::new(7, 10, 15, 1), (7, 9), &mut buf);
        let text: String = buf.content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("alpha"), "{text}");
        let mouse = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        list.values("be", items);
        assert_eq!(list.mouse(&mouse), Action::Ignored);
        list.render(area, Rect::new(7, 10, 15, 1), (7, 9), &mut buf);
        assert!(matches!(list.mouse(&mouse),Action::Accept(c) if c.value=="beta"));
    }

    #[test]
    fn attachment_checkboxes_and_folder_navigation_keep_hidden_marks() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("folder")).unwrap();
        std::fs::write(root.path().join("one.txt"), "").unwrap();
        std::fs::write(root.path().join("folder/two.txt"), "").unwrap();
        let mut list = SuggestionList::default();
        list.allow_file_marks();
        list.path("", root.path(), false);
        wait(&mut list, "");
        let area = Rect::new(0, 0, 96, 20);
        let mut buf = Buffer::empty(area);
        list.render(area, Rect::new(0, 1, 30, 1), (0, 0), &mut buf);
        let row = list.targets[1].0;
        let ev = MouseEvent {
            row: row.y,
            column: row.x + 2,
            kind: MouseEventKind::Down(MouseButton::Left),
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(list.mouse(&ev), Action::Consumed);
        assert_eq!(list.marked_len(), 1);
        let folder = list.targets[0].0;
        let Action::Accept(dir) = list.mouse(&MouseEvent {
            row: folder.y,
            ..ev
        }) else {
            panic!()
        };
        list.path_after_folder(&dir.value, root.path(), false);
        wait(&mut list, &dir.value);
        assert_eq!(list.marked_len(), 1);
        list.key(&KeyCode::Down.into());
        list.key(&KeyCode::Insert.into());
        list.key(&KeyCode::Enter.into());
        assert_eq!(list.take_accepted_files().len(), 2);
    }

    #[test]
    fn path_picker_resizes_without_losing_the_candidate_or_accepting_detail_clicks() {
        let dir = tempfile::tempdir().unwrap();
        let name = "实验 data 2026.md";
        std::fs::write(dir.path().join(name), "").unwrap();
        let mut list = SuggestionList::default();
        list.path("实验", dir.path(), false);
        wait(&mut list, "实验");
        for width in [71, 72, 100, 32] {
            let area = Rect::new(2, 3, width, 16);
            let mut buf = Buffer::empty(area);
            list.render(area, Rect::new(4, 4, 20, 1), (2, 3), &mut buf);
            let (rect, i) = list.targets[0];
            assert_eq!(list.selected, Some(i));
            assert_eq!(list.candidates[i].value, name);
            if width >= 72 {
                assert!(rect.width < width / 2);
            } else {
                assert_eq!(rect.width, width - 2);
            }
        }
        let Action::Accept(chosen) = list.key(&KeyCode::Tab.into()) else {
            panic!("Tab must fill");
        };
        assert_eq!(chosen.value, name);
        list.values(
            "",
            [Candidate {
                label: "ordinary".into(),
                value: "value".into(),
                folder: false,
            }],
        );
        assert!(list.picker.is_none());
    }

    #[test]
    fn picker_abbreviates_unicode_without_losing_the_extension() {
        for width in 0..28 {
            let value = picker::abbreviate("资料/设计文件/会议纪要 2026.md", width);
            assert!(cells::width(&value) <= width);
            if width >= 10 {
                assert!(value.ends_with(".md"));
            }
        }
    }

    #[test]
    fn paths_keep_spaces_tildes_hidden_names_case_and_folder_order() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("alpha folder")).unwrap();
        std::fs::create_dir(dir.path().join("betaAlpha")).unwrap();
        std::fs::write(dir.path().join("alpha.txt"), "").unwrap();
        std::fs::write(dir.path().join("Alpha.rs"), "").unwrap();
        std::fs::write(dir.path().join(".alpha"), "").unwrap();
        let mut list = SuggestionList::default();
        list.path("alpha", dir.path(), false);
        wait(&mut list, "alpha");
        let values: Vec<&str> = list.candidates().iter().map(|c| c.value.as_str()).collect();
        assert_eq!(
            values[0],
            format!("alpha folder{}", std::path::MAIN_SEPARATOR)
        );
        assert!(values.contains(&"alpha.txt") && values.contains(&"Alpha.rs"));
        assert!(!values.contains(&".alpha"));
        list.path(".", dir.path(), false);
        wait(&mut list, ".");
        assert!(list.candidates().iter().any(|c| c.value == ".alpha"));
        list.path("Alpha", dir.path(), false);
        wait(&mut list, "Alpha");
        if cfg!(windows) {
            assert!(list.candidates().iter().any(|c| c.value == "alpha.txt"));
        } else {
            assert!(
                list.candidates().iter().all(|c| c.value.contains("Alpha")),
                "uppercase is smart-case on case-sensitive filesystems"
            );
        }

        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        if home.as_ref().is_some_and(|h| Path::new(h).is_dir()) {
            list.path("~/", Path::new("/"), true);
            wait(&mut list, "~/");
            assert!(list.candidates().iter().all(|c| c.value.starts_with("~/")));
        }
    }

    #[test]
    fn windows_separators_and_quotes_are_kept_by_pure_path_parts() {
        assert_eq!(
            split_path(r"C:\\Users\\me\\fi", &['/', '\\']),
            (r"C:\\Users\\me\\", "fi", '\\')
        );
        assert_eq!(
            split_path("C:/Users/me/fi", &['/', '\\']),
            ("C:/Users/me/", "fi", '/')
        );
        assert_eq!(
            split_path("folder with space/file", &['/']),
            ("folder with space/", "file", '/')
        );
        // Quotes belong to command-line parsing, not filesystem path splitting, and stay intact.
        assert_eq!(
            split_path("\"folder with space/fi", &['/']).0,
            "\"folder with space/"
        );
    }

    #[test]
    fn keys_do_not_take_enter_until_the_highlight_was_moved() {
        let mut list = SuggestionList::default();
        list.values(
            "a",
            [Candidate {
                value: "alpha".into(),
                label: "alpha".into(),
                folder: false,
            }],
        );
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Enter)), Action::Ignored);
        assert_eq!(
            list.key(&KeyEvent::from(KeyCode::Insert)),
            Action::Ignored,
            "a field that did not ask for marks is unchanged"
        );
        assert_eq!(list.marked_len(), 0);
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Down)), Action::Consumed);
        assert!(matches!(
            list.key(&KeyEvent::from(KeyCode::Enter)),
            Action::Accept(_)
        ));

        list.values(
            "alpha",
            [Candidate {
                value: "alpha".into(),
                label: "alpha".into(),
                folder: false,
            }],
        );
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Tab)), Action::Ignored);
    }

    #[test]
    fn enter_takes_only_marked_files_when_the_selected_file_is_unmarked() {
        let candidates = |typed: &str| {
            [
                Candidate {
                    value: "folder/".into(),
                    label: "folder/".into(),
                    folder: true,
                },
                Candidate {
                    value: "alpha.txt".into(),
                    label: "alpha.txt".into(),
                    folder: false,
                },
                Candidate {
                    value: "beta.txt".into(),
                    label: "beta.txt".into(),
                    folder: false,
                },
            ]
            .into_iter()
            .filter(|candidate| typed.is_empty() || candidate.label.contains(typed))
            .collect::<Vec<_>>()
        };
        let mut list = SuggestionList::default();
        list.allow_file_marks();
        list.values("", candidates(""));
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Insert)), Action::Consumed);
        assert_eq!(list.marked_len(), 0, "a folder is refused");
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Insert)), Action::Consumed);
        assert_eq!(list.marked_len(), 1);
        list.values("beta", candidates("beta"));
        assert_eq!(list.marked_len(), 1, "a hidden path stays marked");
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Enter)), Action::Consumed);
        let taken = list.take_accepted_files();
        assert_eq!(
            taken
                .iter()
                .map(|candidate| candidate.value.as_str())
                .collect::<Vec<_>>(),
            ["alpha.txt"]
        );
    }

    #[test]
    fn hidden_marks_are_counted_and_enter_still_takes_them_with_no_rows() {
        let mut list = SuggestionList::default();
        list.allow_file_marks();
        list.values(
            "",
            [Candidate {
                value: "alpha.txt".into(),
                label: "alpha.txt".into(),
                folder: false,
            }],
        );
        list.key(&KeyEvent::from(KeyCode::Insert));
        list.values("missing", std::iter::empty());
        assert!(list.is_open());
        let screen = Rect::new(0, 0, 24, 4);
        let mut buf = Buffer::empty(screen);
        list.render(screen, Rect::new(0, 0, 24, 1), (0, 0), &mut buf);
        let mut shown = String::new();
        for y in 0..screen.height {
            for x in 0..screen.width {
                shown.push_str(buf[(x, y)].symbol());
            }
        }
        assert!(shown.contains("1 marked"), "{shown}");
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Enter)), Action::Consumed);
        assert_eq!(list.take_accepted_files()[0].value, "alpha.txt");
    }

    #[test]
    fn esc_clears_hidden_file_marks_before_it_closes_the_empty_list() {
        let mut list = SuggestionList::default();
        list.allow_file_marks();
        list.values(
            "",
            [Candidate {
                value: "alpha.txt".into(),
                label: "alpha.txt".into(),
                folder: false,
            }],
        );
        list.key(&KeyEvent::from(KeyCode::Insert));
        list.values("missing", std::iter::empty());
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Esc)), Action::Consumed);
        assert!(list.is_open());
        assert_eq!(list.marked_len(), 0);
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Esc)), Action::Consumed);
        assert!(!list.is_open());
    }

    #[test]
    fn esc_clears_file_marks_before_it_closes_the_list() {
        let mut list = SuggestionList::default();
        list.allow_file_marks();
        list.values(
            "",
            [Candidate {
                value: "alpha.txt".into(),
                label: "alpha.txt".into(),
                folder: false,
            }],
        );
        list.key(&KeyEvent::from(KeyCode::Insert));
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Esc)), Action::Consumed);
        assert!(list.is_open());
        assert_eq!(list.marked_len(), 0);
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Esc)), Action::Consumed);
        assert!(!list.is_open());
    }

    #[test]
    fn mouse_click_takes_a_row_and_the_wheel_moves_the_highlight() {
        use ratatui::crossterm::event::{MouseButton, MouseEventKind};

        let candidates = ["alpha", "beta", "gamma", "omega"].map(|name| Candidate {
            value: name.into(),
            label: name.into(),
            folder: false,
        });
        let mut list = SuggestionList::default();
        list.values("", candidates);
        let screen = Rect::new(0, 0, 20, 8);
        let mut buf = Buffer::empty(screen);
        list.render(screen, Rect::new(0, 0, 10, 1), (0, 0), &mut buf);
        let mouse = |kind, row| MouseEvent {
            kind,
            column: 2,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            list.mouse(&mouse(MouseEventKind::ScrollDown, 2)),
            Action::Consumed
        );
        assert!(matches!(
            list.mouse(&mouse(MouseEventKind::Down(MouseButton::Left), 2)),
            Action::Accept(Candidate { .. })
        ));
    }

    #[test]
    fn a_folder_acceptance_can_open_its_children_without_a_highlight() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        std::fs::write(dir.path().join("folder/file"), "").unwrap();
        let mut list = SuggestionList::default();
        list.path("fol", dir.path(), false);
        wait(&mut list, "fol");
        list.key(&KeyEvent::from(KeyCode::Down));
        let Action::Accept(folder) = list.key(&KeyEvent::from(KeyCode::Tab)) else {
            panic!()
        };
        list.path_after_folder(&folder.value, dir.path(), false);
        wait(&mut list, &folder.value);
        assert!(list.is_open());
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Tab)), Action::Ignored);
    }

    #[test]
    fn an_existing_folder_typed_with_its_separator_is_a_whole_value() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("folder/child")).unwrap();
        let typed = format!("folder{}", std::path::MAIN_SEPARATOR);
        let mut list = SuggestionList::default();
        list.path(&typed, dir.path(), true);
        wait(&mut list, &typed);
        assert!(list.is_whole_value());
        assert_eq!(list.key(&KeyEvent::from(KeyCode::Tab)), Action::Ignored);
    }

    #[test]
    fn worker_values_use_the_same_prefix_then_contains_order() {
        let mut list = SuggestionList::default();
        list.request_values("am", || {
            ["gamma", "amber", "beta"]
                .into_iter()
                .map(|value| Candidate {
                    value: value.into(),
                    label: value.into(),
                    folder: false,
                })
                .collect()
        });
        wait(&mut list, "am");
        let values: Vec<&str> = list
            .candidates()
            .iter()
            .map(|item| item.value.as_str())
            .collect();
        assert_eq!(values, ["amber", "gamma"]);
    }

    #[test]
    fn a_late_answer_never_replaces_a_newer_one_and_listing_does_not_block_typing() {
        let gate = Arc::new(Barrier::new(2));
        let worker = gate.clone();
        let (entered, started_work) = channel();
        let mut list = SuggestionList::default();
        let started = Instant::now();
        list.request(true, move || {
            let _ = entered.send(());
            worker.wait();
            vec![Candidate {
                value: "old".into(),
                label: "old".into(),
                folder: false,
            }]
        });
        assert!(started.elapsed() < Duration::from_millis(50));
        started_work.recv_timeout(Duration::from_secs(5)).unwrap();
        list.request(true, || {
            vec![Candidate {
                value: "new".into(),
                label: "new".into(),
                folder: false,
            }]
        });
        gate.wait();
        wait(&mut list, "n");
        assert_eq!(list.candidates()[0].value, "new");
    }

    #[test]
    fn closing_a_field_invalidates_its_pending_answer() {
        let gate = Arc::new(Barrier::new(2));
        let worker = gate.clone();
        let mut list = SuggestionList::default();
        list.request(true, move || {
            worker.wait();
            vec![Candidate {
                value: "late".into(),
                label: "late".into(),
                folder: false,
            }]
        });
        list.close();
        gate.wait();
        std::thread::sleep(Duration::from_millis(10));
        assert!(!list.poll("late"));
        assert!(!list.is_open());
    }

    #[cfg(unix)]
    #[test]
    fn folder_completion_follows_directory_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        symlink("real", dir.path().join("link")).unwrap();
        let mut list = SuggestionList::default();
        list.path("li", dir.path(), true);
        wait(&mut list, "li");
        assert!(list
            .candidates()
            .iter()
            .any(|candidate| candidate.value.starts_with("link") && candidate.folder));
    }

    #[test]
    fn workspace_entries_share_hidden_filtering_and_folder_order() {
        use crate::workspace_fs::{DirEntry, FileSystemBackend};
        use std::io;

        struct Files;
        impl FileSystemBackend for Files {
            fn list_dir(&self, _: &RelPath) -> io::Result<Vec<DirEntry>> {
                Ok(vec![
                    DirEntry {
                        name: ".hidden".into(),
                        is_dir: false,
                    },
                    DirEntry {
                        name: "README.md".into(),
                        is_dir: false,
                    },
                    DirEntry {
                        name: "empty".into(),
                        is_dir: true,
                    },
                ])
            }

            fn list_files(&self, _: usize) -> io::Result<Vec<RelPath>> {
                Ok(Vec::new())
            }
        }

        let mut list = SuggestionList::default();
        list.workspace_path("", Arc::new(Files), false, false);
        wait(&mut list, "");
        let values: Vec<&str> = list
            .candidates()
            .iter()
            .map(|candidate| candidate.value.as_str())
            .collect();
        assert_eq!(values, ["empty/", "README.md"]);
        list.workspace_path(".", Arc::new(Files), false, false);
        wait(&mut list, ".");
        assert!(list
            .candidates()
            .iter()
            .any(|candidate| candidate.value == ".hidden"));
    }

    #[test]
    fn drawing_stays_inside_edges_in_a_small_window_with_wide_text() {
        let mut list = SuggestionList::default();
        list.values(
            "",
            [Candidate {
                value: "中文文件".into(),
                label: "中文文件".into(),
                folder: false,
            }],
        );
        let screen = Rect::new(5, 3, 9, 3);
        let mut buf = Buffer::empty(Rect::new(0, 0, 20, 10));
        list.render(
            screen,
            Rect::new(12, 5, 2, 1),
            (screen.x, screen.y),
            &mut buf,
        );
        assert!(list
            .targets
            .iter()
            .all(|(r, _)| r.right() <= screen.width && r.bottom() <= screen.height));
    }
}
