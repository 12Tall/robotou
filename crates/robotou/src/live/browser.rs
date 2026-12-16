//! Confined project-file chooser for a hosted collaboration session.

use std::sync::{mpsc, Arc};

use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use robotou_core::t;
use robotou_remote::HostLink;
use robotou_server::proto::{ScopedFileKind, ScopedListItem};

const LIST_CAP: usize = 512;
const WIDTH: u16 = 72;
const HEIGHT: u16 = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    name: String,
    directory: bool,
}

struct Request {
    generation: u64,
    dir: String,
}

struct Reply {
    generation: u64,
    result: Result<Listing, String>,
}

struct Listing {
    entries: Vec<Entry>,
    complete: bool,
    issues: usize,
}

pub(super) struct Browser {
    requests: mpsc::Sender<Request>,
    replies: mpsc::Receiver<Reply>,
    active: bool,
    list_visible: bool,
    pending: bool,
    generation: u64,
    dir: String,
    entries: Vec<Entry>,
    filter: String,
    selected: usize,
    status: Option<String>,
}

impl Browser {
    pub(super) fn new(link: Arc<HostLink>, root: String) -> Self {
        let (request_tx, request_rx) = mpsc::channel::<Request>();
        let (reply_tx, reply_rx) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(request) = request_rx.recv() {
                let result = link
                    .with(|client| client.scoped_list(&root, &request.dir, LIST_CAP))
                    .map(listing)
                    .map_err(|error| error.to_string());
                if reply_tx
                    .send(Reply {
                        generation: request.generation,
                        result,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            requests: request_tx,
            replies: reply_rx,
            active: false,
            list_visible: false,
            pending: false,
            generation: 0,
            dir: String::new(),
            entries: Vec::new(),
            filter: String::new(),
            selected: 0,
            status: None,
        }
    }

    pub(super) fn open(&mut self, current_file: &str) {
        self.active = true;
        self.list_visible = false;
        self.generation = self.generation.wrapping_add(1);
        self.dir = parent_of(current_file).unwrap_or_default();
        self.entries.clear();
        self.filter.clear();
        self.selected = 0;
        self.status = None;
        self.request_if_idle();
    }

    pub(super) fn close(&mut self) {
        self.active = false;
    }

    pub(super) fn active(&self) -> bool {
        self.active
    }

    /// Collects the worker answer without ever waiting for it.
    pub(super) fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(reply) = self.replies.try_recv() {
            self.pending = false;
            changed = true;
            if self.active && reply.generation == self.generation {
                match reply.result {
                    Ok(listing) => {
                        self.entries = listing.entries;
                        self.selected = 0;
                        self.status = match (listing.complete, listing.issues) {
                            (true, 0) => None,
                            (false, 0) => Some(t!("Listing incomplete")),
                            (true, _) => Some(t!("Some entries could not be shown")),
                            (false, _) => Some(format!(
                                "{} · {}",
                                t!("Listing incomplete"),
                                t!("Some entries could not be shown")
                            )),
                        };
                    }
                    Err(error) => {
                        self.entries.clear();
                        self.selected = 0;
                        self.status = Some(error);
                    }
                }
            } else {
                // A close, reopen or navigation superseded this sole outstanding request.
                self.request_if_idle();
            }
        }
        changed
    }

    pub(super) fn handle(&mut self, event: Event) -> Option<String> {
        if !self.active {
            return None;
        }
        let Event::Key(key) = event else {
            return None;
        };
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.code == KeyCode::Esc {
            self.active = false;
            return None;
        }

        let visible = self.visible();
        match key.code {
            KeyCode::Up => {
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Down => {
                if self.selected + 1 < visible.len() {
                    self.selected += 1;
                }
            }
            KeyCode::Backspace => {
                if self.filter.pop().is_none() {
                    self.go_up();
                }
                self.selected = 0;
            }
            KeyCode::Enter
                if self.list_visible && !self.pending && key.kind == KeyEventKind::Press =>
            {
                let entry = visible
                    .get(self.selected)
                    .map(|index| self.entries[*index].clone());
                if let Some(entry) = entry {
                    let path = join(&self.dir, &entry.name);
                    if entry.directory {
                        self.navigate(path);
                    } else {
                        self.active = false;
                        return Some(path);
                    }
                }
            }
            KeyCode::Char(character)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && self.filter.len() < 512
                    && !character.is_control() =>
            {
                self.filter.push(character);
                self.selected = 0;
            }
            _ => {}
        }
        None
    }

    pub(super) fn render(&mut self, frame: &mut ratatui::Frame) {
        self.list_visible = false;
        if !self.active {
            return;
        }
        let area = overlay(frame.area());
        if area.is_empty() {
            return;
        }
        frame.render_widget(Clear, area);
        if area.width < 12 || area.height < 7 {
            frame.render_widget(Paragraph::new(t!("Esc: cancel")), area);
            return;
        }

        let block = Block::bordered()
            .border_style(Style::default().fg(Color::Cyan))
            .title(Span::styled(
                format!(" {} ", t!("Open project file")),
                Style::default().add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.is_empty() {
            return;
        }

        let mut lines = Vec::new();
        lines.push(Line::from(format!("/{}", self.dir)));
        lines.push(Line::from(t!("Filter: {filter}", filter = self.filter)));
        lines.push(Line::from(if self.pending {
            t!("Loading…")
        } else if let Some(status) = &self.status {
            status.clone()
        } else {
            String::new()
        }));

        let visible = self.visible();
        let list_rows = inner.height.saturating_sub(4) as usize;
        if list_rows > 0 {
            self.list_visible = !self.pending;
            if visible.is_empty() && !self.pending {
                lines.push(Line::from(t!("No matching files")));
            } else {
                let start = self
                    .selected
                    .saturating_sub(list_rows.saturating_sub(1))
                    .min(visible.len().saturating_sub(list_rows));
                for (position, index) in visible.iter().enumerate().skip(start).take(list_rows) {
                    let entry = &self.entries[*index];
                    let marker = if entry.directory { "▸ " } else { "  " };
                    let style = if position == self.selected {
                        Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    lines.push(Line::from(Span::styled(
                        format!(
                            "{marker}{}",
                            super::peer::compact_title(
                                &entry.name,
                                inner.width.saturating_sub(2) as usize
                            )
                        ),
                        style,
                    )));
                }
            }
        }
        while lines.len() < inner.height.saturating_sub(1) as usize {
            lines.push(Line::default());
        }
        lines.push(Line::from(t!(
            "↑/↓ select · Enter open · Backspace up · Esc cancel"
        )));
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn visible(&self) -> Vec<usize> {
        let needle = self.filter.to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                (needle.is_empty() || entry.name.to_lowercase().contains(&needle)).then_some(index)
            })
            .collect()
    }

    fn go_up(&mut self) {
        if self.dir.is_empty() {
            self.filter.clear();
            self.selected = 0;
            return;
        }
        self.navigate(
            self.dir
                .rsplit_once('/')
                .map_or_else(String::new, |(parent, _)| parent.to_string()),
        );
    }

    fn navigate(&mut self, dir: String) {
        self.generation = self.generation.wrapping_add(1);
        self.dir = dir;
        self.entries.clear();
        self.filter.clear();
        self.selected = 0;
        self.status = None;
        self.request_if_idle();
    }

    fn request_if_idle(&mut self) {
        if !self.active || self.pending {
            return;
        }
        self.pending = self
            .requests
            .send(Request {
                generation: self.generation,
                dir: self.dir.clone(),
            })
            .is_ok();
        if !self.pending {
            self.status = Some(t!("File browser worker stopped"));
        }
    }
}

fn listing(reply: robotou_server::proto::ScopedListReply) -> Listing {
    let reply_complete = reply.complete;
    let received = reply.items.len();
    let mut issues = 0;
    let mut entries = Vec::new();
    for item in reply.items.into_iter().take(LIST_CAP) {
        match item {
            ScopedListItem::Entry { name, metadata } if safe_component(&name) => {
                let directory = match metadata.kind {
                    ScopedFileKind::Directory => true,
                    ScopedFileKind::File => false,
                    ScopedFileKind::Link | ScopedFileKind::Other => continue,
                };
                entries.push(Entry { name, directory });
            }
            ScopedListItem::Entry { .. } | ScopedListItem::Error { .. } => issues += 1,
        }
    }
    entries.sort_by(|left, right| {
        right
            .directory
            .cmp(&left.directory)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.name.cmp(&right.name))
    });
    Listing {
        complete: reply_complete && received <= LIST_CAP,
        entries,
        issues,
    }
}

fn safe_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_control)
}

fn parent_of(path: &str) -> Option<String> {
    if path.is_empty() {
        return Some(String::new());
    }
    let components: Vec<_> = path.split('/').collect();
    if !components.iter().all(|part| safe_component(part)) {
        return None;
    }
    Some(components[..components.len().saturating_sub(1)].join("/"))
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn overlay(screen: Rect) -> Rect {
    let width = screen.width.min(WIDTH);
    let height = screen.height.min(HEIGHT);
    Rect::new(
        screen.x + screen.width.saturating_sub(width) / 2,
        screen.y + u16::from(screen.height > height),
        width,
        height.min(
            screen
                .height
                .saturating_sub(u16::from(screen.height > height)),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_server::proto::{ScopedListReply, ScopedMetadata};

    fn item(name: &str, kind: ScopedFileKind) -> ScopedListItem {
        ScopedListItem::Entry {
            name: name.into(),
            metadata: ScopedMetadata {
                kind,
                size: 0,
                mtime: None,
                actual_name: None,
            },
        }
    }

    #[test]
    fn paths_stay_project_relative_and_slash_separated() {
        assert_eq!(parent_of("src/live/main.rs"), Some("src/live".into()));
        assert_eq!(parent_of("main.rs"), Some(String::new()));
        for unsafe_path in ["/etc/passwd", "../secret", "a//b", "a\\b"] {
            assert_eq!(parent_of(unsafe_path), None, "{unsafe_path}");
        }
        assert_eq!(join("src/live", "main.rs"), "src/live/main.rs");
    }

    #[test]
    fn listing_omits_links_special_files_and_unsafe_names() {
        let listed = listing(ScopedListReply {
            items: vec![
                item("z.rs", ScopedFileKind::File),
                item("src", ScopedFileKind::Directory),
                item("link", ScopedFileKind::Link),
                item("device", ScopedFileKind::Other),
                item("../escape", ScopedFileKind::File),
            ],
            complete: true,
        });
        assert_eq!(
            listed.entries,
            vec![
                Entry {
                    name: "src".into(),
                    directory: true,
                },
                Entry {
                    name: "z.rs".into(),
                    directory: false,
                },
            ]
        );
        assert_eq!(listed.issues, 1);
    }

    #[test]
    fn filtering_commits_only_a_visible_entry() {
        let (requests, _) = mpsc::channel();
        let (_, replies) = mpsc::channel();
        let mut browser = Browser {
            requests,
            replies,
            active: true,
            list_visible: false,
            pending: false,
            generation: 1,
            dir: "src".into(),
            entries: vec![
                Entry {
                    name: "alpha.rs".into(),
                    directory: false,
                },
                Entry {
                    name: "zeta.rs".into(),
                    directory: false,
                },
            ],
            filter: String::new(),
            selected: 1,
            status: None,
        };
        browser.handle(Event::Key(ratatui::crossterm::event::KeyEvent::new(
            KeyCode::Char('z'),
            KeyModifiers::NONE,
        )));
        assert_eq!(browser.selected, 0);
        let enter = || {
            Event::Key(ratatui::crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            ))
        };
        assert!(browser.handle(enter()).is_none());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(50, 12)).unwrap();
        terminal.draw(|f| browser.render(f)).unwrap();
        assert_eq!(
            browser.handle(Event::Key(ratatui::crossterm::event::KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            ))),
            Some("src/zeta.rs".into())
        );
    }

    #[test]
    fn overlay_is_confined_even_on_empty_and_narrow_screens() {
        for screen in [
            Rect::new(0, 0, 0, 0),
            Rect::new(4, 3, 1, 1),
            Rect::new(2, 2, 5, 2),
        ] {
            let area = overlay(screen);
            assert!(area.x >= screen.x && area.y >= screen.y);
            assert!(area.right() <= screen.right() && area.bottom() <= screen.bottom());
        }
    }
}
