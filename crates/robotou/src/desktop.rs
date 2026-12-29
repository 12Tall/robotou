//! A CPU-rendered, grid-aligned display. App, Desk and the terminal share one dispatch loop.
mod background;
#[cfg(target_os = "linux")]
pub(crate) use background::choose_file as choose_background;
mod calendar;
mod grid;
mod icons;
mod ime;
mod input;
mod paint;
mod titlebar;
mod tray;

use crate::{
    app::App,
    desk::Desk,
    run::{self, Step},
    ui,
};
use anyhow::{anyhow, Result};
use ratatui::{
    crossterm::event::{Event, MouseButton as Button, MouseEvent, MouseEventKind as Mouse},
    Terminal,
};
use robotou_core::graphics;
use std::{
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{ElementState, Ime, Modifiers, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    window::{Window, WindowId},
};

const TICK: Duration = Duration::from_millis(50);

pub(super) fn wanted() -> bool {
    match std::env::var("ROBOTOU_DISPLAY").as_deref() {
        Ok("tui") => false,
        Ok("gui") => true,
        _ => {
            #[cfg(target_os = "linux")]
            {
                ["DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
                    .iter()
                    .any(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()))
            }
            #[cfg(not(target_os = "linux"))]
            {
                std::env::var_os("SSH_CONNECTION").is_none()
            }
        }
    }
}

pub(super) fn run(app: &mut App, desk: &mut Desk) -> Result<()> {
    let events = EventLoop::new()?;
    desk.sync(app);
    let config = crate::persist::user_config_text()
        .parse::<toml::Table>()
        .unwrap_or_default();
    let desktop = config.get("desktop");
    let tray_enabled = desktop
        .and_then(|t| t.get("tray"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    let mut state = Desktop {
        app,
        desk,
        background: background::Background::new(),
        point: (0, 0),
        window: None,
        tray: None,
        indicator: Default::default(),
        tray_enabled,
        integrated: cfg!(any(target_os = "linux", windows, target_os = "macos"))
            && desktop
                .and_then(|t| t.get("integrated_titlebar"))
                .and_then(toml::Value::as_bool)
                .unwrap_or(true),
        calendar: desktop
            .and_then(|t| t.get("calendar_wallpaper"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(true)
            .then(calendar::Wallpaper::default),
        hidden: false,
        last_size: None,
        modifiers: Modifiers::default(),
        held: None,
        pos: (0, 0),
        pointer_y: 0,
        press_y: 0,
        scroll: input::Wheel::default(),
        next: Instant::now() + TICK,
        compose: ime::Preedit::default(),
        error: None,
        zoom: 1.0,
    };
    let result = events.run_app(&mut state);
    graphics::set_cell_size(None);
    result?;
    state.error.map_or(Ok(()), Err)
}

struct View {
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    window: Arc<Window>,
    terminal: Terminal<grid::Grid>,
    painter: paint::Painter,
    title: String,
    bar: Option<titlebar::Bar>,
}
impl View {
    fn new(
        events: &ActiveEventLoop,
        last_size: Option<PhysicalSize<u32>>,
        integrated: bool,
    ) -> Result<Self> {
        let icon = image::load_from_memory(include_bytes!("../../../assets/icon/robotou-48.png"))
            .ok()
            .and_then(|img| {
                winit::window::Icon::from_rgba(img.to_rgba8().into_raw(), img.width(), img.height())
                    .ok()
            });
        let attributes = Window::default_attributes();
        // Ask AppKit for the unmodified letter before Option can start a
        // dead-key composition. Keep the right Option for text entry.
        #[cfg(target_os = "macos")]
        let attributes = winit::platform::macos::WindowAttributesExtMacOS::with_option_as_alt(
            attributes,
            winit::platform::macos::OptionAsAlt::OnlyLeft,
        );
        // winit shares this name between X11 WM_CLASS and Wayland app_id.
        #[cfg(target_os = "linux")]
        let attributes = winit::platform::wayland::WindowAttributesExtWayland::with_name(
            attributes, "robotou", "robotou",
        );
        let window = Arc::new(
            events.create_window(
                attributes
                    .with_title("robotou")
                    .with_decorations(!integrated)
                    .with_window_icon(icon)
                    .with_inner_size(
                        last_size
                            .map(winit::dpi::Size::Physical)
                            .unwrap_or_else(|| LogicalSize::new(1280, 800).into()),
                    )
                    .with_min_inner_size(LogicalSize::new(360, 240)),
            )?,
        );
        window.set_ime_allowed(true);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("{e}"))?;
        let surface =
            softbuffer::Surface::new(&context, window.clone()).map_err(|e| anyhow!("{e}"))?;
        let terminal = Terminal::new(grid::Grid {
            size: ratatui::layout::Size::new(1, 1),
            ..Default::default()
        })?;
        let painter = paint::Painter::new();
        Ok(Self {
            surface,
            window,
            terminal,
            painter,
            title: String::new(),
            bar: integrated.then(titlebar::Bar::default),
        })
    }
    fn draw(
        &mut self,
        app: &mut App,
        compose: &ime::Preedit,
        zoom: f64,
        background: &mut background::Background,
    ) -> Result<()> {
        #[cfg(target_os = "linux")]
        if app.fullscreen_preview() != self.window.fullscreen().is_some() {
            self.window.set_fullscreen(
                app.fullscreen_preview()
                    .then_some(winit::window::Fullscreen::Borderless(None)),
            );
        }
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        let name = crate::workspace_title(&app.workspace_place());
        let title = format!("robotou — {name}");
        if self.title != title {
            self.window.set_title(&title);
            self.title = title;
        }
        let cw = (9. * self.window.scale_factor() * zoom)
            .round()
            .clamp(6., 36.) as u16;
        let ch = cw * 2;
        let cell = (cw, ch);
        graphics::set_cell_size(Some(cell));
        let cols = (w.get() / u32::from(cw)).clamp(1, 1024) as u16;
        let mut titlebar = self.bar.as_mut().map(|bar| {
            let buttons = bar.layout(
                w.get() as usize,
                cell,
                self.window.scale_factor(),
                background.heart(),
            );
            ui::WindowTitle {
                name: &name,
                buttons,
                drag: 0..cols.saturating_sub(buttons),
            }
        });
        let padding = self
            .bar
            .as_ref()
            .map_or(0, |b| b.padding.min(h.get() as usize - 1));
        let rows = ((h.get() - padding as u32) / u32::from(ch)).clamp(1, 512) as u16;
        self.terminal.backend_mut().size = ratatui::layout::Size::new(cols, rows);
        app.image_display = crate::preview::inline::graphics::Display {
            cell,
            protocol: crate::preview::inline::graphics::Protocol::Desktop,
        };
        let caret = self.terminal.backend().cursor.clone();
        let (result, scene) = graphics::capture(|| {
            self.terminal
                .draw(|f| ui::render_window(f, app, titlebar.as_mut()))
        });
        let grid = result?.buffer;
        app.position_markdown(&self.window, cell, padding as u16);
        let cursor = caret.get().map(|pos| compose.layout(pos, cols));
        if let Some(layout) = &cursor {
            let c = layout.anchor;
            self.window.set_ime_cursor_area(
                PhysicalPosition::new(
                    u32::from(c.x) * cw as u32,
                    u32::from(c.y) * ch as u32 + padding as u32,
                ),
                PhysicalSize::new(cw as u32, ch as u32),
            );
        }
        self.surface.resize(w, h).map_err(|e| anyhow!("{e}"))?;
        let mut frame = self.surface.buffer_mut().map_err(|e| anyhow!("{e}"))?;
        self.painter.draw(
            paint::Canvas::new(
                &mut frame[padding * w.get() as usize..],
                w.get() as usize,
                cell,
            )
            .with_background(background.pixels(w.get() as usize, h.get() as usize - padding)),
            grid,
            app,
            scene,
            cursor,
        );
        if let (Some(bar), Some(title)) = (&mut self.bar, titlebar) {
            bar.paint(&mut frame, cell, title.drag);
        }
        #[cfg(target_os = "linux")]
        app.paint_markdown(&mut frame, w.get() as usize);
        background.draw_panel(
            &mut self.painter,
            &mut frame[padding * w.get() as usize..],
            w.get() as usize,
            cw,
        );
        if let Some(bar) = &self.bar {
            bar.background_tip(&mut self.painter, &mut frame, cell);
        }
        self.window.pre_present_notify();
        frame.present().map_err(|e| anyhow!("{e}"))?;
        static FIRST_FRAME: std::sync::Once = std::sync::Once::new();
        FIRST_FRAME.call_once(|| tracing::info!("desktop frame presented: {cols}x{rows}"));
        Ok(())
    }
}

struct Desktop<'a> {
    app: &'a mut App,
    desk: &'a mut Desk,
    window: Option<View>,
    background: background::Background,
    point: (usize, usize),
    tray: Option<tray::Tray>,
    indicator: tray::Indicator,
    tray_enabled: bool,
    integrated: bool,
    calendar: Option<calendar::Wallpaper>,
    hidden: bool,
    last_size: Option<PhysicalSize<u32>>,
    modifiers: Modifiers,
    held: Option<Button>,
    pos: (u16, u16),
    pointer_y: i32,
    press_y: i32,
    scroll: input::Wheel,
    next: Instant,
    compose: ime::Preedit,
    error: Option<anyhow::Error>,
    zoom: f64,
}
impl Desktop<'_> {
    fn show(&mut self, events: &ActiveEventLoop) {
        if self.window.is_none() {
            match View::new(events, self.last_size, self.integrated) {
                Ok(view) => self.window = Some(view),
                Err(e) => return self.fail(events, e),
            }
        }
        self.hidden = false;
        if let Some(view) = &self.window {
            if self.app.markdown_window.upgrade().is_some() {
                view.window.set_visible(true);
            }
            view.window.set_minimized(false);
            view.window.focus_window();
            view.window.request_redraw();
        }
    }

    fn close(&mut self, events: &ActiveEventLoop) {
        self.background.close();
        if !self.tray.as_mut().is_some_and(tray::Tray::available) {
            return self.quit(events);
        }
        // Dropping the surface works on Wayland too, where set_visible(false)
        // is unsupported. Keep the App, unsaved buffers and running PTYs.
        self.held = None;
        self.compose.clear();
        self.modifiers = Modifiers::default();
        self.scroll = input::Wheel::default();
        self.app.set_application_focused(false);
        for pane in self.app.panes.values_mut() {
            if matches!(
                pane.kind(),
                robotou_core::PaneKind::Preview
                    | robotou_core::PaneKind::Editor
                    | robotou_core::PaneKind::Mail
            ) || matches!(pane.kind(), robotou_core::PaneKind::Addon { addon, .. } if addon.as_str() == "memo")
            {
                pane.set_preview_visible(false);
            }
        }
        if self.desk.has_markdown_window(self.app) && !self.app.markdown_wayland() {
            if let Some(view) = &self.window {
                view.window.set_visible(false);
            }
            self.hidden = true;
            return;
        }
        #[cfg(target_os = "linux")]
        {
            self.app.markdown_parent = None;
        }
        if let Some(view) = self.window.take() {
            let size = view.window.inner_size();
            if size.width > 0 && size.height > 0 {
                self.last_size = Some(size);
            }
        }
        self.hidden = true;
    }

    fn quit(&mut self, events: &ActiveEventLoop) {
        // A repeated tray click must never answer an existing confirmation.
        if matches!(
            self.app.mode,
            crate::modes::Mode::Confirm(_) | crate::modes::Mode::TransferConfirm(_)
        ) {
            self.invalidate();
            return;
        }
        self.desk.request_exit(self.app);
        self.send(events, None);
        self.invalidate()
    }

    fn invalidate(&self) {
        if let Some(v) = &self.window {
            v.window.request_redraw();
        }
    }
    fn send(&mut self, events: &ActiveEventLoop, event: Option<Event>) {
        if event
            .as_ref()
            .is_some_and(|e| self.background.input(e, self.point))
        {
            self.invalidate();
            return;
        }
        #[cfg(target_os = "linux")]
        if event.as_ref().is_some_and(|e| self.app.markdown_input(e)) {
            self.invalidate();
            return;
        }
        match run::advance(self.app, self.desk, event) {
            Step::Exit => events.exit(),
            Step::Switch => {
                self.held = None;
                self.scroll = input::Wheel::default();
                self.compose.clear();
                self.invalidate();
            }
            Step::Tick(true) => self.invalidate(),
            Step::Tick(false) => {}
        }
        if std::mem::take(&mut self.app.background_requested) {
            self.background.open();
            self.invalidate();
        }
    }
    fn mouse(&mut self, events: &ActiveEventLoop, kind: Mouse) {
        self.send(
            events,
            Some(Event::Mouse(MouseEvent {
                kind,
                column: self.pos.0,
                row: self.pos.1,
                modifiers: input::modifiers(self.modifiers.state()),
            })),
        )
    }
    fn fail(&mut self, events: &ActiveEventLoop, error: anyhow::Error) {
        self.error = Some(error);
        events.exit()
    }
}

impl ApplicationHandler for Desktop<'_> {
    fn resumed(&mut self, events: &ActiveEventLoop) {
        if !self.hidden {
            self.show(events);
        }
        if self.tray_enabled && self.tray.is_none() {
            self.tray = tray::Tray::start();
        }
    }
    fn window_event(&mut self, events: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if let Some(calendar) = &mut self.calendar {
            calendar.event(events, id, &event);
        }
        let Some(v) = &mut self.window else { return };
        if v.window.id() != id {
            return;
        }
        match event {
            WindowEvent::CloseRequested => self.close(events),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => self.invalidate(),
            WindowEvent::DroppedFile(path) => {
                if self.background.drop_file(path) {
                    self.invalidate();
                }
            }
            WindowEvent::RedrawRequested => {
                if let Err(e) = v.draw(self.app, &self.compose, self.zoom, &mut self.background) {
                    self.fail(events, e)
                }
            }
            WindowEvent::Focused(on) => {
                if !on {
                    if let Some(bar) = &mut v.bar {
                        bar.reset(&v.window);
                    }
                }
                self.held = None;
                self.app.scrollbar_drag = None;
                self.scroll = input::Wheel::default();
                self.compose.clear();
                self.modifiers = Modifiers::default();
                self.send(
                    events,
                    Some(if on {
                        Event::FocusGained
                    } else {
                        Event::FocusLost
                    }),
                )
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m,
            WindowEvent::KeyboardInput {
                event: k,
                is_synthetic: false,
                ..
            } if k.state == ElementState::Pressed && self.compose.is_empty() => {
                let m = self.modifiers.state();
                let command = cfg!(target_os = "macos") && m.super_key();
                let mods = if cfg!(target_os = "macos") {
                    use winit::keyboard::ModifiersKeyState::Pressed;
                    let right_option = self.modifiers.ralt_state() == Pressed
                        && self.modifiers.lalt_state() != Pressed;
                    let Some(mods) = input::mac_modifiers(&k.logical_key, m, right_option) else {
                        return;
                    };
                    mods
                } else {
                    input::modifiers(m)
                };
                let Some(mut event) = input::key(&k.logical_key, k.text.as_deref(), mods, k.repeat)
                else {
                    return;
                };
                if command && !self.app.prefix.pending {
                    if let Event::Key(key) = &mut event {
                        input::mac_tab_key(
                            key,
                            &self.app.keymap,
                            self.app.focused_kind().context(),
                        );
                    }
                }
                let primary = command || (!cfg!(target_os = "macos") && m.control_key());
                let action = match &mut event {
                    Event::Key(key) if primary => input::shortcut(
                        key,
                        &self.app.keymap,
                        self.app.focused_kind().context(),
                        command,
                        self.app.prefix.pending,
                    ),
                    _ => None,
                };
                use input::Shortcut;
                match action {
                    None => return self.send(events, Some(event)),
                    Some(Shortcut::Larger) => self.zoom = (self.zoom + 0.125).min(3.),
                    Some(Shortcut::Smaller) => self.zoom = (self.zoom - 0.125).max(0.75),
                    Some(Shortcut::Reset) => self.zoom = 1.,
                    Some(Shortcut::Paste) => {
                        if k.repeat {
                            return;
                        }
                        if let Some(text) = robotou_core::clipboard::Clipboard::new().get() {
                            self.send(events, Some(Event::Paste(text)));
                        }
                        return;
                    }
                }
                self.invalidate()
            }
            WindowEvent::Ime(Ime::Preedit(text, range)) => {
                self.compose = ime::Preedit::new(text, range);
                self.invalidate()
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                self.compose.clear();
                if !text.is_empty() {
                    self.send(events, Some(Event::Paste(text)))
                }
                self.invalidate()
            }
            WindowEvent::Ime(Ime::Disabled) => {
                self.compose.clear();
                self.invalidate()
            }
            WindowEvent::CursorLeft { .. } => {
                if let Some(bar) = &mut v.bar {
                    bar.reset(&v.window);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                #[cfg(target_os = "linux")]
                {
                    self.app.markdown_pointer = (position.x as u16, position.y as u16);
                }
                let Some((cw, ch)) = graphics::cell_size() else {
                    return;
                };
                let y = position.y - v.bar.as_ref().map_or(0, |bar| bar.padding) as f64;
                self.point = (position.x.max(0.) as usize, y.max(0.) as usize);
                let pos = ((position.x / cw as f64) as u16, (y / ch as f64) as u16);
                if let Some(bar) = &mut v.bar {
                    // A full-width Git dock shares its last column with the resize
                    // margin. The entire visible track must accept the press.
                    let on_track = self.app.bar_at(self.app.docks.git, pos.0, pos.1).is_some();
                    if bar.motion(&v.window, position, self.held.is_some() || on_track) {
                        return;
                    }
                }
                self.pointer_y = y.floor() as i32;
                if self.held == Some(Button::Left)
                    && self
                        .app
                        .drag_git_scrollbar(self.pointer_y.saturating_sub(self.press_y), ch)
                {
                    self.pos = pos;
                    self.invalidate();
                    return;
                }
                if self.pos != pos {
                    self.pos = pos;
                    self.mouse(events, self.held.map_or(Mouse::Moved, Mouse::Drag))
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(bar) = &mut v.bar {
                    let (handled, action) = bar.click(&v.window, button, state);
                    if handled {
                        match action {
                            Some(titlebar::Action::Dislike(index)) => {
                                self.background.exclude_visible(index);
                                v.window.request_redraw();
                            }
                            Some(titlebar::Action::Like(index)) => {
                                self.background.like_visible(index);
                                v.window.request_redraw();
                            }
                            Some(titlebar::Action::Close) => self.close(events),
                            Some(titlebar::Action::Minimize) => v.window.set_minimized(true),
                            Some(titlebar::Action::Maximize) => {
                                v.window.set_maximized(!v.window.is_maximized())
                            }
                            None => {}
                        }
                        return;
                    }
                }
                let b = match button {
                    MouseButton::Left => Button::Left,
                    MouseButton::Middle => Button::Middle,
                    MouseButton::Right => Button::Right,
                    _ => return,
                };
                if state == ElementState::Pressed {
                    self.press_y = self.pointer_y;
                    self.held = Some(b);
                    self.app.scrollbar_press =
                        graphics::cell_size().map(|(_, ch)| (self.press_y.max(0) as usize, ch));
                    self.mouse(events, Mouse::Down(b));
                    self.app.scrollbar_press = None;
                } else {
                    self.held = None;
                    self.mouse(events, Mouse::Up(b))
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                if v.bar.as_ref().is_some_and(titlebar::Bar::captures_pointer) {
                    return;
                }
                let cell = graphics::cell_size().unwrap_or((9, 18));
                let workspace = self.app.desk.id;
                for direction in self.scroll.events(delta, cell) {
                    self.mouse(events, direction);
                    if events.exiting() || workspace != self.app.desk.id {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    fn about_to_wait(&mut self, events: &ActiveEventLoop) {
        if Instant::now() >= self.next {
            // WebKit queues asynchronous destruction after the last editor
            // closes. Pump once per desktop tick, even with no open views.
            #[cfg(target_os = "linux")]
            if gtk::is_initialized_main_thread() {
                for _ in 0..32 {
                    if !gtk::events_pending() {
                        break;
                    }
                    gtk::main_iteration_do(false);
                }
            }
            self.send(events, None);
            if events.exiting() {
                return;
            }
            if let Some(calendar) = &mut self.calendar {
                calendar.tick(events, self.window.as_mut().map(|v| &mut v.painter));
                let settings = std::mem::take(&mut calendar.request_settings);
                if calendar.take_calendar_request() || settings {
                    self.show(events);
                    if matches!(self.app.mode, crate::modes::Mode::Normal)
                        && self.app.allow_leave_focused()
                    {
                        if settings {
                            self.app
                                .run_command("settings.show", vec!["desktop.world_clocks".into()]);
                        } else {
                            self.app.run_command("calendar.open", vec![]);
                        }
                    } else {
                        self.app.notify(robotou_core::t!(
                            "Finish the open dialog before opening Calendar."
                        ));
                    }
                }
            }
            if let Some(tray) = &mut self.tray {
                self.indicator
                    .update(tray, self.desk.tray_notices(self.app), Instant::now());
            }
            let action = self.tray.as_ref().and_then(tray::Tray::poll);
            let lost = self.hidden && !self.tray.as_mut().is_some_and(tray::Tray::available);
            if std::mem::take(&mut self.desk.activate_window) || action.is_some() || lost {
                self.show(events);
                if !events.exiting() {
                    match action {
                        Some(tray::Action::Quit) => self.quit(events),
                        Some(tray::Action::Notifications) => {
                            self.background.close();
                            self.desk.open_tray_notifications(self.app);
                            self.invalidate();
                        }
                        _ => {}
                    }
                }
            }
            let visible = !self.hidden
                && self
                    .window
                    .as_ref()
                    .is_some_and(|v| v.window.is_minimized() != Some(true));
            if self.background.tick(
                visible,
                self.app.application_focused()
                    && matches!(self.app.mode, crate::modes::Mode::Normal)
                    && self.app.modal.is_none()
                    && self.app.inline_image.is_none(),
            ) {
                self.invalidate();
            }
            self.next = Instant::now() + TICK;
        }
        events.set_control_flow(ControlFlow::WaitUntil(self.next))
    }
}
