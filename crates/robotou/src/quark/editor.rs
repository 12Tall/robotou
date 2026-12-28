//! Pathless embedded drafts. A cloud save never goes through the local editor
//! or a workspace server, even if the active workspace is on an SSH host.
use super::*;
use ratatui::{
    crossterm::event::{MouseButton, MouseEvent, MouseEventKind},
    layout::Rect,
    widgets::{Clear, Paragraph},
    Frame,
};
use robotou_core::{keymap::control, Ctx, Handled, Pane};
use robotou_editor::EditorPane;

pub(super) struct Document {
    name: String,
    original: Option<Entry>,
    editor: EditorPane,
    discard: Option<bool>,
    area: Rect,
    buttons: [Rect; 2],
}

impl Document {
    pub(super) fn new(name: String, original: Option<Entry>, text: &str) -> Box<Self> {
        Box::new(Self {
            editor: EditorPane::draft(&name, text),
            name,
            original,
            discard: None,
            area: Rect::default(),
            buttons: [Rect::default(); 2],
        })
    }

    fn dirty(&self) -> bool {
        self.original.is_none() || self.editor.active_buffer().is_some_and(|b| b.dirty())
    }

    pub(super) fn paste(&mut self, text: &str) {
        if self.discard.is_none() && self.editor.popup_paste(text, &mut Ctx::new()) != Handled::Yes
        {
            self.editor.insert_text(text);
        }
    }

    pub(super) fn keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.discard.is_some() {
            vec![("Tab", "choose"), ("Enter", "confirm"), ("Esc", "back")]
        } else {
            vec![("Ctrl+S", "Save changes"), ("Esc", "back")]
        }
    }
}

pub(super) struct Naming {
    pub old: Option<Entry>,
    pub value: String,
    pub folder: bool,
}

impl Picker {
    pub(crate) fn editing(&self) -> bool {
        self.document.is_some() && self.worker.is_none() && self.error.is_none()
    }

    pub(crate) fn draw_document(&mut self, frame: &mut Frame, screen: Rect) {
        let Some(doc) = &mut self.document else {
            return;
        };
        let area = crate::ui::popup_area(screen);
        frame.render_widget(Clear, area);
        let block = robotou_core::theme::window_block().title(format!(
            " {} · {} ",
            tr("Quark Drive"),
            doc.name
        ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        doc.area = Rect {
            height: inner.height.saturating_sub(1),
            ..inner
        };
        if doc.area.height > 0 && doc.area.width > 0 {
            doc.editor.render(
                doc.area,
                frame.buffer_mut(),
                doc.discard.is_none(),
                &mut Vec::new(),
            );
            if let Some(at) = robotou_core::caret::take(frame.buffer_mut(), doc.area) {
                frame.set_cursor_position(at);
            }
        }
        let labels = if doc.discard.is_some() {
            [tr("Keep editing"), tr("Discard changes")]
        } else {
            [tr("Save changes"), tr("Back")]
        };
        for (i, label) in labels.iter().enumerate() {
            let w = inner.width / 2;
            let rect = Rect::new(
                inner.x + i as u16 * w,
                doc.area.bottom(),
                w,
                inner.height.min(1),
            );
            doc.buttons[i] = rect;
            let mark = if doc.discard == Some(i == 1) { ">" } else { "" };
            frame.render_widget(Paragraph::new(format!("{mark}[{label}]")), rect);
        }
    }

    pub(crate) fn document_mouse(&mut self, mut ev: MouseEvent, clicks: u8) {
        let Some(doc) = &mut self.document else {
            return;
        };
        let pos = (ev.column, ev.row).into();
        if doc.area.contains(pos) && doc.discard.is_none() {
            ev.column -= doc.area.x;
            ev.row -= doc.area.y;
            doc.editor.handle_mouse(ev, &mut Ctx::new());
        } else if clicks == 1 && ev.kind == MouseEventKind::Down(MouseButton::Left) {
            if let Some(i) = doc.buttons.iter().position(|r| r.contains(pos)) {
                let key = if doc.discard.is_some() {
                    doc.discard = Some(i == 1);
                    KeyCode::Enter.into()
                } else if i == 0 {
                    KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)
                } else {
                    KeyCode::Esc.into()
                };
                self.document_key(key);
            }
        }
    }

    pub(super) fn document_key(&mut self, key: KeyEvent) {
        let doc = self.document.as_mut().unwrap();
        let once = key.kind == KeyEventKind::Press;
        if let Some(discard) = doc.discard {
            if !once {
                return;
            }
            match key.code {
                KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                    doc.discard = Some(!discard)
                }
                KeyCode::Enter if discard => self.document = None,
                KeyCode::Enter | KeyCode::Esc => doc.discard = None,
                _ => (),
            }
            return;
        }
        let mut ctx = Ctx::new();
        if doc.editor.popup_key(key, &mut ctx) == Handled::Yes {
            return;
        }
        if control(&key, 's') {
            if once && doc.dirty() {
                let Some(buffer) = doc.editor.active_buffer() else {
                    return;
                };
                if buffer.rope.len_bytes() > files::MAX_DOCUMENT {
                    self.error = Some(Error::Limit);
                    return;
                }
                let task = Task::Save(
                    self.folder.clone(),
                    doc.name.clone(),
                    doc.original.clone(),
                    buffer.rope.to_string(),
                );
                self.start(task);
            }
        } else if key.code == KeyCode::Esc {
            if once {
                if doc.dirty() {
                    doc.discard = Some(false);
                } else {
                    self.document = None;
                }
            }
        } else {
            doc.editor.handle_key(key, &mut ctx);
        }
    }

    pub(super) fn name_key(&mut self, key: KeyEvent) {
        let form = self.naming.as_mut().unwrap();
        let once = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Esc if once => self.naming = None,
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down if form.old.is_none() => {
                form.folder = !form.folder
            }
            KeyCode::Backspace => {
                form.value.pop();
            }
            _ if control(&key, 'u') => form.value.clear(),
            _ if once && (key.code == KeyCode::Enter || control(&key, 's')) => {
                let name = form.value.clone();
                if !mount::writable_name(&name) {
                    self.error = Some(Error::Name);
                } else if form.old.is_some() || form.folder {
                    let task = Task::Organize(self.folder.clone(), form.old.clone(), name);
                    self.start(task);
                } else if self
                    .entries
                    .iter()
                    .any(|e| e.name.to_lowercase() == name.to_lowercase())
                {
                    self.error = Some(Error::Changed);
                } else {
                    self.document = Some(Document::new(name, None, ""));
                    self.naming = None;
                }
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control()
                    && form.value.len() < 255 =>
            {
                form.value.push(c)
            }
            _ => (),
        }
    }
}

#[test]
fn quark_draft_survives_failed_save_and_double_click_on_back() {
    use ratatui::{backend::TestBackend, Terminal};
    let mut picker = Picker {
        webapi: true,
        naming: Some(Naming {
            old: None,
            folder: false,
            value: "bad/name".into(),
        }),
        ..Picker::default()
    };
    picker.name_key(KeyCode::Enter.into());
    assert_eq!(picker.error.take(), Some(Error::Name));
    let form = picker.naming.as_mut().unwrap();
    assert_eq!(form.value, "bad/name");
    form.value = "draft.txt".into();
    picker.name_key(KeyCode::Enter.into());
    picker.paste("unsaved");
    picker.error = Some(Error::Changed);
    let mut app = App::new_with_root(tempfile::tempdir().unwrap().path());
    picker.key(KeyCode::Esc.into(), &mut app);
    assert!(picker.editing());
    let mut term = Terminal::new(TestBackend::new(32, 10)).unwrap();
    term.draw(|f| picker.draw_document(f, f.area())).unwrap();
    let doc = picker.document.as_ref().unwrap();
    assert_eq!(
        doc.editor.active_buffer().unwrap().rope.to_string(),
        "unsaved"
    );
    let button = doc.buttons[1];
    let ev = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: button.x,
        row: button.y,
        modifiers: KeyModifiers::NONE,
    };
    picker.document_mouse(ev, 1);
    picker.document_mouse(ev, 2);
    assert_eq!(picker.document.as_ref().unwrap().discard, Some(false));
    picker.document_key(KeyCode::Esc.into());
    picker.document_key(KeyCode::Esc.into());
    picker.document_key(KeyCode::Tab.into());
    picker.document_key(KeyCode::Enter.into());
    assert!(picker.document.is_none());
}
