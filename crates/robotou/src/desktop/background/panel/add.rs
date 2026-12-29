//! Import form and job. Closing the form disconnects late worker replies.
use super::*;
use custom::{Photo, Source};
use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
use std::sync::atomic::{AtomicBool, Ordering};

enum Imported {
    Selection(Vec<PathBuf>),
    Picture(Photo, RgbaImage),
}
type Reply = Result<Imported, &'static str>;
struct Job {
    cancel: Arc<AtomicBool>,
    rx: Receiver<Reply>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub(super) struct Form {
    url: bool,
    value: Vec<char>,
    cursor: usize,
    focus: Control,
    error: Option<&'static str>,
    job: Option<Job>,
    pending: std::collections::VecDeque<PathBuf>,
    selected: std::collections::HashSet<PathBuf>,
    completed: usize,
    failed: usize,
    batch_error: Option<&'static str>,
}

impl Form {
    pub(super) fn new(url: bool) -> Self {
        Self {
            url,
            value: vec![],
            cursor: 0,
            focus: Picture,
            error: None,
            job: None,
            pending: Default::default(),
            selected: Default::default(),
            completed: 0,
            failed: 0,
            batch_error: None,
        }
    }

    pub(super) fn start(&mut self, source: Option<Source>) {
        if self.job.is_some() {
            return;
        }
        let (send, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::default());
        let stop = cancel.clone();
        self.error = None;
        self.job = Some(Job { cancel, rx });
        let _ = std::thread::Builder::new()
            .name("background-import".into())
            .spawn(move || {
                let run = || match source {
                    None => custom::choose(&stop).map(Imported::Selection),
                    Some(source) => {
                        custom::import(&custom::root().ok_or(custom::FAILED)?, source, &stop)
                            .map(|(photo, image)| Imported::Picture(photo, image))
                    }
                };
                let _ = send.send(run());
            });
    }

    fn enqueue(&mut self, path: PathBuf) -> bool {
        if self.selected.contains(&path) {
            return false;
        }
        if self.selected.len() >= custom::LIMIT {
            self.batch_error = Some(custom::FULL);
            self.failed += 1;
            return false;
        }
        self.selected.insert(path.clone());
        self.pending.push_back(path);
        true
    }

    fn next_file(&mut self) -> bool {
        if let Some(path) = self.pending.pop_front() {
            self.start(Some(Source::File(path)));
            true
        } else {
            false
        }
    }

    fn submit(&mut self) {
        if self.job.is_some() {
            return;
        }
        self.selected.clear();
        self.completed = 0;
        self.failed = 0;
        self.batch_error = None;
        let value: String = self.value.iter().collect();
        if self.url {
            let url = value.trim();
            if robotou_web_images::endpoint(url).is_none() {
                self.error = Some(custom::INVALID_URL);
                self.focus = Picture;
                return;
            }
            self.start(Some(Source::Url(url.to_owned())));
        } else if value.is_empty() {
            self.start(None);
        } else {
            self.enqueue(robotou_core::cmdline::expand_home(&value));
            self.next_file();
        }
    }

    pub(super) fn insert(&mut self, s: &str) {
        if self.job.is_some() || self.focus != Picture {
            return;
        }
        let s = s.trim_end_matches(['\r', '\n']);
        if s.chars().any(char::is_control) || self.value.len() + s.chars().count() > 4096 {
            self.error = Some(custom::FAILED);
            return;
        }
        self.error = None;
        self.value.splice(self.cursor..self.cursor, s.chars());
        self.cursor += s.chars().count();
    }

    pub(super) fn key(&mut self, k: KeyEvent) -> bool {
        use robotou_core::keymap::control;
        let once = k.kind == KeyEventKind::Press;
        if k.code == Key::Esc {
            return once;
        }
        if self.job.is_some() {
            return false;
        }
        let tab = [Picture, Upload, Close];
        match k.code {
            Key::Tab | Key::BackTab if once => {
                let i = tab.iter().position(|c| *c == self.focus).unwrap_or(0);
                self.focus = tab[(i + if k.code == Key::Tab { 1 } else { 2 }) % 3];
            }
            _ if once && control(&k, 's') => self.submit(),
            Key::Enter if once => {
                if self.focus == Close {
                    return true;
                }
                self.submit();
            }
            _ if self.focus != Picture => (),
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = self.value.len(),
            Key::Left => self.cursor = self.cursor.saturating_sub(1),
            Key::Right => self.cursor = (self.cursor + 1).min(self.value.len()),
            Key::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.value.remove(self.cursor);
                self.error = None;
            }
            Key::Delete if self.cursor < self.value.len() => {
                self.value.remove(self.cursor);
                self.error = None;
            }
            _ if control(&k, 'u') => {
                self.value.clear();
                self.cursor = 0;
                self.error = None;
            }
            _ if once && control(&k, 'v') => {
                if let Some(text) = robotou_core::clipboard::Clipboard::new().get() {
                    self.insert(&text);
                }
            }
            Key::Char(c)
                if !k
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
            {
                self.insert(&c.to_string())
            }
            _ => (),
        }
        false
    }

    fn visible_start(&self) -> usize {
        let mut start = self.cursor;
        let mut width = 0;
        while start > 0 {
            width += self.value[start - 1].width().unwrap_or(1);
            if width > 37 {
                break;
            }
            start -= 1;
        }
        start
    }

    pub(super) fn click(&mut self, x: usize, y: usize) -> bool {
        if (25..=41).contains(&x) && y == 11 {
            return true;
        }
        if self.job.is_some() {
            return false;
        }
        match (x, y) {
            (4..=20, 11) => self.submit(),
            (3..=42, 5) => {
                self.focus = Picture;
                let mut i = self.visible_start();
                let mut pos = 4;
                while i < self.value.len() {
                    pos += self.value[i].width().unwrap_or(1);
                    if pos > x {
                        break;
                    }
                    i += 1;
                }
                self.cursor = i;
            }
            _ => (),
        }
        false
    }

    pub(super) fn draw(&self, card: &mut Card<'_, '_>) {
        card.text(
            3,
            1,
            if self.url {
                tr("Add image URL")
            } else {
                tr("Choose backgrounds · sync to Quark")
            },
            ACCENT,
        );
        card.text(
            3,
            3,
            if self.url {
                tr("Public HTTPS image URL")
            } else {
                tr("Local image path")
            },
            FG,
        );
        card.rect(
            3 * card.u,
            11 * card.u,
            40 * card.u,
            2 * card.u,
            if self.focus == Picture {
                ACTIVE
            } else {
                0x262e45
            },
        );
        let mut line: String = self.value[self.visible_start()..self.cursor]
            .iter()
            .collect();
        if self.focus == Picture {
            line.push('│');
        }
        line.extend(&self.value[self.cursor..]);
        card.text(4, 5, &robotou_core::cells::cut(&line, 38), FG);
        card.text(3, 7, "PNG · JPEG · WebP  /  16 MiB", MUTED);
        if self.selected.len() > 1 {
            let summary = format!(
                "{} {}/{}   {} {}",
                tr("Added"),
                self.completed,
                self.selected.len(),
                tr("Failed"),
                self.failed
            );
            card.text(3, 8, &summary, FG);
        }
        if let Some(error) = self.error {
            card.text(3, 9, tr(error), 0xffb7af);
        } else if self.job.is_some() {
            card.text(3, 9, tr("Loading…"), ACCENT);
        } else if self.url {
            card.text(3, 9, tr("Saved on this device only"), MUTED);
        } else {
            card.text(3, 9, tr("Files sync to Quark when signed in"), MUTED);
        }
        card.focus = self.focus;
        if self.job.is_none() {
            card.button(Upload, 4, 11, 17, tr("Add"));
        }
        card.button(Close, 25, 11, 17, tr("Cancel"));
        card.text(
            3,
            14,
            tr("Enter · Add   Ctrl+U · Clear   Esc · Back"),
            MUTED,
        );
    }
}

impl Background {
    pub(in crate::desktop) fn drop_file(&mut self, path: PathBuf) -> bool {
        if !self.panel.open || self.panel.confirm || self.panel.credits {
            return false;
        }
        if let Some(form) = &mut self.panel.import {
            return !form.url
                && form.job.is_some()
                && !form.selected.is_empty()
                && form.enqueue(path);
        }
        let mut form = Form::new(false);
        form.enqueue(path);
        form.next_file();
        self.panel.import = Some(form);
        true
    }

    pub(in crate::desktop::background) fn poll_import(&mut self) -> bool {
        let Some(form) = self.panel.import.as_mut() else {
            return false;
        };
        let Some(job) = &form.job else {
            return false;
        };
        let result = match job.rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(custom::FAILED),
            Ok(result) => result,
        };
        let mut form = self.panel.import.take().unwrap();
        form.job = None;
        match result {
            Err(error) => {
                form.failed += 1;
                form.batch_error = Some(error);
            }
            Ok(Imported::Selection(paths)) => {
                for path in paths {
                    form.enqueue(path);
                }
            }
            Ok(Imported::Picture(photo, image)) => {
                form.completed += 1;
                self.panel.focus = Picture;
                self.likes.restore(&photo.digest);
                if !form.url {
                    self.likes.queue_upload(&photo.digest);
                }
                let index = if let Some(i) = self.gallery.index_of(&photo.digest) {
                    i
                } else {
                    let i = self.gallery.len();
                    Arc::make_mut(&mut self.gallery.imported).push(photo);
                    i
                };
                self.settings.enabled = true;
                self.settings.playing = false;
                if self.settings.opacity == 0 {
                    self.settings.opacity = Settings::default().opacity;
                }
                self.select(index);
                self.image = Some(Arc::new(image));
                self.origin = Origin::Disk;
                self.need_load = false;
                self.panel.thumbs.clear();
                self.changed();
            }
        }
        if form.next_file() {
            self.panel.import = Some(form);
        } else if let Some(error) = form.batch_error.take() {
            form.focus = Picture;
            form.error = Some(error);
            self.panel.import = Some(form);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_rejected_url_and_cancel_without_resubmitting() {
        let mut form = Form::new(true);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        form.insert("http://example.org/photo\r\n");
        form.key(key(Key::Tab));
        assert_eq!(form.focus, Upload);
        form.key(key(Key::Enter));
        assert_eq!(form.focus, Picture);
        assert_eq!(form.error, Some(custom::INVALID_URL));
        assert_eq!(
            form.value.iter().collect::<String>(),
            "http://example.org/photo"
        );
        form.key(key(Key::Home));
        for _ in 0..4 {
            form.key(key(Key::Right));
        }
        form.key(key(Key::Char('s')));
        assert_eq!(
            form.value.iter().collect::<String>(),
            "https://example.org/photo"
        );
        assert!(form.error.is_none());
        form.key(key(Key::BackTab));
        assert_eq!(form.focus, Close);
        assert!(form.key(key(Key::Enter)));

        let (_tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::default());
        form.job = Some(Job {
            cancel: cancel.clone(),
            rx,
        });
        form.key(KeyEvent::new(Key::Char('s'), KeyModifiers::CONTROL));
        assert!(!form.click(6, 11));
        assert!(!cancel.load(Ordering::Acquire));
        assert!(form.key(key(Key::Esc)));
        drop(form);
        assert!(cancel.load(Ordering::Acquire));
    }
}
