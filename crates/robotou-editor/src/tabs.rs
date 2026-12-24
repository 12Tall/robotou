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
                read_only: b.read_only || self.previews.contains_key(&b.identity()),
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

    /// Never select an inactive file just to show its menu. Resolve the clicked
    /// buffer by identity and check the entire selection again on confirmation.
    pub(super) fn close_files(&mut self, args: &[String], ctx: &mut Ctx) {
        use robotou_core::{t, Confirm, CONFIRMED};
        let [scope, target, rest @ ..] = args else {
            return;
        };
        let Ok(id) = target.parse::<u64>() else {
            return;
        };
        let Some(pivot) = self.buffers.iter().position(|b| b.identity() == id) else {
            ctx.notify(t!("File tabs changed. Reopen the menu."));
            return;
        };
        let indices: Vec<_> = (0..self.buffers.len())
            .filter(|&i| match scope.as_str() {
                "one" => i == pivot,
                "left" => i < pivot,
                "right" => i > pivot,
                "others" => i != pivot,
                "all" => true,
                _ => false,
            })
            .collect();
        if indices.is_empty() {
            return;
        }
        if indices
            .iter()
            .any(|&i| self.visual_edits.contains(&self.buffers[i].identity()))
        {
            ctx.notify(t!("Close the visual editor with Esc first."));
            return;
        }
        let mut expected = vec![scope.clone(), target.clone()];
        let mut dirty = 0;
        let mut items = Vec::new();
        for &i in &indices {
            let buf = &self.buffers[i];
            let name = buf
                .path
                .as_ref()
                .map_or_else(|| buf.name(), |p| p.display().to_string());
            expected.push(format!(
                "{}:{}:{}:{}",
                buf.identity(),
                buf.version(),
                buf.dirty(),
                name
            ));
            if buf.dirty() {
                dirty += 1;
                items.push(format!("* {name}"));
            } else {
                items.push(name);
            }
        }
        if !rest.is_empty() {
            if args.strip_suffix(&[CONFIRMED.to_string()]) != Some(expected.as_slice()) {
                ctx.notify(t!("File tabs changed. Reopen the menu."));
                return;
            }
        } else if scope != "one" || dirty > 0 {
            ctx.confirm(Confirm {
                title: t!("Close {count} file tabs?", count = items.len()),
                message: if dirty > 0 {
                    t!(
                        "Unsaved changes in {dirty} files marked * will be discarded.",
                        dirty
                    )
                } else {
                    t!("These files will close in this editor.")
                },
                items,
                yes: if dirty > 0 {
                    t!("Close and discard")
                } else {
                    t!("Close")
                },
                command: "editor.close_files".into(),
                args: expected,
            });
            return;
        }
        self.close_popups();
        self.snippet = None;
        for i in indices.into_iter().rev() {
            self.close_at(i, ctx, true);
        }
        self.strip_shown = None;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Buffer;
    use robotou_core::{Pane, Request, CONFIRMED};

    fn files() -> EditorPane {
        let mut pane = EditorPane::new();
        for name in ["a", "b", "c"] {
            pane.buffers.push(Buffer::from_text(Some(name.into()), ""));
        }
        pane.active = 2;
        pane
    }

    #[test]
    fn file_tab_scopes_only_close_the_reviewed_files() {
        for (scope, left, active) in [
            ("one", "ac", Some("c")),
            ("others", "b", Some("b")),
            ("left", "bc", Some("c")),
            ("right", "ab", Some("b")),
            ("all", "", None),
        ] {
            let mut pane = files();
            let mut ctx = Ctx::new();
            let args = [scope.into(), pane.buffers[1].identity().to_string()];
            pane.run_command("editor.close_files", &args, &mut ctx);
            if scope != "one" {
                let requests = ctx.take_requests();
                let [Request::Confirm(c)] = requests.as_slice() else {
                    panic!("{requests:?}")
                };
                assert_eq!(c.items.len(), 3 - left.len());
                assert_eq!(pane.buffers.len(), 3);
                let mut yes = c.args.clone();
                yes.push(CONFIRMED.into());
                pane.run_command(c.command.as_str(), &yes, &mut ctx);
            }
            assert_eq!(
                pane.buffers.iter().map(Buffer::name).collect::<String>(),
                left
            );
            assert_eq!(pane.active_buffer().map(Buffer::name).as_deref(), active);
        }
    }

    #[test]
    fn changing_one_file_aborts_the_entire_confirmed_close() {
        let mut pane = files();
        pane.buffers[0].insert_text("unsaved");
        let mut ctx = Ctx::new();
        pane.close_files(
            &["all".into(), pane.buffers[1].identity().to_string()],
            &mut ctx,
        );
        let requests = ctx.take_requests();
        let [Request::Confirm(c)] = requests.as_slice() else {
            panic!("{requests:?}")
        };
        assert_eq!(c.items, ["* a", "b", "c"]);
        let mut yes = c.args.clone();
        yes.push(CONFIRMED.into());
        pane.buffers[0].insert_text("more");
        pane.close_files(&yes, &mut ctx);
        assert_eq!(pane.buffers.len(), 3);
        assert!(pane.buffers[0].dirty());
    }
}
