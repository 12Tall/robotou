//! A short-lived day editor. All data access and confirmation stays with Planner.
use crate::desktop::{
    ime, input,
    paint::{Canvas, Painter},
};
use anyhow::{anyhow, Result};
use chrono::NaiveDate;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{
        Event, KeyCode, KeyModifiers, MouseButton as Button, MouseEvent, MouseEventKind,
    },
    layout::Rect,
    style::{Color, Style},
};
use robotou_core::{i18n::tr, Ctx, Pane};
use std::{num::NonZeroU32, path::PathBuf, sync::Arc};
use winit::{
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{ElementState, Ime, Modifiers, MouseButton, WindowEvent},
    event_loop::ActiveEventLoop,
    window::{Window, WindowId},
};

pub(super) struct Popup {
    window: Arc<Window>,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    painter: Painter,
    pane: Box<dyn Pane>,
    pos: (u16, u16),
    mods: Modifiers,
    compose: ime::Preedit,
    pub date: NaiveDate,
}

impl Popup {
    pub fn new(events: &ActiveEventLoop, date: NaiveDate, root: PathBuf) -> Result<Self> {
        let window = Arc::new(
            events.create_window(
                Window::default_attributes()
                    .with_title(format!("Robotou · {} · {date}", tr("Day agenda")))
                    .with_inner_size(LogicalSize::new(792, 450))
                    .with_min_inner_size(LogicalSize::new(390, 270)),
            )?,
        );
        window.set_ime_allowed(true);
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("{e}"))?;
        let surface =
            softbuffer::Surface::new(&context, window.clone()).map_err(|e| anyhow!("{e}"))?;
        let pane = crate::personal::day_planner(root, date);
        window.request_redraw();
        Ok(Self {
            window,
            surface,
            painter: Painter::new(),
            pane,
            pos: (0, 0),
            mods: Modifiers::default(),
            compose: Default::default(),
            date,
        })
    }
    pub fn busy(&self) -> bool {
        self.pane.wants_esc()
    }
    pub fn focus(&self) {
        self.window.set_minimized(false);
        self.window.focus_window();
    }
    pub fn tick(&mut self) {
        if self.pane.tick() {
            self.window.request_redraw();
        }
    }
    fn cell(&self) -> u16 {
        (self.window.scale_factor() * 9.).round().clamp(6., 36.) as u16
    }
    fn draw(&mut self) -> Result<()> {
        let size = self.window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        let cw = self.cell();
        let ch = cw * 2;
        let area = Rect::new(
            0,
            0,
            (w.get() / cw as u32).clamp(1, 512) as u16,
            (h.get() / ch as u32).clamp(1, 256) as u16,
        );
        let mut grid = Buffer::empty(area);
        let body = Rect::new(0, 0, area.width, area.height.saturating_sub(2));
        if body.height == 0 {
            return Ok(());
        }
        self.pane.render(body, &mut grid, true, &mut vec![]);
        let mut x = 1;
        for (key, label) in self.pane.hints() {
            if x >= area.width {
                break;
            }
            x =
                grid.set_stringn(
                    x,
                    area.height - 2,
                    key,
                    area.width as usize,
                    Style::default().fg(Color::Cyan),
                )
                .0 + 1;
            if x >= area.width {
                break;
            }
            x =
                grid.set_stringn(
                    x,
                    area.height - 2,
                    label,
                    area.width as usize,
                    Style::default().fg(Color::Gray),
                )
                .0 + 2;
        }
        grid.set_string(
            0,
            area.height - 1,
            format!(" Esc  {}", tr("Back")),
            Style::default().fg(Color::LightCyan),
        );
        self.surface.resize(w, h).map_err(|e| anyhow!("{e}"))?;
        let mut frame = self.surface.buffer_mut().map_err(|e| anyhow!("{e}"))?;
        let mut canvas = Canvas::new(&mut frame, w.get() as usize, (cw, ch));
        self.painter.draw_cells(&mut canvas, &grid, |_, _| false);
        if let Some(pos) = robotou_core::caret::position(&grid, body) {
            self.window.set_ime_cursor_area(
                PhysicalPosition::new(pos.x * cw, pos.y * ch),
                PhysicalSize::new(cw, ch),
            );
            self.painter
                .draw_input(&mut canvas, self.compose.layout(pos, area.width));
        }
        self.window.pre_present_notify();
        frame.present().map_err(|e| anyhow!("{e}"))
    }

    fn back(&mut self, ctx: &mut Ctx) -> bool {
        if !self.busy() {
            return true;
        }
        self.pane.handle_key(KeyCode::Esc.into(), ctx);
        self.window.request_redraw();
        false
    }
    pub fn event(&mut self, id: WindowId, event: &WindowEvent) -> bool {
        if self.window.id() != id {
            return false;
        }
        let mut ctx = Ctx::new();
        let mods = input::modifiers(self.mods.state());
        let mut mouse = None;
        match event {
            WindowEvent::RedrawRequested => {
                if let Err(e) = self.draw() {
                    tracing::warn!("Day agenda render: {e}");
                }
                return false;
            }
            WindowEvent::CloseRequested => return self.back(&mut ctx),
            WindowEvent::ModifiersChanged(m) => self.mods = *m,
            WindowEvent::Focused(false) => {
                self.mods = Modifiers::default();
                self.compose.clear();
            }
            WindowEvent::Ime(Ime::Preedit(text, range)) => {
                self.compose = ime::Preedit::new(text.clone(), *range)
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                self.compose.clear();
                self.pane.popup_paste(text, &mut ctx);
            }
            WindowEvent::Ime(Ime::Disabled) => self.compose.clear(),
            WindowEvent::KeyboardInput {
                event: k,
                is_synthetic: false,
                ..
            } if k.state == ElementState::Pressed && self.compose.is_empty() => {
                match input::key(&k.logical_key, k.text.as_deref(), mods, k.repeat) {
                    Some(Event::Key(key)) if key.code == KeyCode::Esc && !k.repeat => {
                        return self.back(&mut ctx)
                    }
                    Some(Event::Key(key))
                        if key.code == KeyCode::Char('v') && mods == KeyModifiers::CONTROL =>
                    {
                        if let Some(value) = robotou_core::clipboard::Clipboard::new().get() {
                            self.pane.popup_paste(&value, &mut ctx);
                        }
                    }
                    Some(Event::Key(key)) => {
                        self.pane.handle_key(key, &mut ctx);
                    }
                    Some(Event::Paste(text)) => {
                        self.pane.popup_paste(&text, &mut ctx);
                    }
                    _ => {}
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let cw = self.cell();
                self.pos = (position.x as u16 / cw, position.y as u16 / (cw * 2));
                return false;
            }
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state: ElementState::Pressed,
                ..
            } => {
                if self.pos.1 + 1 == self.window.inner_size().height as u16 / (self.cell() * 2)
                    && self.pos.0 < 12
                {
                    return self.back(&mut ctx);
                }
                mouse = Some(MouseEventKind::Down(Button::Left));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let dy = match delta {
                    winit::event::MouseScrollDelta::LineDelta(_, dy) => *dy as f64,
                    winit::event::MouseScrollDelta::PixelDelta(p) => p.y,
                };
                mouse = Some(if dy > 0. {
                    MouseEventKind::ScrollUp
                } else {
                    MouseEventKind::ScrollDown
                });
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {}
            _ => return false,
        }
        if let Some(kind) = mouse {
            self.pane.handle_mouse(
                MouseEvent {
                    kind,
                    column: self.pos.0,
                    row: self.pos.1,
                    modifiers: mods,
                },
                &mut ctx,
            );
        }
        self.window.request_redraw();
        false
    }
}
