use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use robotou_browser::layout::{Doc, PreparedDoc};
use robotou_core::clipboard::{copied_note, Clipboard};
use robotou_core::t;
use robotou_core::{CommandId, Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind};
use url::Url;

use super::hosts::Source;
use super::tools::{convert, Preview};
use super::Settings;

struct Job {
    rx: Receiver<Result<Preview, String>>,
    done: Receiver<()>,
    cancel: Arc<AtomicBool>,
}

impl Job {
    fn start(source: Source, settings: Settings) -> Self {
        let (tx, rx) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let _ = tx.send(convert(&source, &settings, &stopped));
            let _ = finished.send(());
        });
        Job { rx, done, cancel }
    }

    fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn stop_before(&self, deadline: Instant) {
        self.stop();
        let _ = self
            .done
            .recv_timeout(deadline.saturating_duration_since(Instant::now()));
    }
}

struct LayoutRequest {
    width: u16,
    generation: u64,
    cancel: Arc<AtomicBool>,
}

struct LayoutResult {
    width: u16,
    generation: u64,
    doc: Arc<Doc>,
}

struct LayoutJob {
    tx: Sender<LayoutRequest>,
    rx: Receiver<LayoutResult>,
    stopped: Arc<AtomicBool>,
    cancel: Option<Arc<AtomicBool>>,
    generation: u64,
    pending_width: Option<u16>,
}

impl LayoutJob {
    fn start(preview: Arc<Preview>, path: PathBuf) -> Self {
        Self::start_with(
            move || {
                if preview.html {
                    let base = Url::from_file_path(path)
                        .unwrap_or_else(|_| Url::parse("file:///preview").expect("static URL"));
                    PreparedDoc::html(&preview.text, &base)
                } else {
                    PreparedDoc::text(&preview.text)
                }
            },
            PreparedDoc::layout,
        )
    }

    fn start_with<T: 'static>(
        read: impl FnOnce() -> T + Send + 'static,
        mut build: impl FnMut(&T, u16, &AtomicBool) -> Option<Doc> + Send + 'static,
    ) -> Self {
        let (request_tx, request_rx) = mpsc::channel::<LayoutRequest>();
        let (result_tx, result_rx) = mpsc::channel::<LayoutResult>();
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stopped = Arc::clone(&stopped);
        std::thread::spawn(move || {
            let source = read();
            if worker_stopped.load(Ordering::Relaxed) {
                return;
            }
            while let Ok(mut request) = request_rx.recv() {
                for newer in request_rx.try_iter() {
                    request = newer;
                }
                if worker_stopped.load(Ordering::Relaxed) {
                    return;
                }
                if request.cancel.load(Ordering::Relaxed) {
                    continue;
                }
                if let Some(doc) = build(&source, request.width, &request.cancel) {
                    let _ = result_tx.send(LayoutResult {
                        width: request.width,
                        generation: request.generation,
                        doc: Arc::new(doc),
                    });
                }
            }
        });
        Self {
            tx: request_tx,
            rx: result_rx,
            stopped,
            cancel: None,
            generation: 0,
            pending_width: None,
        }
    }

    fn request(&mut self, width: u16) {
        self.cancel_pending();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        self.pending_width = Some(width);
        let _ = self.tx.send(LayoutRequest {
            width,
            generation: self.generation,
            cancel,
        });
    }

    fn cancel_pending(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.pending_width = None;
    }

    fn stop(&mut self) {
        self.cancel_pending();
        self.stopped.store(true, Ordering::Relaxed);
    }
}

struct FindJob {
    query: String,
    rx: Receiver<Vec<usize>>,
    cancel: Arc<AtomicBool>,
}

impl FindJob {
    fn start(doc: Arc<Doc>, query: String) -> Self {
        let (tx, rx) = mpsc::channel();
        let worker_query = query.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        std::thread::spawn(move || {
            let query = worker_query.to_lowercase();
            let mut matches = Vec::new();
            if !query.is_empty() {
                for (line_no, line) in doc.lines.iter().enumerate() {
                    if worker_cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    if line.text().to_lowercase().contains(&query) {
                        matches.push(line_no);
                    }
                }
            }
            let _ = tx.send(matches);
        });
        Self { query, rx, cancel }
    }

    fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub struct PreviewPane {
    source: Source,
    settings: Settings,
    job: Option<Job>,
    result: Option<Result<Arc<Preview>, String>>,
    layout_job: Option<LayoutJob>,
    find_job: Option<FindJob>,
    doc: Option<Arc<Doc>>,
    content: robotou_core::scrollbar::ScrollContent,
    width: u16,
    requested_width: u16,
    choice_width: u16,
    bar_needed: bool,
    scroll: usize,
    page: usize,
    find: Option<String>,
    editing_find: bool,
    matches: Vec<usize>,
    current_match: usize,
    clipboard: Clipboard,
    original_mtime: Option<SystemTime>,
    changed: bool,
}

impl PreviewPane {
    pub(super) fn new(source: Source, settings: Settings) -> Self {
        let original_mtime = std::fs::metadata(&source.path)
            .and_then(|m| m.modified())
            .ok();
        let job = Some(Job::start(source.clone(), settings.clone()));
        Self {
            source,
            settings,
            job,
            result: None,
            layout_job: None,
            find_job: None,
            doc: None,
            content: robotou_core::scrollbar::ScrollContent::new(),
            width: 0,
            requested_width: 0,
            choice_width: 0,
            bar_needed: false,
            scroll: 0,
            page: 1,
            find: None,
            editing_find: false,
            matches: Vec::new(),
            current_match: 0,
            clipboard: Clipboard::new(),
            original_mtime,
            changed: false,
        }
    }

    fn restart(&mut self) {
        if let Some(job) = &self.job {
            job.stop();
        }
        self.job = Some(Job::start(self.source.clone(), self.settings.clone()));
        self.result = None;
        if let Some(mut job) = self.layout_job.take() {
            job.stop();
        }
        if let Some(job) = self.find_job.take() {
            job.stop();
        }
        self.doc = None;
        self.content.changed();
        self.requested_width = 0;
        self.choice_width = 0;
        self.bar_needed = false;
        self.scroll = 0;
        self.matches.clear();
        self.changed = false;
        self.original_mtime = std::fs::metadata(&self.source.path)
            .and_then(|m| m.modified())
            .ok();
    }

    fn rebuild(&mut self, width: u16) {
        let Some(Ok(preview)) = self.result.as_ref() else {
            return;
        };
        let width = width.max(1);
        if self.layout_job.is_none() && self.doc.is_some() && self.width == width {
            self.requested_width = width;
            return;
        }
        if self.layout_job.is_none() {
            self.layout_job = Some(LayoutJob::start(
                Arc::clone(preview),
                self.source.path.clone(),
            ));
        }
        let job = self.layout_job.as_mut().unwrap();
        if self.requested_width == width
            && (job.pending_width == Some(width)
                || (job.pending_width.is_none() && self.doc.is_some() && self.width == width))
        {
            return;
        }
        self.requested_width = width;
        if self.doc.is_some() && self.width == width {
            job.cancel_pending();
        } else {
            job.request(width);
        }
    }

    fn layout_pending(&self) -> bool {
        self.layout_job
            .as_ref()
            .is_some_and(|job| job.pending_width.is_some())
    }

    fn refresh_matches(&mut self) {
        self.matches.clear();
        self.current_match = 0;
        if let Some(job) = self.find_job.take() {
            job.stop();
        }
        let Some(doc) = self.doc.as_ref().map(Arc::clone) else {
            return;
        };
        let query = self.find.clone().unwrap_or_default();
        self.find_job = Some(FindJob::start(doc, query));
    }

    fn step_match(&mut self, delta: isize) {
        if self.matches.is_empty() {
            return;
        }
        self.current_match =
            (self.current_match as isize + delta).rem_euclid(self.matches.len() as isize) as usize;
        self.scroll = self.matches[self.current_match];
    }

    fn max_scroll(&self) -> usize {
        self.doc
            .as_ref()
            .map_or(0, |doc| doc.lines.len().saturating_sub(self.page))
    }

    fn scroll_by(&mut self, delta: isize) {
        self.scroll = (self.scroll as isize + delta).clamp(0, self.max_scroll() as isize) as usize;
    }

    fn copy(&mut self, ctx: &mut Ctx) {
        let Some(Ok(preview)) = &self.result else {
            return;
        };
        let copied = self.clipboard.set(&preview.text);
        ctx.notify(format!("{}{}", t!("copied preview"), copied_note(copied)));
    }

    fn tool(&self) -> String {
        match &self.result {
            Some(Ok(preview)) => preview.tool.clone(),
            Some(Err(_)) => t!("failed"),
            None => t!("converting…"),
        }
    }

    fn notice_rows(&self, preview: &Preview) -> usize {
        usize::from(self.source.unsaved)
            + usize::from(preview.converted_here)
            + usize::from(preview.truncated)
            + usize::from(self.changed)
    }
}

impl Drop for PreviewPane {
    fn drop(&mut self) {
        if let Some(job) = &self.job {
            job.stop();
        }
        if let Some(job) = &mut self.layout_job {
            job.stop();
        }
        if let Some(job) = &self.find_job {
            job.stop();
        }
    }
}

impl Pane for PreviewPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Preview
    }

    fn title(&self) -> String {
        let name = self
            .source
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        format!("{name} · {}", self.tool())
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part == robotou_core::ScrollbarPart::Preview {
            self.scroll = first.min(self.max_scroll());
        }
    }

    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        let shown = usize::from(area.height)
            .saturating_sub(
                self.result
                    .as_ref()
                    .and_then(|result| result.as_ref().ok())
                    .map_or(0, |preview| self.notice_rows(preview)),
            )
            .saturating_sub(usize::from(self.editing_find));
        if self.choice_width != area.width && !self.layout_pending() {
            self.choice_width = area.width;
        }
        if self.width == area.width && !self.layout_pending() {
            self.bar_needed = self.doc.as_ref().is_some_and(|doc| doc.lines.len() > shown);
        }
        let content = robotou_core::scrollbar::content_area(area, self.bar_needed);
        self.rebuild(content.width);
        let Some(result) = &self.result else {
            buf.set_string(
                content.x,
                area.y,
                t!("Converting preview… Esc stops"),
                Style::default(),
            );
            return;
        };
        let Ok(preview) = result else {
            let message = result.as_ref().err().cloned().unwrap_or_default();
            buf.set_stringn(
                content.x,
                area.y,
                message,
                usize::from(content.width),
                Style::default().fg(Color::Red),
            );
            return;
        };
        let notices = self.notice_rows(preview).min(usize::from(area.height));
        self.page = usize::from(area.height)
            .saturating_sub(notices)
            .saturating_sub(usize::from(self.editing_find))
            .max(1);
        self.scroll = self.scroll.min(self.max_scroll());
        let mut row = 0u16;
        if self.source.unsaved && row < area.height {
            buf.set_stringn(
                content.x,
                area.y + row,
                t!("This preview is the file on disk; unsaved editor changes are not included."),
                usize::from(content.width),
                Style::default().fg(Color::Yellow),
            );
            row += 1;
        }
        if preview.converted_here && row < area.height {
            buf.set_stringn(
                content.x,
                area.y + row,
                t!("Converted on this machine from a fetched copy."),
                usize::from(content.width),
                Style::default().fg(Color::DarkGray),
            );
            row += 1;
        }
        if preview.truncated && row < area.height {
            buf.set_stringn(
                content.x,
                area.y + row,
                t!("Output stopped at the 8 MiB text limit."),
                usize::from(content.width),
                Style::default().fg(Color::Yellow),
            );
            row += 1;
        }
        if self.changed && row < area.height {
            buf.set_stringn(
                content.x,
                area.y + row,
                t!("The file changed since this preview was made; press F5 to convert again."),
                usize::from(content.width),
                Style::default().fg(Color::Yellow),
            );
            row += 1;
        }
        let Some(doc) = &self.doc else {
            if row < area.height {
                buf.set_string(
                    content.x,
                    area.y + row,
                    t!("Laying out preview…"),
                    Style::default(),
                );
            }
            return;
        };
        let height = area
            .height
            .saturating_sub(row + u16::from(self.editing_find));
        for (screen_row, line_no) in (self.scroll..).take(usize::from(height)).enumerate() {
            let Some(line) = doc.lines.get(line_no) else {
                break;
            };
            let marked = self.matches.contains(&line_no);
            let current = self.matches.get(self.current_match) == Some(&line_no);
            let mark = if current {
                Style::default().fg(Color::Black).bg(Color::Yellow)
            } else if marked {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            };
            let mut x = content.x;
            for (text, style, _) in &line.spans {
                let (next, _) = buf.set_stringn(
                    x,
                    area.y + row + screen_row as u16,
                    text,
                    usize::from(content.x + content.width - x),
                    style.patch(mark),
                );
                x = next;
                if x >= content.x + content.width {
                    break;
                }
            }
        }
        if self.editing_find && area.height > 0 {
            let text = format!("/{}", self.find.as_deref().unwrap_or_default());
            buf.set_stringn(
                content.x,
                area.y + area.height - 1,
                text,
                usize::from(content.width),
                Style::default().fg(Color::Black).bg(Color::White),
            );
        }
        let bar_area = Rect::new(area.x, area.y + row, area.width, height);
        if let Some(region) = robotou_core::scrollbar::draw(
            bar_area,
            robotou_core::ScrollPosition::new(doc.lines.len(), height as usize, self.scroll),
            robotou_core::ScrollbarPart::Preview,
            self.content.get(),
            focused,
            buf,
        ) {
            scrollbars.push(region);
        }
    }
    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if self.editing_find {
            match key.code {
                KeyCode::Esc => {
                    self.editing_find = false;
                    self.find = None;
                    self.refresh_matches();
                }
                KeyCode::Enter => self.editing_find = false,
                KeyCode::Backspace => {
                    self.find.get_or_insert_default().pop();
                    self.refresh_matches();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.find.get_or_insert_default().push(c);
                    self.refresh_matches();
                }
                _ => {}
            }
            return Handled::Yes;
        }
        let page = self.page.saturating_sub(1).max(1) as isize;
        match key.code {
            KeyCode::Esc if self.job.is_some() => {
                if let Some(job) = &self.job {
                    job.stop();
                }
            }
            KeyCode::Up => self.scroll_by(-1),
            KeyCode::Down => self.scroll_by(1),
            KeyCode::PageUp => self.scroll_by(-page),
            KeyCode::PageDown => self.scroll_by(page),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = self.max_scroll(),
            _ if robotou_core::keymap::control(&key, 'f') => {
                self.find = Some(String::new());
                self.editing_find = true;
                self.refresh_matches();
            }
            KeyCode::F(3) if key.modifiers.is_empty() => self.step_match(1),
            KeyCode::F(3) if key.modifiers == KeyModifiers::SHIFT => self.step_match(-1),
            _ if robotou_core::keymap::control(&key, 'c') => self.copy(ctx),
            KeyCode::F(5) => self.restart(),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn handle_mouse(&mut self, ev: MouseEvent, _ctx: &mut Ctx) -> Handled {
        match ev.kind {
            MouseEventKind::ScrollUp => self.scroll_by(-3),
            MouseEventKind::ScrollDown => self.scroll_by(3),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        if let PaneEvent::FilesChanged(path) = ev {
            self.changed |= path.as_ref().is_none_or(|path| {
                path == &self.source.path || robotou_core::same_file(path, &self.source.path)
            });
        }
    }

    fn tick(&mut self) -> bool {
        let mut changed = false;
        if let Some(job) = &self.job {
            match job.rx.try_recv() {
                Ok(result) => {
                    self.result = Some(result.map(Arc::new));
                    self.job = None;
                    if let Some(mut job) = self.layout_job.take() {
                        job.stop();
                    }
                    if let Some(job) = self.find_job.take() {
                        job.stop();
                    }
                    self.doc = None;
                    self.requested_width = 0;
                    self.content.changed();
                    changed = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.result = Some(Err(t!("preview stopped")));
                    self.job = None;
                    changed = true;
                }
                Err(TryRecvError::Empty) => changed = true,
            }
        }
        if let Some(job) = &mut self.layout_job {
            match job.rx.try_recv() {
                Ok(result) => {
                    if result.generation == job.generation && result.width == self.requested_width {
                        self.width = result.width;
                        self.doc = Some(result.doc);
                        self.content.changed();
                        job.cancel = None;
                        job.pending_width = None;
                        self.refresh_matches();
                    }
                    changed = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.layout_job = None;
                    changed = true;
                }
                Err(TryRecvError::Empty) => changed |= job.pending_width.is_some(),
            }
        }
        if let Some(job) = &self.find_job {
            match job.rx.try_recv() {
                Ok(matches) => {
                    if self.find.as_deref().unwrap_or_default() == job.query {
                        self.matches = matches;
                        self.current_match = 0;
                        if let Some(&line) = self.matches.first() {
                            self.scroll = line;
                        }
                    }
                    self.find_job = None;
                    changed = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.find_job = None;
                    changed = true;
                }
                Err(TryRecvError::Empty) => changed = true,
            }
        }
        if !self.source.remote && !self.changed && self.original_mtime.is_some() {
            let now = std::fs::metadata(&self.source.path)
                .and_then(|m| m.modified())
                .ok();
            self.changed = now.is_some() && now != self.original_mtime;
            changed |= self.changed;
        }
        changed
    }

    fn wants_esc(&self) -> bool {
        self.job.is_some() || self.editing_find
    }

    fn esc_hint(&self) -> String {
        if self.job.is_some() {
            t!("stops preview")
        } else {
            t!("closes find")
        }
    }

    fn status(&self) -> Option<String> {
        if let Some(find) = &self.find {
            let shown = if self.matches.is_empty() {
                0
            } else {
                self.current_match + 1
            };
            return Some(t!(
                "find: {query}  {shown}/{total}",
                query = find,
                shown,
                total = self.matches.len()
            ));
        }
        Some(t!(
            "read only · Ctrl+F find · Ctrl+C copy · F5 convert again"
        ))
    }

    fn menu(&self) -> Vec<MenuItem> {
        [
            ("f", t!("find"), "preview.find"),
            ("y", t!("copy"), "preview.copy"),
            ("r", t!("convert again"), "preview.reload"),
        ]
        .into_iter()
        .map(|(key, label, command)| MenuItem {
            key: key.into(),
            label,
            command: CommandId::from(command),
        })
        .collect()
    }

    fn hints(&self) -> Vec<(String, String)> {
        [
            ("Ctrl+F", t!("find")),
            ("Ctrl+C", t!("copy")),
            ("F5", t!("again")),
        ]
        .into_iter()
        .map(|(key, label)| (key.into(), label))
        .collect()
    }

    fn run_command(&mut self, id: &str, _args: &[String], ctx: &mut Ctx) -> bool {
        match id {
            "preview.find" => {
                self.find = Some(String::new());
                self.editing_find = true;
                self.refresh_matches();
            }
            "preview.copy" => self.copy(ctx),
            "preview.reload" => self.restart(),
            _ => return false,
        }
        true
    }

    fn open_file_paths(&self) -> Vec<PathBuf> {
        vec![self.source.path.clone()]
    }

    fn active_file_operations(&self) -> Vec<PathBuf> {
        self.job
            .as_ref()
            .map(|_| vec![self.source.path.clone()])
            .unwrap_or_default()
    }

    fn prepare_close(&mut self) {
        if let Some(job) = self.job.take() {
            job.stop();
            self.result = Some(Err(t!("preview stopped")));
        }
    }

    fn prepare_close_before(&mut self, deadline: Instant) {
        if let Some(job) = self.job.take() {
            job.stop_before(deadline);
            self.result = Some(Err(t!("preview stopped")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::tools::direct_spawner;
    use robotou_browser::layout::DocLine;
    use robotou_lsp::process::{Process, Started};
    use std::fs;
    use std::io;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    fn finished_pane(text: &str, converted_here: bool) -> PreviewPane {
        let path = crate::test_temp::dir("preview").join("lines.txt");
        fs::write(&path, text).unwrap();
        let source = Source::local(path, direct_spawner(None));
        let mut pane = PreviewPane::new(source, Settings::default());
        pane.job = None;
        pane.result = Some(Ok(Arc::new(Preview {
            text: text.into(),
            tool: "test".into(),
            html: false,
            converted_here,
            truncated: false,
        })));
        pane.doc = Some(Arc::new(robotou_browser::layout::layout_text(text, 80)));
        pane.width = 80;
        pane
    }

    #[test]
    fn old_layouts_stop_and_the_last_width_wins() {
        let completed = Arc::new(AtomicUsize::new(0));
        let completed_count = Arc::clone(&completed);
        let mut job = LayoutJob::start_with(
            || (),
            move |_, width, cancel| {
                for _ in 0..50 {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                completed_count.fetch_add(1, Ordering::Relaxed);
                Some(Doc {
                    title: width.to_string(),
                    ..Doc::default()
                })
            },
        );
        for width in 20..60 {
            job.request(width);
            std::thread::sleep(Duration::from_millis(1));
        }

        let result = job.rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(result.width, 59);
        assert_eq!(result.doc.title, "59");
        assert!(completed.load(Ordering::Relaxed) <= 2);
    }

    #[test]
    fn ten_widths_during_an_eight_mib_read_run_one_layout() {
        let reads = Arc::new(AtomicUsize::new(0));
        let layouts = Arc::new(AtomicUsize::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let (reading, reading_started) = mpsc::channel();
        let (release, wait_for_release) = mpsc::channel();
        let html = format!("<p>{}</p>", "x".repeat(8 * 1024 * 1024));
        let read_count = Arc::clone(&reads);
        let layout_count = Arc::clone(&layouts);
        let completed_count = Arc::clone(&completed);
        let mut job = LayoutJob::start_with(
            move || {
                read_count.fetch_add(1, Ordering::Relaxed);
                reading.send(()).unwrap();
                wait_for_release.recv().unwrap();
                PreparedDoc::html(&html, &Url::parse("file:///preview").unwrap())
            },
            move |source, width, cancel| {
                layout_count.fetch_add(1, Ordering::Relaxed);
                let doc = source.layout(width, cancel);
                if doc.is_some() {
                    completed_count.fetch_add(1, Ordering::Relaxed);
                }
                doc
            },
        );
        reading_started
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        for width in 20..30 {
            job.request(width);
        }
        release.send(()).unwrap();

        let result = job.rx.recv_timeout(Duration::from_secs(15)).unwrap();
        assert_eq!(result.width, 29);
        assert_eq!(result.generation, job.generation);
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        assert_eq!(layouts.load(Ordering::Relaxed), 1);
        assert_eq!(completed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_stale_layout_result_is_dropped() {
        let mut pane = finished_pane("new text\n", false);
        let (started, wait_until_started) = mpsc::channel();
        let (release, wait_for_release) = mpsc::channel();
        let (finished, wait_until_finished) = mpsc::channel();
        pane.layout_job = Some(LayoutJob::start_with(
            || (),
            move |_, width, _| {
                started.send(()).unwrap();
                wait_for_release.recv().unwrap();
                finished.send(()).unwrap();
                Some(Doc {
                    title: width.to_string(),
                    ..Doc::default()
                })
            },
        ));

        pane.rebuild(40);
        wait_until_started
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        pane.rebuild(80);
        release.send(()).unwrap();
        wait_until_finished
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        while !pane.tick() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }

        assert_eq!(pane.requested_width, 80);
        assert_eq!(pane.width, 80);
        assert_ne!(pane.doc.as_ref().unwrap().title, "40");
        assert!(!pane.layout_pending());
    }

    #[test]
    fn find_keeps_small_document_results() {
        let mut pane = finished_pane("Alpha\nbeta\nalpha beta\n", false);
        pane.find = Some("ALPHA".into());
        pane.refresh_matches();
        let until = Instant::now() + Duration::from_secs(1);
        while pane.find_job.is_some() && Instant::now() < until {
            pane.tick();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(pane.matches, vec![0, 2]);
        assert_eq!(pane.scroll, 0);
    }

    #[test]
    fn an_eight_mib_find_does_not_hold_up_a_frame() {
        let mut pane = finished_pane("preview\n", false);
        let line = "x".repeat(80);
        let lines = (0..(8 * 1024 * 1024 / line.len()))
            .map(|_| DocLine {
                spans: vec![(line.clone(), Style::default(), None)],
            })
            .collect();
        pane.doc = Some(Arc::new(Doc {
            lines,
            ..Doc::default()
        }));
        pane.bar_needed = true;
        pane.find = Some("not present".into());

        let start = Instant::now();
        pane.refresh_matches();
        let find_start = start.elapsed();
        let area = Rect::new(0, 0, 81, 20);
        let mut buf = Buffer::empty(area);
        let start = Instant::now();
        pane.render(area, &mut buf, true, &mut Vec::new());
        let frame = start.elapsed();
        eprintln!("8 MiB find start {find_start:?}, frame {frame:?}");

        assert!(find_start < Duration::from_millis(50), "{find_start:?}");
        assert!(frame < Duration::from_millis(50), "{frame:?}");
    }

    #[test]
    fn preview_keeps_its_bar_while_narrow_layout_is_pending() {
        let text = (0..100).map(|n| format!("line {n}\n")).collect::<String>();
        let mut pane = finished_pane(&text, false);
        let area = Rect::new(0, 0, 80, 10);
        let mut buf = Buffer::empty(area);
        let mut bars = Vec::new();
        pane.render(area, &mut buf, true, &mut bars);
        assert_eq!(bars[0].bar.track.x, 79);

        let (release, wait_for_release) = mpsc::channel();
        pane.layout_job = Some(LayoutJob::start_with(
            move || {
                let _ = wait_for_release.recv();
            },
            |_, _, _| Some(Doc::default()),
        ));
        pane.layout_job.as_mut().unwrap().request(79);
        pane.requested_width = 79;
        for _ in 0..2 {
            bars.clear();
            pane.render(area, &mut buf, true, &mut bars);
            assert_eq!(bars[0].bar.track.x, 79);
            assert!(pane.doc.is_some());
        }
        release.send(()).unwrap();
    }

    #[test]
    fn disabled_bars_do_not_narrow_a_pending_preview_layout() {
        let text = format!("{}Z\n", "a".repeat(79)).repeat(100);
        let mut pane = finished_pane(&text, false);
        pane.bar_needed = true;
        let (release, wait_for_release) = mpsc::channel();
        pane.layout_job = Some(LayoutJob::start_with(
            move || {
                let _ = wait_for_release.recv();
            },
            |_, _, _| Some(Doc::default()),
        ));
        pane.layout_job.as_mut().unwrap().request(79);
        pane.requested_width = 79;
        let area = Rect::new(0, 0, 80, 10);
        let mut buf = Buffer::empty(area);
        robotou_core::scrollbar::set_enabled(false);
        pane.render(area, &mut buf, true, &mut Vec::new());
        robotou_core::scrollbar::set_enabled(true);
        assert_eq!(pane.width, 80);
        assert_eq!(buf[(79, 0)].symbol(), "Z");
        release.send(()).unwrap();
    }

    #[test]
    fn notices_are_excluded_from_the_scroll_viewport() {
        let text = (1..=10).map(|n| format!("line {n}\n")).collect::<String>();
        let mut pane = finished_pane(&text, true);
        let area = Rect::new(0, 0, 80, 5);
        let mut buf = Buffer::empty(area);
        pane.render(area, &mut buf, true, &mut Vec::new());
        pane.handle_key(
            KeyEvent::new(KeyCode::End, KeyModifiers::NONE),
            &mut Ctx::new(),
        );
        pane.render(area, &mut buf, true, &mut Vec::new());
        let shown = (0..5)
            .map(|row| {
                (0..80)
                    .map(|col| buf[(col, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(shown.contains("line 10"), "{shown}");
    }

    #[test]
    fn a_workspace_watch_marks_a_remote_preview_changed() {
        let mut pane = finished_pane("one\n", false);
        pane.source.remote = true;
        pane.handle_event(
            &PaneEvent::FilesChanged(Some(pane.source.path.clone())),
            &mut Ctx::new(),
        );
        assert!(pane.changed);
    }

    #[test]
    fn an_unrelated_change_does_not_clear_a_remote_preview_warning() {
        let mut pane = finished_pane("one\n", false);
        pane.source.remote = true;
        pane.handle_event(
            &PaneEvent::FilesChanged(Some(pane.source.path.clone())),
            &mut Ctx::new(),
        );
        pane.handle_event(
            &PaneEvent::FilesChanged(Some(PathBuf::from("another-file.txt"))),
            &mut Ctx::new(),
        );
        assert!(pane.changed);
    }

    #[test]
    fn an_abandoned_close_shows_that_the_preview_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.txt");
        fs::write(&path, "text\n").unwrap();
        let mut pane = PreviewPane::new(
            Source::local(path, direct_spawner(None)),
            Settings::default(),
        );

        pane.prepare_close();

        assert!(pane.job.is_none());
        assert_eq!(pane.result, Some(Err(t!("preview stopped"))));
        assert!(!pane.wants_esc());
    }

    #[test]
    fn closing_a_preview_stops_a_process_whose_start_was_blocked() {
        struct FlagProcess(Arc<AtomicBool>);
        impl Process for FlagProcess {
            fn ended(&mut self) -> io::Result<bool> {
                Ok(false)
            }
            fn kill(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.pdf");
        fs::write(&path, b"%PDF-1.4\n").unwrap();
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (entered, started) = mpsc::channel();
        let killed = Arc::new(AtomicBool::new(false));
        let spawn_gate = Arc::clone(&gate);
        let was_killed = Arc::clone(&killed);
        let spawn = Arc::new(move |_: &[String], _: &std::path::Path| {
            entered.send(()).unwrap();
            let (lock, ready) = &*spawn_gate;
            let mut release = lock.lock().unwrap();
            while !*release {
                release = ready.wait(release).unwrap();
            }
            Ok(Started {
                stdout: Box::new(io::Cursor::new(Vec::new())),
                stdin: Box::new(io::sink()),
                stderr: None,
                process: Box::new(FlagProcess(Arc::clone(&was_killed))),
            })
        });
        let mut pane = PreviewPane::new(Source::local(path, spawn), Settings::default());
        started.recv_timeout(Duration::from_secs(1)).unwrap();
        pane.prepare_close_before(Instant::now() + Duration::from_secs(1));
        let (lock, ready) = &*gate;
        *lock.lock().unwrap() = true;
        ready.notify_all();
        let until = Instant::now() + Duration::from_secs(1);
        while !killed.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(killed.load(Ordering::SeqCst));
    }

    #[cfg(unix)]
    #[test]
    fn closing_a_preview_stops_its_process_tree() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let started = dir.path().join("started");
        let child = dir.path().join("child");
        let tool = dir.path().join("pdftotext");
        fs::write(
            &tool,
            format!(
                "#!/bin/sh\nprintf started > '{}'; (/bin/sleep 1; printf child > '{}') & wait\n",
                started.display(),
                child.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("x.pdf");
        fs::write(&path, b"%PDF-1.4\n").unwrap();
        let mut pane = PreviewPane::new(
            Source::local(
                path,
                direct_spawner(Some(dir.path().as_os_str().to_os_string())),
            ),
            Settings::default(),
        );
        let until = Instant::now() + Duration::from_secs(2);
        while !started.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started.exists());
        pane.prepare_close_before(Instant::now() + Duration::from_secs(2));
        drop(pane);
        std::thread::sleep(Duration::from_millis(1200));
        assert!(!child.exists(), "the converter's child was left running");
    }
}
