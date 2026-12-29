//! Mouse input: clicks focus panes, pick tabs and dock toggles, start divider drags and
//! forward pane events in pane-local coordinates. Double clicks, the wheel and the modal
//! layers (menu, command line, palette, go-to-file) are handled here too.

use std::time::{Duration, Instant};

use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use robotou_core::hitmap::contains;
use robotou_core::layout::{MAX_RATIO, MIN_RATIO};
use robotou_core::{Ctx, DividerId, DockSizes, Handled, Hit, PaneId, SplitDir};

use crate::app::{App, DockKind};
use crate::hintbar::HintAction;
use crate::modes::Mode;
use crate::ui;

/// Two presses at the same cell within this long make a double click.
pub const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// A divider drag in progress: which divider, and the area it divides, which fixes the ratio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drag {
    /// The divider being dragged.
    pub id: DividerId,
    /// The area the divider splits; the drag position is measured inside it.
    pub area: Rect,
}

/// `pos` as a share of `start..start + len`, which may be below 0 or above 1 (the caller clamps).
fn share(pos: u16, start: u16, len: u16) -> f32 {
    if len == 0 {
        return 0.5;
    }
    (f32::from(pos) - f32::from(start)) / f32::from(len)
}

/// Clamps a dock size to `lo..=hi`, as the keyboard resize does.
fn dock_size(value: i32, lo: u16, hi: u16) -> u16 {
    value.clamp(i32::from(lo), i32::from(hi)) as u16
}

impl App {
    /// Handles a mouse event using the current time for double clicks.
    pub fn handle_mouse(&mut self, ev: MouseEvent) {
        // Release belongs to the grabbed thumb even over another view.
        if ev.kind == MouseEventKind::Up(MouseButton::Left) {
            self.scrollbar_drag = None;
        }
        if let Some(viewer) = &mut self.inline_image {
            if viewer.mouse(ev) {
                self.inline_image = None;
            }
            return;
        }
        if self.desk_mouse(ev) {
            return;
        }
        self.handle_mouse_at(ev, Instant::now());
    }

    /// Handles a mouse event; `now` is the time of the event, taken as an argument so that
    /// double clicks can be tested.
    pub fn handle_mouse_at(&mut self, ev: MouseEvent, now: Instant) {
        if self.prefix.pending && ev.kind != MouseEventKind::Moved {
            if ev.kind == MouseEventKind::Down(MouseButton::Left) && self.click_hint(ev) {
                return;
            }
            self.prefix.pending = false;
        }
        let input = matches!(
            ev.kind,
            MouseEventKind::Down(_)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        );
        let outer = input && !self.handling_input();
        if outer {
            // Mouse input did not clear quit or workspace-switch confirmation on main.
            self.begin_input(true, true);
        }
        self.settle_modal();
        self.handle_mouse_at_inner(ev, now);
        if outer {
            self.finish_input();
        }
    }

    fn handle_mouse_at_inner(&mut self, ev: MouseEvent, now: Instant) {
        if ev.kind == MouseEventKind::Moved {
            self.pointer_moved((ev.column, ev.row), now);
        } else {
            self.hide_tooltip();
        }
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && matches!(self.mode, Mode::Normal)
            && self.click_notice(ev.column, ev.row)
        {
            return;
        }
        if matches!(ev.kind, MouseEventKind::Down(_)) {
            self.notify_outside_focused_content(ev);
        }
        // A visible launcher is a direct destination. Only dismiss transient
        // overlays outside their bounds; forms and confirmations retain focus.
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && matches!(
                self.hitmap.hit(ev.column, ev.row),
                Some(Hit::Launcher(_) | Hit::AddonLauncher { .. })
            )
        {
            let overlay = match &self.mode {
                Mode::Context(menu) => Some(menu.area(self.screen)),
                Mode::Metrics(s) => {
                    Some(crate::host_metrics::card_layout(self.screen, self, s).area)
                }
                Mode::Jobs(_) => Some(crate::ui::popup_area(self.screen)),
                Mode::Palette(s) if s.picker.is_none() => Some(self.palette_targets.0),
                _ => None,
            };
            if overlay.is_some_and(|area| !contains(area, ev.column, ev.row)) {
                self.mode = Mode::Normal;
                self.palette_scrollbar_drag = None;
            }
        }
        if matches!(self.mode, Mode::Confirm(_)) {
            self.handle_confirm_mouse(ev, self.screen);
            return;
        }
        if matches!(self.mode, Mode::TransferConfirm(_)) {
            self.handle_transfer_confirm_mouse(ev, self.screen);
            return;
        }
        if matches!(self.mode, Mode::SyncCenter(_)) {
            self.sync_center_mouse(ev);
            return;
        }
        if matches!(self.mode, Mode::Jobs(_)) {
            self.handle_jobs_mouse(ev);
            return;
        }
        #[cfg(target_os = "linux")]
        if matches!(self.mode, Mode::Connections(_)) {
            self.connection_mouse(ev);
            return;
        }
        if matches!(self.mode, Mode::Metrics(_)) {
            self.handle_metrics_card_mouse(ev);
            return;
        }
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && matches!(self.mode, Mode::Normal)
            && self.click_status(ev)
        {
            return;
        }
        if matches!(self.mode, Mode::Context(_)) {
            match ev.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    // The drawn menu wins over every control behind it, including another menu
                    // word and the hint row. A menu word outside the box opens its menu instead.
                    let in_menu = matches!(&self.mode, Mode::Context(menu) if contains(
                        menu.area(self.screen),
                        ev.column,
                        ev.row
                    ));
                    match (in_menu, self.hitmap.hit(ev.column, ev.row).cloned()) {
                        (false, Some(Hit::Menu(index))) => self.open_menu(index),
                        _ => self.click_in_context_menu(ev),
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.click_in_context_menu(ev);
                }
                // Another right click moves the menu there.
                MouseEventKind::Down(MouseButton::Right) => {
                    self.mode = Mode::Normal;
                    self.mouse_right(ev);
                }
                _ => {}
            }
            return;
        }
        if let Mode::SessionLabel(editor) = &mut self.mode {
            if ev.kind == MouseEventKind::Down(MouseButton::Left) {
                if !contains(crate::confirm::dialog_area(self.screen), ev.column, ev.row) {
                    self.click_hint(ev);
                } else if let Some(key) = editor.click(self.screen, ev.column, ev.row) {
                    self.handle_key(key);
                }
            }
            return;
        }
        if ev.kind == MouseEventKind::Down(MouseButton::Left) && self.click_hint(ev) {
            return;
        }
        if matches!(self.mode, Mode::Palette(_)) {
            match ev.kind {
                MouseEventKind::Down(MouseButton::Left) if self.palette_bar_down(ev) => {}
                MouseEventKind::Down(MouseButton::Left) => self.click_in_palette(ev),
                MouseEventKind::Drag(MouseButton::Left) => self.palette_bar_drag(ev.row),
                MouseEventKind::Up(MouseButton::Left) => self.palette_scrollbar_drag = None,
                MouseEventKind::ScrollUp => self.scroll_palette(-1),
                MouseEventKind::ScrollDown => self.scroll_palette(1),
                _ => {}
            }
            return;
        }
        if matches!(&self.mode,Mode::Quark(state) if state.editing()) {
            if ev.kind == MouseEventKind::Down(MouseButton::Left) {
                self.register_click(ev.column, ev.row, now);
            }
            if let Mode::Quark(state) = &mut self.mode {
                state.document_mouse(ev, self.clicks);
            }
            return;
        }
        if !matches!(self.mode, Mode::Normal) {
            match ev.kind {
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    if matches!(self.mode, Mode::HostSessions(_)) =>
                {
                    if let Mode::HostSessions(state) = &mut self.mode {
                        state.choose(if ev.kind == MouseEventKind::ScrollUp {
                            state.selected.saturating_sub(1)
                        } else {
                            state.selected + 1
                        });
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    if matches!(self.mode, Mode::Devices(_)) =>
                {
                    if let Mode::Devices(state) = &mut self.mode {
                        state.choose(if ev.kind == MouseEventKind::ScrollUp {
                            state.selected.saturating_sub(1)
                        } else {
                            state.selected + 1
                        });
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    if matches!(self.mode, Mode::Quark(_)) =>
                {
                    if let Mode::Quark(state) = &mut self.mode {
                        state.scroll(ev.kind == MouseEventKind::ScrollUp);
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    if matches!(self.mode, Mode::Workspaces(_)) =>
                {
                    if let Mode::Workspaces(st) = &mut self.mode {
                        st.choose(if ev.kind == MouseEventKind::ScrollUp {
                            st.selected.saturating_sub(1)
                        } else {
                            st.selected + 1
                        });
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    if matches!(self.mode, Mode::Lsp(_)) =>
                {
                    if let Mode::Lsp(state) = &mut self.mode {
                        state.choose(if ev.kind == MouseEventKind::ScrollUp {
                            state.selected.saturating_sub(1)
                        } else {
                            state.selected + 1
                        });
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    if matches!(self.mode, Mode::Usb(_)) =>
                {
                    if let Mode::Usb(state) = &mut self.mode {
                        state.choose(if ev.kind == MouseEventKind::ScrollUp {
                            state.cursor().saturating_sub(1)
                        } else {
                            state.cursor().saturating_add(1)
                        });
                    }
                }
                MouseEventKind::Down(MouseButton::Right) if matches!(self.mode, Mode::Quark(_)) => {
                    if let Mode::Quark(state) = &mut self.mode {
                        if let Some(i) = ui::popup_row_at(
                            ui::popup_area(self.screen),
                            state.cursor(),
                            state.rows().len(),
                            ev.column,
                            ev.row,
                        ) {
                            state.open_actions(i);
                        }
                    }
                }
                MouseEventKind::Down(MouseButton::Left) if self.overlay_bar_down(ev) => {}
                MouseEventKind::Down(MouseButton::Left) => {
                    if matches!(
                        self.mode,
                        Mode::Quark(_)
                            | Mode::Devices(_)
                            | Mode::HostSessions(_)
                            | Mode::Usb(_)
                            | Mode::Workspaces(_)
                    ) {
                        self.register_click(ev.column, ev.row, now);
                    }
                    self.click_in_overlay(ev)
                }
                MouseEventKind::Drag(MouseButton::Left) => self.overlay_bar_drag(ev.row),
                MouseEventKind::Up(MouseButton::Left) => self.overlay_scrollbar_drag = None,
                _ => {}
            }
            return;
        }
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => self.mouse_down(ev, now),
            MouseEventKind::Drag(MouseButton::Left) => self.mouse_drag(ev),
            MouseEventKind::Down(MouseButton::Middle) => self.mouse_middle(ev),
            MouseEventKind::Down(MouseButton::Right) => self.mouse_right(ev),
            MouseEventKind::Up(MouseButton::Left) => {
                self.drag = None;
                self.scrollbar_drag = None;
                self.moving = None;
                let source = self.press_target.take();
                let dropped_on_agent = source == Some(self.docks.files)
                    && matches!(
                        self.hitmap.hit(ev.column, ev.row),
                        Some(Hit::Pane(id)) if *id == self.docks.agent
                    );
                if dropped_on_agent {
                    let mut ctx = Ctx::new();
                    if let Some(pane) = self.panes.get_mut(&self.docks.files) {
                        pane.run_command("files.cancel_drag", &[], &mut ctx);
                    }
                    self.process_pane_requests(self.docks.files, ctx.take_requests());
                    if let Err(error) = self.add_files_to_agent_draft() {
                        self.notify(error.to_string());
                    }
                } else if let Some(id) = source {
                    // The pane that got the press gets the release: a terminal ends its selection
                    // there, and a program that asked for the mouse is told the button is up.
                    self.forward(id, ev, false);
                }
            }
            MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight => self.mouse_scroll(ev),
            _ => {}
        }
    }

    /// Notifies the focused pane before routing a press that will not reach its content.
    fn notify_outside_focused_content(&mut self, ev: MouseEvent) {
        let focused = self.focused_id();
        let delivered = matches!(self.mode, Mode::Normal)
            && matches!(self.hitmap.hit(ev.column, ev.row), Some(Hit::Pane(id)) if *id == focused)
            && self
                .pane_inner(focused)
                .is_some_and(|inner| contains(inner, ev.column, ev.row))
            && self.bar_at(focused, ev.column, ev.row).is_none();
        if !delivered {
            if let Some(pane) = self.panes.get_mut(&focused) {
                pane.app_mouse(ev);
            }
        }
    }

    /// A left press. Tabs and dock toggles act at once; a divider starts a drag (and resets on
    /// a double click); a pane takes focus and gets the press when it is inside the border.
    fn mouse_down(&mut self, ev: MouseEvent, now: Instant) {
        let double = self.register_click(ev.column, ev.row, now);
        self.press_target = None;
        let hit = self.hitmap.hit(ev.column, ev.row).cloned();
        let leaving = match &hit {
            Some(Hit::Tab(index)) => *index != self.ws.active,
            Some(Hit::Pane(id) | Hit::StackTab(id) | Hit::StackClose(id) | Hit::Tool(id, _)) => {
                *id != self.focused_id()
            }
            Some(
                Hit::DockToggle(_) | Hit::Launcher(_) | Hit::AddonLauncher { .. } | Hit::Backdrop,
            ) => true,
            _ => false,
        };
        if leaving && !self.allow_leave_focused() {
            return;
        }
        match hit {
            Some(Hit::Tab(index)) => {
                if self.ws.tabs.get(index).is_some_and(|tab| !tab.hidden) {
                    self.ws.active = index;
                    self.after_tab_change();
                    self.moving = Some((Hit::Tab(index), None));
                }
            }
            Some(Hit::DockToggle(name)) => {
                if let Some(kind) = DockKind::ALL.into_iter().find(|k| k.label() == name) {
                    self.toggle_dock(kind);
                }
            }
            #[cfg(feature = "desktop")]
            Some(Hit::Launcher("background")) => self.run_command("desktop.background", vec![]),
            Some(Hit::Launcher(name)) => {
                if let Some(launcher) = crate::app::Launcher::from_label(name) {
                    self.toggle_modal(launcher);
                }
            }
            Some(Hit::AddonLauncher { addon, launcher }) => {
                self.toggle_addon_launcher(&addon, &launcher);
            }
            Some(Hit::AddonAction(command)) => self.invoke_addon_action(&command),
            Some(Hit::AddonScroll(next)) => self.scroll_addon(next),
            Some(Hit::Backdrop) => self.close_modal(),
            Some(Hit::MainMenu) => self.open_main_menu((ev.column, ev.row + 1)),
            Some(Hit::Menu(index)) => self.open_menu(index),
            Some(Hit::Divider(id)) => {
                if double {
                    self.reset_divider(&id);
                }
                if let Some(area) = self.divider_area(&id) {
                    self.drag = Some(Drag { id, area });
                }
            }
            Some(Hit::Pane(id)) => self.click_pane(id, ev, double),
            Some(Hit::StackTab(id)) => {
                self.focus_pane(id);
                self.moving = Some((Hit::StackTab(id), None));
            }
            Some(Hit::StackClose(id)) => {
                self.focus_pane(id);
                self.run_command("pane.close", Vec::new());
            }
            // A toolbar button runs its command with its pane focused.
            Some(Hit::Tool(id, index)) => {
                self.focus_pane(id);
                let tool = self
                    .panes
                    .get(&id)
                    .and_then(|p| p.toolbar().into_iter().nth(index));
                if let Some(tool) = tool.filter(|t| t.enabled) {
                    self.run_command(&tool.command, tool.args);
                }
            }
            None => {}
        }
    }

    /// Focuses the pane and, when the press is inside its border, forwards it.
    fn click_pane(&mut self, id: PaneId, ev: MouseEvent, double: bool) {
        self.focus_pane(id);
        let Some(inner) = self.pane_inner(id) else {
            return;
        };
        if !contains(inner, ev.column, ev.row) {
            return;
        }
        if let Some(region) = self.bar_at(id, ev.column, ev.row) {
            let row = ev.row;
            #[cfg(feature = "desktop")]
            let row = match self.scrollbar_press {
                Some((y, ch)) if id == self.docks.git => {
                    let thumb = region.bar.pixel_thumb(ch);
                    if thumb.contains(&y) {
                        region.bar.thumb.y
                    } else if y < thumb.start {
                        region.bar.track.y
                    } else {
                        region.bar.track.bottom() - 1
                    }
                }
                _ => row,
            };
            if region.bar.on_thumb(ev.column, row) {
                if let Some(drag) = robotou_core::scrollbar::ScrollDrag::start(region, row) {
                    self.scrollbar_drag = Some((id, drag));
                }
            } else if let Some(pane) = self.panes.get_mut(&id) {
                pane.set_scrollbar(region.part, region.bar.page_at(row));
            }
            return;
        }
        self.press_target = Some(id);
        self.forward(id, ev, double);
    }

    // Desktop Git lists can contain hundreds of commits in a short dock. Keep
    // the ordinary press/release handling, but don't quantize motion to whole cells.
    #[cfg(feature = "desktop")]
    pub(crate) fn drag_git_scrollbar(&mut self, dy: i32, cell_height: u16) -> bool {
        let Some((id, drag)) = self.scrollbar_drag else {
            return false;
        };
        if id != self.docks.git {
            return false;
        }
        if !matches!(self.mode, Mode::Normal) || self.modal.is_some() || self.inline_image.is_some()
        {
            self.scrollbar_drag = None;
            return true;
        }
        self.move_scrollbar(id, |region| {
            drag.first_at_pixel_delta(region, dy, cell_height)
        });
        true
    }

    fn move_scrollbar(
        &mut self,
        id: PaneId,
        first_at: impl Fn(robotou_core::ScrollbarRegion) -> Option<usize>,
    ) {
        let next = self
            .scrollbars_drawn
            .iter()
            .filter(|(pane, _)| *pane == id)
            .find_map(|(_, region)| first_at(*region).map(|first| (region.part, first)));
        if let (Some((part, first)), Some(pane)) = (next, self.panes.get_mut(&id)) {
            pane.set_scrollbar(part, first);
        } else {
            self.scrollbar_drag = None;
        }
    }

    /// A drag moves the divider being dragged, or else goes to the pane that got the press.
    fn mouse_drag(&mut self, ev: MouseEvent) {
        if let Some((id, drag)) = self.scrollbar_drag {
            self.move_scrollbar(id, |region| drag.first_at(region, ev.row));
        } else if let Some((moving, swapped)) = self.moving.clone() {
            self.move_tab_to(moving, swapped, ev);
        } else if let Some(drag) = self.drag.clone() {
            self.drag_divider(&drag, ev.column, ev.row);
        } else if let Some(id) = self.press_target {
            self.forward(id, ev, false);
        }
    }

    /// A tab dragged onto another tab of its row takes its place. After a swap the two must
    /// not swap back while the pointer is still on the other one (tabs differ in width).
    fn move_tab_to(&mut self, moving: Hit, swapped: Option<Hit>, ev: MouseEvent) {
        let Some(under) = self.hitmap.hit(ev.column, ev.row).cloned() else {
            return;
        };
        if under == moving {
            // Back on its own tab: it may swap with the last one again.
            self.moving = Some((moving, None));
            return;
        }
        if Some(&under) == swapped.as_ref() {
            return;
        }
        match (&moving, &under) {
            (Hit::Tab(from), Hit::Tab(to)) => {
                let (from, to) = (*from, *to);
                if self.ws.move_tab(from, to) {
                    self.moving = Some((Hit::Tab(to), Some(Hit::Tab(from))));
                }
            }
            (Hit::StackTab(id), Hit::StackTab(to))
                if self.layout_of_mut(*id).move_in_stack(*id, *to) =>
            {
                self.moving = Some((moving.clone(), Some(under.clone())));
            }
            _ => {}
        }
    }

    /// A middle press goes to the pane under it, which may close a sub-tab with it. It does not
    /// start a drag.
    fn mouse_middle(&mut self, ev: MouseEvent) {
        let id = match self.hitmap.hit(ev.column, ev.row).cloned() {
            Some(Hit::Pane(id)) => id,
            // A stack's tab closes, as the close key closes the focused pane.
            Some(Hit::StackTab(id) | Hit::StackClose(id)) => {
                if id == self.focused_id() || self.allow_leave_focused() {
                    self.focus_pane(id);
                    self.run_command("pane.close", Vec::new());
                }
                return;
            }
            _ => return,
        };
        if id != self.focused_id() && !self.allow_leave_focused() {
            return;
        }
        if self
            .pane_inner(id)
            .is_some_and(|inner| contains(inner, ev.column, ev.row))
        {
            self.focus_pane(id);
            if self.bar_at(id, ev.column, ev.row).is_none() {
                self.forward(id, ev, false);
            }
        }
    }

    /// A right press focuses the pane under it, lets the pane react (an editor moves its cursor
    /// there), then opens the pane's right-click menu at the pointer.
    fn mouse_right(&mut self, ev: MouseEvent) {
        let (id, tab) = match self.hitmap.hit(ev.column, ev.row) {
            Some(Hit::AddonAction(_) | Hit::AddonScroll(_)) => {
                self.open_addon_actions((ev.column, ev.row + 1));
                return;
            }
            Some(Hit::Pane(id)) => (*id, false),
            Some(Hit::StackTab(id) | Hit::StackClose(id)) => (*id, true),
            _ => return,
        };
        if id != self.focused_id() && !self.allow_leave_focused() {
            return;
        }
        self.focus_pane(id);
        if tab {
            self.open_tab_menu((ev.column, ev.row));
            return;
        }
        if self
            .pane_inner(id)
            .is_some_and(|inner| contains(inner, ev.column, ev.row))
        {
            if self.bar_at(id, ev.column, ev.row).is_some() {
                return;
            }
            if let Some(inner) = self.pane_inner(id) {
                if ev.row == inner.y
                    && (self.terminal_tab_menu((ev.column, ev.row), ev.column - inner.x)
                        || self.file_tab_menu((ev.column, ev.row), Some(ev.column - inner.x)))
                {
                    return;
                }
            }
            self.forward(id, ev, false);
        }
        self.open_context_menu((ev.column, ev.row));
    }

    /// The wheel goes to the pane under the pointer, focused or not, when it is inside a border.
    fn scroll_addon(&mut self, next: bool) {
        self.addon_offset = if next {
            self.addon_offset.saturating_add(1)
        } else {
            self.addon_offset.saturating_sub(1)
        };
    }
    fn mouse_scroll(&mut self, ev: MouseEvent) {
        if matches!(
            self.hitmap.hit(ev.column, ev.row),
            Some(Hit::AddonAction(_) | Hit::AddonScroll(_))
        ) {
            self.scroll_addon(matches!(
                ev.kind,
                MouseEventKind::ScrollDown | MouseEventKind::ScrollRight
            ));
            return;
        }
        let Some(Hit::Pane(id)) = self.hitmap.hit(ev.column, ev.row).cloned() else {
            return;
        };
        if self
            .pane_inner(id)
            .is_some_and(|inner| contains(inner, ev.column, ev.row))
        {
            if let Some(region) = self.bar_at(id, ev.column, ev.row) {
                let delta = match ev.kind {
                    MouseEventKind::ScrollUp => -3,
                    MouseEventKind::ScrollDown => 3,
                    _ => return,
                };
                let first = (region.bar.position.first as isize + delta)
                    .clamp(0, region.bar.position.last() as isize)
                    as usize;
                if let Some(pane) = self.panes.get_mut(&id) {
                    pane.set_scrollbar(region.part, first);
                }
            } else {
                self.forward(id, ev, false);
            }
        }
    }

    /// Sends `ev` to pane `id` with its coordinates relative to the pane's inner area, then
    /// runs the requests the pane made.
    fn forward(&mut self, id: PaneId, ev: MouseEvent, double: bool) -> Handled {
        let Some(inner) = self.pane_inner(id) else {
            return Handled::No;
        };
        let local = MouseEvent {
            column: ev.column.saturating_sub(inner.x),
            row: ev.row.saturating_sub(inner.y),
            ..ev
        };
        let mut ctx = Ctx::new();
        ctx.set_double_click(double);
        ctx.set_triple_click(
            ev.kind == MouseEventKind::Down(MouseButton::Left) && self.clicks == 3,
        );
        let handled = match self.panes.get_mut(&id) {
            Some(pane) => pane.handle_mouse(local, &mut ctx),
            None => Handled::No,
        };
        self.process_pane_requests(id, ctx.take_requests());
        handled
    }

    pub(crate) fn bar_at(
        &self,
        id: PaneId,
        column: u16,
        row: u16,
    ) -> Option<robotou_core::ScrollbarRegion> {
        self.scrollbars_drawn
            .iter()
            .find(|(pane, region)| *pane == id && region.bar.track.contains((column, row).into()))
            .map(|(_, region)| *region)
    }

    /// The inner area of a visible pane on the current screen.
    pub(crate) fn pane_inner(&self, id: PaneId) -> Option<Rect> {
        if self.modal.is_some() && self.box_of(id) == self.modal {
            return ui::box_panes(self)
                .into_iter()
                .find(|(p, _, _)| *p == id)
                .map(|(_, _, inner)| inner);
        }
        self.pane_rects(self.screen)
            .into_iter()
            .find(|(p, _)| *p == id)
            .map(|(_, rect)| ui::chrome(rect, ui::workspace_regions(self.screen, self).body).inner)
    }

    /// The area a divider divides on the current screen.
    fn divider_area(&self, id: &DividerId) -> Option<Rect> {
        self.dividers(self.screen)
            .into_iter()
            .find(|(d, _, _)| d == id)
            .map(|(_, _, area)| area)
    }

    /// Sets the size a divider controls from the pointer position.
    fn drag_divider(&mut self, drag: &Drag, column: u16, row: u16) {
        let area = drag.area;
        match &drag.id {
            DividerId::Split { path, dir } => {
                let ratio = match dir {
                    SplitDir::Right => share(column, area.x, area.width),
                    SplitDir::Down => share(row, area.y, area.height),
                };
                self.ws.active_tab_mut().layout.set_ratio_at(path, ratio);
            }
            DividerId::LeftWidth => {
                let width = i32::from(column) - i32::from(area.x);
                self.ws.docks.left_width = dock_size(width, 10, 120);
            }
            DividerId::RightWidth => {
                let width = i32::from(area.right()) - i32::from(column);
                self.ws.docks.right_width = dock_size(width, 10, 120);
            }
            DividerId::BottomHeight => {
                let height = i32::from(area.bottom()) - i32::from(row);
                self.ws.docks.bottom_height = dock_size(height, 3, 60);
            }
            DividerId::GitHeight => {
                let height = area.bottom().saturating_sub(row);
                self.ws.docks.git_height =
                    height.clamp(4, area.height.saturating_sub(8).clamp(4, 60));
            }
            DividerId::LeftSplit => {
                self.ws.docks.left_split =
                    share(row, area.y, area.height).clamp(MIN_RATIO, MAX_RATIO);
            }
        }
    }

    /// Double click on a divider: back to 50% for a split, the default size for a dock.
    fn reset_divider(&mut self, id: &DividerId) {
        let defaults = DockSizes::default();
        match id {
            DividerId::Split { path, .. } => {
                self.ws.active_tab_mut().layout.set_ratio_at(path, 0.5);
            }
            DividerId::LeftWidth => self.ws.docks.left_width = defaults.left_width,
            DividerId::RightWidth => self.ws.docks.right_width = defaults.right_width,
            DividerId::BottomHeight => self.ws.docks.bottom_height = defaults.bottom_height,
            DividerId::GitHeight => self.ws.docks.git_height = defaults.git_height,
            DividerId::LeftSplit => self.ws.docks.left_split = defaults.left_split,
        }
    }

    /// Notes a left press and reports whether it completes a double click. A third press in
    /// a row is a new click, not another double.
    fn register_click(&mut self, column: u16, row: u16, now: Instant) -> bool {
        let count = match self.last_click {
            Some((c, r, at, n))
                if c == column && r == row && now.saturating_duration_since(at) <= DOUBLE_CLICK =>
            {
                n + 1
            }
            _ => 1,
        };
        // After a triple click the next press starts again.
        self.last_click = (count < 3).then_some((column, row, now, count));
        self.clicks = count;
        count == 2
    }

    /// A click on a hint of the hint line does what its key does. Returns whether there was one.
    fn click_hint(&mut self, ev: MouseEvent) -> bool {
        let Some(action) = self
            .hint_targets
            .iter()
            .find(|(rect, _)| contains(*rect, ev.column, ev.row))
            .map(|(_, action)| action.clone())
        else {
            return false;
        };
        match action {
            HintAction::Command(command) => {
                let mut words = command.split_whitespace().map(str::to_string);
                let id = words.next().unwrap_or_default();
                self.run_command(&id, words.collect());
            }
            HintAction::Keys(keys) => {
                for key in keys {
                    self.handle_key(key);
                }
            }
            HintAction::None => {}
        }
        true
    }

    fn palette_bar_down(&mut self, ev: MouseEvent) -> bool {
        let Some(bar) = self.palette_scrollbar.filter(|bar| {
            ev.column == bar.track.x && bar.track.contains((ev.column, ev.row).into())
        }) else {
            return false;
        };
        if bar.on_thumb(ev.column, ev.row) {
            let Mode::Palette(state) = &self.mode else {
                return true;
            };
            let region = robotou_core::ScrollbarRegion::new(
                robotou_core::ScrollbarPart::Palette,
                state.content.get(),
                bar,
            );
            self.palette_scrollbar_drag =
                robotou_core::scrollbar::ScrollDrag::start(region, ev.row);
        } else if let Mode::Palette(state) = &mut self.mode {
            crate::palette_view::set_first_row(state, bar.page_at(ev.row), bar.position.shown);
        }
        true
    }

    fn palette_bar_drag(&mut self, row: u16) {
        let (Some(drag), Some(bar)) = (self.palette_scrollbar_drag, self.palette_scrollbar) else {
            return;
        };
        let Mode::Palette(state) = &self.mode else {
            self.palette_scrollbar_drag = None;
            return;
        };
        let region = robotou_core::ScrollbarRegion::new(
            robotou_core::ScrollbarPart::Palette,
            state.content.get(),
            bar,
        );
        let Some(first) = drag.first_at(region, row) else {
            self.palette_scrollbar_drag = None;
            return;
        };
        if let Mode::Palette(state) = &mut self.mode {
            crate::palette_view::set_first_row(state, first, bar.position.shown);
        }
    }

    /// A click in the palette runs the row under it; one outside closes the palette.
    fn click_in_palette(&mut self, ev: MouseEvent) {
        let (area, targets) = &self.palette_targets;
        use crate::palette_view::{action_button, action_label, parent_button};
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        if let Mode::Palette(st) = &mut self.mode {
            if st.review_index().is_some() {
                if let Some((_, _, key)) = crate::palette_view::review::buttons(*area)
                    .into_iter()
                    .find(|(r, _, _)| contains(*r, ev.column, ev.row))
                {
                    self.handle_palette_key(key);
                } else if let Some((rect, i)) = targets
                    .iter()
                    .find(|(r, _)| contains(*r, ev.column, ev.row))
                {
                    if *i < st.marked_len() {
                        st.select_review(*i);
                        if ev.column - rect.x < 5 {
                            self.handle_palette_key(KeyCode::Delete.into());
                        }
                    }
                } else if !contains(*area, ev.column, ev.row) {
                    self.handle_palette_key(KeyCode::Esc.into());
                }
                return;
            }
            if st.picker.is_some() {
                if contains(
                    crate::palette_view::review_button(*area, st),
                    ev.column,
                    ev.row,
                ) {
                    self.handle_palette_key(KeyCode::F(6).into());
                    return;
                }
                if let Some(label) = action_label(st) {
                    if contains(action_button(*area, label), ev.column, ev.row) {
                        let key = if st.folder_choice {
                            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL)
                        } else if st.marked_len() > 0 {
                            KeyCode::Enter.into()
                        } else {
                            KeyCode::Insert.into()
                        };
                        self.handle_palette_key(key);
                        return;
                    }
                }
                if contains(parent_button(*area), ev.column, ev.row) {
                    self.handle_palette_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
                    return;
                }
            }
        }
        let row = targets
            .iter()
            .find(|(rect, _)| contains(*rect, ev.column, ev.row))
            .map(|(rect, i)| (*i, ev.column - rect.x < 4));
        let inside = contains(*area, ev.column, ev.row);
        let Mode::Palette(state) = std::mem::take(&mut self.mode) else {
            return;
        };
        match row {
            Some((i, checkbox)) if i < state.rows.len() => {
                let checkbox = checkbox && state.picker.is_some();
                self.click_palette_row(state, i, checkbox, ev.modifiers);
            }
            Some(_) => self.mode = Mode::Palette(state),
            None if inside => self.mode = Mode::Palette(state),
            None => {}
        }
    }

    fn overlay_bar_down(&mut self, ev: MouseEvent) -> bool {
        let Some(bar) = self.overlay_scrollbar.filter(|bar| {
            ev.column == bar.track.x && bar.track.contains((ev.column, ev.row).into())
        }) else {
            return false;
        };
        if bar.on_thumb(ev.column, ev.row) {
            let part = match self.mode {
                Mode::HostPicker(_) => robotou_core::ScrollbarPart::HostPicker,
                Mode::Ports(_) => robotou_core::ScrollbarPart::PortPicker,
                Mode::Quark(_) => robotou_core::ScrollbarPart::QuarkPicker,
                Mode::Lsp(_) => robotou_core::ScrollbarPart::LspPicker,
                Mode::HostSessions(_) | Mode::Devices(_) => {
                    robotou_core::ScrollbarPart::DevicePicker
                }
                Mode::Usb(_) => robotou_core::ScrollbarPart::UsbPicker,
                _ => robotou_core::ScrollbarPart::WorkspacePicker,
            };
            let region =
                robotou_core::ScrollbarRegion::new(part, self.overlay_scrollbar_content.get(), bar);
            self.overlay_scrollbar_drag =
                robotou_core::scrollbar::ScrollDrag::start(region, ev.row);
        } else {
            self.set_overlay_first(bar.page_at(ev.row), bar.position.shown);
        }
        true
    }

    fn overlay_bar_drag(&mut self, row: u16) {
        let (Some(drag), Some(bar)) = (self.overlay_scrollbar_drag, self.overlay_scrollbar) else {
            return;
        };
        let part = match self.mode {
            Mode::HostPicker(_) => robotou_core::ScrollbarPart::HostPicker,
            Mode::Ports(_) => robotou_core::ScrollbarPart::PortPicker,
            Mode::Quark(_) => robotou_core::ScrollbarPart::QuarkPicker,
            Mode::Lsp(_) => robotou_core::ScrollbarPart::LspPicker,
            Mode::HostSessions(_) | Mode::Devices(_) => robotou_core::ScrollbarPart::DevicePicker,
            Mode::Usb(_) => robotou_core::ScrollbarPart::UsbPicker,
            _ => robotou_core::ScrollbarPart::WorkspacePicker,
        };
        let region =
            robotou_core::ScrollbarRegion::new(part, self.overlay_scrollbar_content.get(), bar);
        let Some(first) = drag.first_at(region, row) else {
            self.overlay_scrollbar_drag = None;
            return;
        };
        self.set_overlay_first(first, bar.position.shown);
    }

    fn set_overlay_first(&mut self, first: usize, shown: usize) {
        let wanted = first.saturating_add(shown.saturating_sub(1));
        let forwards = self.forward_rows();
        match &mut self.mode {
            Mode::HostSessions(state) => state.choose(wanted),
            Mode::Devices(state) => state.choose(wanted),
            Mode::Quark(state) => state.choose(wanted),
            Mode::Lsp(state) => state.choose(wanted),
            Mode::Usb(state) => state.choose(wanted),
            Mode::Workspaces(state) => {
                state.choose(wanted);
            }
            Mode::HostPicker(state) => {
                state.selected = wanted.min(state.rows().len().saturating_sub(1));
            }
            Mode::Ports(state) => {
                if let Some(choosing) = &mut state.choosing {
                    choosing.set_selected(wanted);
                } else {
                    let count = crate::ports::rows(state, &forwards).len()
                        + usize::from(state.note.is_some());
                    state.selected = wanted.min(count.saturating_sub(1));
                }
            }
            _ => {}
        }
    }

    /// A click while a picker is open closes it; one on a row picks that row.
    fn click_in_overlay(&mut self, ev: MouseEvent) {
        let area = ui::popup_area(self.screen);
        if let Mode::Quark(state) = &self.mode {
            if state.qr_active() {
                return;
            }
            if let Some((_, _, key)) = state
                .toolbar(area)
                .into_iter()
                .find(|(rect, _, _)| contains(*rect, ev.column, ev.row))
            {
                if self.clicks == 1 {
                    self.handle_quark_key(key);
                }
                return;
            }
        }
        match std::mem::take(&mut self.mode) {
            Mode::HostSessions(state) if state.busy() => self.mode = Mode::HostSessions(state),
            Mode::HostSessions(mut state) if contains(area, ev.column, ev.row) => {
                use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
                let index =
                    ui::popup_row_at(area, state.selected, state.rows().len(), ev.column, ev.row);
                if state.creating() {
                    self.mode = Mode::HostSessions(state);
                    if let Some(i) = index.filter(|&i| i < 2 && self.clicks == 1) {
                        let code = if i == 0 { KeyCode::Enter } else { KeyCode::Esc };
                        if let Mode::HostSessions(form) = &mut self.mode {
                            form.selected = i;
                        }
                        self.host_session_key(KeyEvent::new(code, KeyModifiers::NONE));
                    }
                    return;
                }
                if let Some(i) = index {
                    state.choose(i);
                }
                self.mode = Mode::HostSessions(state);
                if index.is_some() && self.clicks == 2 {
                    self.host_session_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                }
            }
            Mode::Devices(state) if contains(area, ev.column, ev.row) => {
                use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
                let index =
                    ui::popup_row_at(area, state.selected, state.rows().len(), ev.column, ev.row);
                self.mode = Mode::Devices(state);
                if let Some(i) = index.filter(|_| self.clicks == 1) {
                    self.device_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), Some(i));
                }
            }
            Mode::Quark(state) if state.restoring() => self.mode = Mode::Quark(state),
            Mode::Quark(mut state) if contains(area, ev.column, ev.row) => {
                use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
                let index =
                    ui::popup_row_at(area, state.cursor(), state.rows().len(), ev.column, ev.row);
                let code = index.and_then(|i| {
                    if let Some(activate) = state.setup_click(i, self.clicks) {
                        return activate.then_some(KeyCode::Enter);
                    }
                    // A double-click on a backup must not also confirm its move.
                    if (state.previewing_restore() || state.confirming_delete()) && self.clicks > 1
                    {
                        return None;
                    }
                    if state.confirming_delete() && i > 1 {
                        return None;
                    }
                    state.choose(i);
                    let checkbox = ev.column - area.x <= 3;
                    if state.on_backup_row()
                        && (checkbox || ev.modifiers.contains(KeyModifiers::CONTROL))
                    {
                        Some(KeyCode::Char(' '))
                    } else {
                        Some(KeyCode::Enter)
                    }
                });
                self.mode = Mode::Quark(state);
                if let Some(code) = code {
                    self.handle_quark_key(KeyEvent::new(code, KeyModifiers::NONE));
                }
            }
            Mode::Lsp(mut state) if contains(area, ev.column, ev.row) => {
                if let Some(index) =
                    ui::popup_row_at(area, state.selected, state.rows().len(), ev.column, ev.row)
                {
                    state.choose(index);
                }
                self.mode = Mode::Lsp(state);
            }
            Mode::Usb(mut state) if contains(area, ev.column, ev.row) => {
                let row =
                    ui::popup_row_at(area, state.cursor(), state.rows().len(), ev.column, ev.row);
                if let Some(index) = row {
                    state.choose(index);
                }
                self.mode = Mode::Usb(state);
                if row.is_some() && self.clicks == 1 {
                    self.handle_usb_key(ratatui::crossterm::event::KeyCode::Enter.into());
                }
            }
            Mode::Workspaces(state) => self.manager_click(state, ev.column, ev.row, self.clicks),
            Mode::HostPicker(state) => {
                let rows = state.rows();
                let row = ui::popup_row_at(area, state.selected, rows.len(), ev.column, ev.row);
                if let Some(host) = row.map(|i| rows[i].clone()) {
                    let open_workspace = state.open_workspace;
                    self.pick_host(&host, open_workspace);
                }
            }
            popup @ (Mode::Password(_) | Mode::HostKey(_)) => {
                let inside = contains(area, ev.column, ev.row);
                self.mode = popup;
                if !inside {
                    self.give_up_login();
                }
            }
            _ => {}
        }
    }
}
