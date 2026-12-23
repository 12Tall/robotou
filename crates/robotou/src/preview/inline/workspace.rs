//! The workspace tab and the full-screen viewer share one bounded image pipeline.
use super::*;
use robotou_core::{
    graphics::{self, Raster},
    Ctx, Handled, Pane, PaneKind, ScrollbarRegion,
};
use std::path::PathBuf;

pub(super) struct ImagePane {
    pub(super) viewer: Viewer,
    pub(super) path: PathBuf,
}

impl Pane for ImagePane {
    fn kind(&self) -> PaneKind {
        PaneKind::Preview
    }

    fn title(&self) -> String {
        format!("{} · {}", self.viewer.name, t!("Image preview"))
    }

    fn open_file_paths(&self) -> Vec<PathBuf> {
        vec![self.path.clone()]
    }

    fn preview_selection(&self) -> Option<PathBuf> {
        (!self.viewer.revoked()).then(|| self.path.clone())
    }

    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        _focused: bool,
        _scrollbars: &mut Vec<ScrollbarRegion>,
    ) {
        if area.is_empty() {
            return;
        }
        let Some(cell) = graphics::cell_size() else {
            Paragraph::new(t!("Rich preview is available in the GUI window.")).render(area, buf);
            return;
        };
        if self.viewer.revoked() {
            Paragraph::new(t!("Image access expired. Reopen the file.")).render(area, buf);
            return;
        }
        self.viewer.draw(
            area,
            buf,
            Display {
                cell,
                protocol: Protocol::Desktop,
            },
            true,
        );
        if area.height >= 3 {
            if let Some((w, h, rgb)) = self.viewer.desktop_image() {
                graphics::raster(
                    Rect::new(area.x, area.y + 1, area.width, area.height - 2),
                    w,
                    h,
                    Raster::Photo(rgb),
                );
            }
        }
    }
    fn set_preview_visible(&mut self, visible: bool) {
        if !visible {
            // Disconnect both channels so a pending read cannot publish after
            // a tab switch. Dropping the worker also frees the decoded source.
            self.viewer.worker = None;
            self.viewer.ready = None;
            self.viewer.requested = None;
            self.viewer.screen = Rect::default();
            self.viewer.drag = None;
        }
    }

    fn tick(&mut self) -> bool {
        if self.viewer.revoked() {
            let changed = self.viewer.worker.is_some();
            self.set_preview_visible(false);
            return changed;
        }
        self.viewer.poll()
    }
    fn wants_esc(&self) -> bool {
        true
    }
    fn esc_hint(&self) -> String {
        t!("Close")
    }
    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.modifiers.intersects(
            crossterm::event::KeyModifiers::ALT | crossterm::event::KeyModifiers::CONTROL,
        ) || !self
            .viewer
            .buttons()
            .iter()
            .any(|(_, code)| *code == key.code)
            && !matches!(key.code, KeyCode::Char('q' | '0' | 'F' | '='))
        {
            return Handled::No;
        }
        if self.viewer.key(key) {
            ctx.run(
                if matches!(self.viewer.source, Source::Draft(_)) {
                    "pane.close"
                } else {
                    "editor.close_tab"
                },
                vec![],
            )
        }
        Handled::Yes
    }
    fn handle_mouse(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Handled {
        if self.viewer.mouse(event) {
            ctx.run(
                if matches!(self.viewer.source, Source::Draft(_)) {
                    "pane.close"
                } else {
                    "editor.close_tab"
                },
                vec![],
            )
        }
        Handled::Yes
    }
    fn hints(&self) -> Vec<(String, String)> {
        vec![
            ("F".into(), t!("Fit image")),
            ("1".into(), t!("Actual pixels")),
            ("+/-".into(), t!("Zoom")),
            ("F5".into(), t!("Reload")),
        ]
    }
}
