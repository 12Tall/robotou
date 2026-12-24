//! Wayland cannot reparent an unrelated GTK surface into winit. Keep a
//! private offscreen GTK widget and composite its visible pixels in the pane.
use super::*;
use gtk::cairo::ImageSurface;
use ratatui::crossterm::event::{Event, KeyCode as K, KeyModifiers as M, MouseEventKind as Mouse};
use std::cell::RefCell;
use webkit2gtk::{SnapshotOptions, SnapshotRegion};

pub(super) struct Surface {
    window: gtk::OffscreenWindow,
    frame: Rc<RefCell<Option<ImageSurface>>>,
    invalid: Rc<Cell<bool>>,
    pending: Rc<Cell<bool>>,
    redraw: Rc<Cell<bool>>,
}

impl Surface {
    pub(super) fn new(_: &Window) -> Result<Self> {
        gtk::init()?;
        let window = gtk::OffscreenWindow::new();
        let invalid = Rc::new(Cell::new(true));
        let mark = invalid.clone();
        window.connect_draw(move |_, _| {
            mark.set(true);
            glib::Propagation::Proceed
        });
        Ok(Self {
            window,
            invalid,
            frame: Default::default(),
            pending: Default::default(),
            redraw: Default::default(),
        })
    }
    pub(super) fn build(&self, b: wry::WebViewBuilder<'_>) -> Result<wry::WebView> {
        let view = b.build_gtk(&self.window)?;
        let web = configure(&view, true)?;
        web.set_zoom_level(1. / f64::from(self.window.scale_factor().max(1)));
        Ok(view)
    }
    pub(super) fn place(&self, rect: Option<Rect>) {
        if let Some(r) = rect {
            let scale = self.window.scale_factor().max(1) as u16;
            let width = i32::from(r.width.div_ceil(scale));
            let height = i32::from(r.height.div_ceil(scale));
            self.window.set_default_size(width, height);
            self.window.set_size_request(width, height);
            self.window.show_all();
            self.invalid.set(true);
        } else {
            self.window.hide();
        }
    }
    pub(super) fn tick(&self, view: &wry::WebView, visible: bool) -> bool {
        if visible && !self.pending.get() && self.invalid.replace(false) {
            self.pending.set(true);
            let (frame, pending, redraw) = (
                self.frame.clone(),
                self.pending.clone(),
                self.redraw.clone(),
            );
            view.webview().snapshot(
                SnapshotRegion::Visible,
                SnapshotOptions::NONE,
                gio::Cancellable::NONE,
                move |result| {
                    pending.set(false);
                    if let Some(image) = result.ok().and_then(|s| ImageSurface::try_from(s).ok()) {
                        frame.replace(Some(image));
                        redraw.set(true);
                    }
                },
            );
        }
        self.redraw.replace(false)
    }
    fn paint(&self, r: Rect, out: &mut [u32], width: usize) {
        let frame = self.frame.borrow();
        let Some(image) = frame.as_ref() else { return };
        let x = usize::from(r.x);
        let cols = usize::from(r.width)
            .min(width.saturating_sub(x))
            .min(image.width() as usize);
        if cols == 0 || image.stride() <= 0 {
            return;
        }
        let _ = image.with_data(|bytes| {
            for (dst, src) in out
                .chunks_exact_mut(width)
                .skip(r.y.into())
                .take(r.height.into())
                .zip(bytes.chunks_exact(image.stride() as usize))
            {
                for (px, color) in dst[x..x + cols].iter_mut().zip(src.as_chunks::<4>().0) {
                    *px = u32::from_ne_bytes(*color) & 0xffffff;
                }
            }
        });
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        self.window.close();
    }
}

impl crate::app::App {
    pub(crate) fn paint_markdown(&self, out: &mut [u32], width: usize) {
        for view in self
            .markdown_edits
            .iter()
            .filter_map(|e| e.embedded.as_ref())
        {
            if let Some(r) = view.area {
                view.surface.paint(r, out, width);
            }
        }
    }
    pub(crate) fn markdown_input(&mut self, event: &Event) -> bool {
        if self.markdown_edits.is_empty()
            || self.modal.is_some()
            || !matches!(self.mode, crate::modes::Mode::Normal)
        {
            return false;
        }
        let focused = self.focused_id();
        for edit in &self.markdown_edits {
            let Some(view) = edit.embedded.as_ref() else {
                continue;
            };
            let Some(area) = view.area else { continue };
            let pane = edit.target.pane;
            let message = match event {
                Event::Mouse(m) => {
                    let (x, y) = self.markdown_pointer;
                    if x < area.x || x >= area.right() || y < area.y || y >= area.bottom() {
                        continue;
                    }
                    let action = match m.kind {
                        Mouse::Down(_) => "down",
                        Mouse::Up(_) => "up",
                        Mouse::Drag(_) => "drag",
                        Mouse::ScrollUp => "upward",
                        Mouse::ScrollDown => "downward",
                        _ => return true,
                    };
                    json!({"action":action,"x":x-area.x,"y":y-area.y})
                }
                _ if focused != pane => continue,
                Event::Paste(text) => json!({"paste":text}),
                Event::Key(k)
                    if k.modifiers == M::CONTROL && matches!(k.code, K::Char('c' | 'x')) =>
                {
                    let cut = k.code == K::Char('x');
                    let js = format!(
                        r#"(()=>{{
                        const n=document.activeElement;
                        const text=n?.matches('textarea,input')?n.value.slice(n.selectionStart,n.selectionEnd):getSelection().toString();
                        if(text && {cut})document.execCommand('delete');
                        return text;
                    }})()"#
                    );
                    let _ = view.web.evaluate_script_with_callback(&js, |data| {
                        if let Ok(text) = serde_json::from_str::<String>(&data) {
                            if !text.is_empty() {
                                robotou_core::clipboard::Clipboard::new().set(&text);
                            }
                        }
                    });
                    return true;
                }
                Event::Key(k) => {
                    let key = match k.code {
                        K::Char(c) => c.to_string(),
                        K::Enter => "Enter".into(),
                        K::Tab | K::BackTab => "Tab".into(),
                        K::Esc => "Escape".into(),
                        K::Left => "ArrowLeft".into(),
                        K::Right => "ArrowRight".into(),
                        K::Up => "ArrowUp".into(),
                        K::Down => "ArrowDown".into(),
                        K::Home => "Home".into(),
                        K::End => "End".into(),
                        K::Delete => "Delete".into(),
                        K::Backspace => "Backspace".into(),
                        K::PageUp => "PageUp".into(),
                        K::PageDown => "PageDown".into(),
                        _ => return false,
                    };
                    json!({"key":key,"ctrlKey":k.modifiers.contains(M::CONTROL),"altKey":k.modifiers.contains(M::ALT),"shiftKey":k.modifiers.contains(M::SHIFT),"repeat":k.kind==ratatui::crossterm::event::KeyEventKind::Repeat})
                }
                _ => return false,
            };
            if view.started {
                let _ = view
                    .web
                    .evaluate_script(&format!("({})({message})", include_str!("wayland.js")));
            }
            if matches!(event,Event::Mouse(m) if matches!(m.kind,Mouse::Down(_))) && focused != pane
            {
                self.focus_pane(pane);
            }
            return true;
        }
        false
    }
}
