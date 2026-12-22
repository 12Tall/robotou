//! A desktop layer has no xdg-toplevel role. Do not create a floating fallback
//! when the compositor does not offer layer-shell.
use super::{fit_size, Size, MARGIN};
use anyhow::Result;
use std::{
    io::{ErrorKind, Write},
    os::fd::AsFd,
};
use wayland_client::{
    backend::WaylandError,
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_buffer, wl_compositor, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface},
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1 as fractional,
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1 as shell, zwlr_layer_surface_v1 as layer,
};
use winit::event_loop::ActiveEventLoop;

#[derive(Default)]
struct State {
    logical: Option<Size>,
    scale: Option<u32>,
    fractional: Option<u32>,
    remeasure: bool,
    closed: bool,
    dirty: bool,
}

impl State {
    fn configure(&mut self, width: u32, height: u32) {
        // Until we attach a buffer, every configure is a work-area measurement.
        // A burst of scale changes can deliver several in a single dispatch.
        if self.logical.is_none() || self.dirty {
            self.logical = Some(fit_size(
                if width == 0 { super::WIDTH } else { width },
                if height == 0 { super::HEIGHT } else { height },
                1.0,
            ));
            self.dirty = true;
        }
    }

    fn needs_measurement(&mut self) -> bool {
        // Asking again while already measuring may not produce another configure.
        // In that case commit the newest response before requesting any resize.
        std::mem::take(&mut self.remeasure) && !self.dirty && self.logical.take().is_some()
    }
}

pub(super) struct Layer {
    queue: EventQueue<State>,
    state: State,
    surface: wl_surface::WlSurface,
    shm: wl_shm::WlShm,
    role: layer::ZwlrLayerSurfaceV1,
    outputs: Vec<(Size, u32)>,
    viewport: Option<WpViewport>,
}
impl Layer {
    pub(super) fn new(events: &ActiveEventLoop) -> Result<Self> {
        let connection = Connection::connect_to_env()?;
        let (globals, queue) = registry_queue_init::<State>(&connection)?;
        let q = &queue.handle();
        let compositor: wl_compositor::WlCompositor = globals.bind(q, 1..=6, ())?;
        let shm = globals.bind(q, 1..=1, ())?;
        let shell: shell::ZwlrLayerShellV1 = globals.bind(q, 1..=4, ())?;
        let surface = compositor.create_surface(q, ());
        let role = shell.get_layer_surface(
            &surface,
            None,
            shell::Layer::Bottom,
            "robotou-calendar".into(),
            q,
            (),
        );
        let viewport = match (
            globals.bind::<WpFractionalScaleManagerV1, _, _>(q, 1..=1, ()),
            globals.bind::<WpViewporter, _, _>(q, 1..=1, ()),
        ) {
            (Ok(manager), Ok(viewporter)) => {
                manager.get_fractional_scale(&surface, q, ());
                Some(viewporter.get_viewport(&surface, q, ()))
            }
            _ => None,
        };
        measure(&role);
        role.set_keyboard_interactivity(layer::KeyboardInteractivity::None);
        let empty = compositor.create_region(q, ());
        surface.set_input_region(Some(&empty));
        empty.destroy();
        surface.commit();
        queue.flush()?;
        Ok(Self {
            queue,
            state: State::default(),
            surface,
            shm,
            role,
            viewport,
            outputs: outputs(events),
        })
    }
    pub(super) fn prepare(
        &mut self,
        events: &ActiveEventLoop,
        check: bool,
    ) -> Result<Option<Size>> {
        if check {
            let current = outputs(events);
            if self.outputs != current {
                self.outputs = current;
                self.state.remeasure = true;
            }
        }
        if let Some(read) = self.queue.prepare_read() {
            match read.read() {
                Ok(_) => (),
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => (),
                Err(e) => return Err(e.into()),
            }
        }
        self.queue.dispatch_pending(&mut self.state)?;
        if self.state.closed {
            *self = Self::new(events)?;
            return Ok(None);
        }
        if self.state.needs_measurement() {
            measure(&self.role);
            self.surface.commit();
        }
        self.queue.flush()?;
        if let (Some(_), Some(factor)) = (&self.viewport, self.state.fractional) {
            // wp_fractional_scale_v1 expresses the preferred scale in 120ths.
            let physical = |n: u32| ((n * factor.clamp(1, 360) + 60) / 120).max(1);
            return Ok(self
                .state
                .logical
                .map(|s| Size::new(physical(s.width), physical(s.height))));
        }
        let scale = if self.surface.version() >= 3 && self.viewport.is_none() {
            self.state
                .scale
                .or_else(|| self.outputs.first().map(|o| o.1))
                .unwrap_or(1)
                .clamp(1, 3)
        } else {
            1
        };
        Ok(self
            .state
            .logical
            .map(|s| Size::new(s.width * scale, s.height * scale)))
    }
    pub(super) fn present(&mut self, pixels: &[u32], size: Size, changed: bool) -> Result<()> {
        if changed || self.state.dirty {
            let Some(logical) = self.state.logical else {
                return Ok(());
            };
            if let Some(viewport) = &self.viewport {
                viewport.set_destination(logical.width as i32, logical.height as i32);
            } else if self.surface.version() >= 3 {
                self.surface
                    .set_buffer_scale((size.width / logical.width) as i32);
            }
            self.role.set_size(logical.width, logical.height);
            self.role
                .set_anchor(layer::Anchor::Bottom | layer::Anchor::Right);
            self.role.set_margin(0, MARGIN, MARGIN, 0);
            let q = &self.queue.handle();
            // A fresh anonymous buffer only on changed snapshots. Never rewrite
            // storage still being sampled by the compositor.
            let mut file = tempfile::tempfile()?;
            // Bound scratch memory even at 3x scale.
            let mut bytes = [0u8; 16384];
            for chunk in pixels.chunks(bytes.len() / 4) {
                for (dst, pixel) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(chunk) {
                    dst.copy_from_slice(&pixel.to_ne_bytes());
                }
                file.write_all(&bytes[..chunk.len() * 4])?;
            }
            let pool =
                self.shm
                    .create_pool(file.as_fd(), std::mem::size_of_val(pixels) as i32, q, ());
            let buffer = pool.create_buffer(
                0,
                size.width as i32,
                size.height as i32,
                size.width as i32 * 4,
                wl_shm::Format::Argb8888,
                q,
                (),
            );
            pool.destroy();
            self.surface.attach(Some(&buffer), 0, 0);
            self.surface
                .damage(0, 0, logical.width as i32, logical.height as i32);
            self.surface.commit();
            buffer.destroy();
            self.state.dirty = false;
        }
        self.queue.flush()?;
        Ok(())
    }
}

impl Dispatch<layer::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        role: &layer::ZwlrLayerSurfaceV1,
        event: layer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            layer::Event::Configure {
                serial,
                width,
                height,
            } => {
                role.ack_configure(serial);
                state.configure(width, height);
            }
            layer::Event::Closed => state.closed = true,
            _ => (),
        }
    }
}
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
// Ask the compositor for the usable logical area (including panels) without
// allocating a fullscreen buffer. Only ever attach the fitted calendar.
fn measure(role: &layer::ZwlrLayerSurfaceV1) {
    role.set_size(0, 0);
    role.set_anchor(layer::Anchor::all());
    role.set_margin(MARGIN, MARGIN, MARGIN, MARGIN);
}
impl Dispatch<fractional::WpFractionalScaleV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &fractional::WpFractionalScaleV1,
        event: fractional::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let fractional::Event::PreferredScale { scale } = event {
            state.remeasure |= state
                .fractional
                .replace(scale)
                .is_some_and(|old| old != scale);
        }
    }
}
delegate_noop!(State: ignore WpFractionalScaleManagerV1);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);
delegate_noop!(State: ignore wl_compositor::WlCompositor);
fn outputs(events: &ActiveEventLoop) -> Vec<(Size, u32)> {
    events
        .available_monitors()
        .map(|m| (m.size(), m.scale_factor() as u32))
        .collect()
}

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::PreferredBufferScale { factor } = event {
            state.scale = Some(factor.max(1) as u32);
        }
    }
}
delegate_noop!(State: ignore wl_region::WlRegion);
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore shell::ZwlrLayerShellV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_scale_changes_commit_the_latest_work_area_once() {
        let mut state = State::default();
        state.configure(1064, 632);
        assert_eq!(state.logical, Some(Size::new(334, 438)));
        state.dirty = false; // first buffer committed
        state.remeasure = true;
        assert!(state.needs_measurement());
        assert_eq!(state.logical, None);

        // The compositor can batch configure, preferred_scale, configure.
        state.configure(1064, 632);
        state.remeasure = true;
        state.configure(656, 386);
        assert!(!state.needs_measurement());
        assert!(state.dirty);
        assert_eq!(state.logical, Some(Size::new(294, 386)));

        state.dirty = false;
        state.configure(294, 386); // acknowledgement of the fitted size
        assert!(!state.dirty);
        assert!(!state.needs_measurement());
        state.remeasure = true;
        assert!(state.needs_measurement());
        state.configure(1336, 796);
        assert_eq!(state.logical, Some(Size::new(334, 438)));
    }
}
