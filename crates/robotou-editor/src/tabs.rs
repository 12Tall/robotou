//! The file tab strip above the editor. The strip itself is [`robotou_core::tabstrip`], shared
//! with the agent's chats; this module maps the editor's buffers onto it.

use ratatui::buffer::Buffer as Screen;
use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use robotou_core::tabstrip::{Click, Strip, TabInfo};
use robotou_core::{Ctx, Handled};

use crate::EditorPane;

impl EditorPane {
    /// Rows above the text that belong to the strip: one while a buffer is open.
    pub(crate) fn strip_rows(&self) -> u16 {
        u16::from(!self.embedded && !self.buffers.is_empty())
    }

    /// Rows above the text: the strip, then the find, replace and go-to bars.
    pub(crate) fn head_rows(&self) -> u16 {
        self.strip_rows() + self.bar_rows()
    }

    /// The strip of the open buffers.
    pub(crate) fn strip(&self) -> Strip {
        let items: Vec<TabInfo<'_>> = self
            .buffers
            .iter()
            .map(|b| TabInfo {
                name: b.name(),
                path: b.path.as_deref(),
                read_only: b.read_only,
                dirty: b.dirty(),
            })
            .collect();
        Strip::build(&items, self.active)
    }

    /// Draws the strip into its row. The strip scrolls to the active tab when that changed,
    /// and otherwise keeps the scroll the user set with the arrows.
    pub(crate) fn draw_strip(&mut self, area: Rect, screen: &mut Screen) {
        let strip = self.strip();
        let width = usize::from(area.width);
        if self.strip_shown != Some(self.active) {
            self.strip_offset = strip.reveal(width, self.strip_offset, self.active);
            self.strip_shown = Some(self.active);
        }
        self.strip_offset = strip.view(width, self.strip_offset).offset;
        self.strip_width = width;
        strip.paint(area, screen, self.strip_offset);
    }

    /// Mouse on the strip row: a click switches, closes (× or middle button) or scrolls, and
    /// the wheel moves to the previous or next tab.
    pub(crate) fn strip_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let strip = self.strip();
        let click = strip.click(self.strip_width, self.strip_offset, usize::from(ev.column));
        match (ev.kind, click) {
            (MouseEventKind::ScrollUp, _) => self.step_tab(-1),
            (MouseEventKind::ScrollDown, _) => self.step_tab(1),
            (MouseEventKind::Down(MouseButton::Left), Some(Click::Back)) => {
                self.strip_offset = strip.scroll_offset(self.strip_offset, false);
            }
            (MouseEventKind::Down(MouseButton::Left), Some(Click::Forward)) => {
                self.strip_offset = strip.scroll_offset(self.strip_offset, true);
            }
            (MouseEventKind::Down(MouseButton::Left), Some(Click::Tab(i))) => self.activate(i),
            (MouseEventKind::Down(MouseButton::Left), Some(Click::Close(i)))
            | (MouseEventKind::Down(MouseButton::Middle), Some(Click::Tab(i) | Click::Close(i))) => {
                self.close_at(i, ctx, false)
            }
            _ => {}
        }
        Handled::Yes
    }
}
