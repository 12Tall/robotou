use super::{fit_size, Size, MARGIN};
use anyhow::{anyhow, Context, Result};
use std::{num::NonZeroU32, sync::Arc};
use winit::{
    dpi::PhysicalPosition,
    event::WindowEvent,
    event_loop::ActiveEventLoop,
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::{Window as Native, WindowId, WindowLevel},
};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Placement {
    position: PhysicalPosition<i32>,
    size: Size,
}

#[derive(Clone, Copy)]
struct Bounds {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

impl Bounds {
    fn intersect(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self
            .x
            .saturating_add_unsigned(self.w)
            .min(other.x.saturating_add_unsigned(other.w));
        let bottom = self
            .y
            .saturating_add_unsigned(self.h)
            .min(other.y.saturating_add_unsigned(other.h));
        (right > x && bottom > y).then(|| Self {
            x,
            y,
            w: right.abs_diff(x),
            h: bottom.abs_diff(y),
        })
    }
    fn fit(self, scale: f64) -> Placement {
        let margin = (MARGIN as u32)
            .min(self.w.saturating_sub(1) / 2)
            .min(self.h.saturating_sub(1) / 2);
        let size = fit_size(self.w - 2 * margin, self.h - 2 * margin, scale);
        Placement {
            position: PhysicalPosition::new(
                self.x.saturating_add_unsigned(self.w - size.width - margin),
                self.y
                    .saturating_add_unsigned(self.h - size.height - margin),
            ),
            size,
        }
    }
}

fn placement(events: &ActiveEventLoop, work: Option<Bounds>) -> Option<Placement> {
    let monitor = events
        .primary_monitor()
        .or_else(|| events.available_monitors().next())?;
    let origin = monitor.position();
    let size = monitor.size();
    if size.width == 0 || size.height == 0 {
        return None;
    }
    let display = Bounds {
        x: origin.x,
        y: origin.y,
        w: size.width,
        h: size.height,
    };
    Some(
        work.and_then(|area| display.intersect(area))
            .unwrap_or(display)
            .fit(monitor.scale_factor()),
    )
}

pub(super) struct Window {
    surface: softbuffer::Surface<Arc<Native>, Arc<Native>>,
    window: Arc<Native>,
    pointer: PhysicalPosition<f64>,
    ctrl: bool,
    repaint: bool,
    shown: bool,
    placement: Placement,
    #[cfg(target_os = "linux")]
    work: x11::WorkArea,
}

impl Window {
    pub(super) fn new(events: &ActiveEventLoop) -> Result<Self> {
        #[cfg(target_os = "linux")]
        let mut work = x11::WorkArea::connect()?;
        #[cfg(target_os = "linux")]
        let bounds = work.current()?;
        #[cfg(not(target_os = "linux"))]
        let bounds = work_area(events);
        let initial = placement(events, bounds).context("no primary display")?;
        let attrs = Native::default_attributes()
            .with_title("Robotou Calendar")
            .with_visible(false)
            .with_active(false)
            .with_decorations(false)
            .with_resizable(false)
            .with_window_level(WindowLevel::AlwaysOnBottom)
            .with_position(initial.position)
            .with_inner_size(initial.size)
            .with_transparent(true);
        #[cfg(target_os = "linux")]
        let attrs = {
            use winit::platform::x11::{WindowAttributesExtX11, WindowType};
            attrs.with_x11_window_type(vec![WindowType::Normal])
        };
        #[cfg(windows)]
        let attrs =
            winit::platform::windows::WindowAttributesExtWindows::with_skip_taskbar(attrs, true);
        #[cfg(target_os = "macos")]
        let attrs = winit::platform::macos::WindowAttributesExtMacOS::with_has_shadow(attrs, false);
        let window = Arc::new(events.create_window(attrs)?);
        #[cfg(target_os = "linux")]
        work.grid_input(&window, initial.size)?;
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("{e}"))?;
        let surface =
            softbuffer::Surface::new(&context, window.clone()).map_err(|e| anyhow!("{e}"))?;
        Ok(Self {
            window,
            surface,
            pointer: PhysicalPosition::new(0., 0.),
            ctrl: false,
            repaint: true,
            shown: false,
            placement: initial,
            #[cfg(target_os = "linux")]
            work,
        })
    }
    pub(super) fn event(&mut self, id: WindowId, event: &WindowEvent) -> Option<super::Click> {
        if id != self.window.id() {
            return None;
        }
        match event {
            WindowEvent::CursorMoved { position, .. } => self.pointer = *position,
            WindowEvent::Focused(false) => self.ctrl = false,
            WindowEvent::ModifiersChanged(mods) => self.ctrl = mods.state().control_key(),
            WindowEvent::MouseInput {
                state: winit::event::ElementState::Pressed,
                button: winit::event::MouseButton::Left,
                ..
            } => {
                #[cfg(target_os = "linux")]
                let ctrl = self.ctrl || self.work.control();
                #[cfg(not(target_os = "linux"))]
                let ctrl = self.ctrl;
                return Some(super::Click {
                    size: self.placement.size,
                    x: self.pointer.x,
                    y: self.pointer.y,
                    ctrl,
                    at: std::time::Instant::now(),
                });
            }
            _ => {}
        }
        if id == self.window.id()
            && matches!(
                event,
                WindowEvent::RedrawRequested
                    | WindowEvent::Resized(_)
                    | WindowEvent::ScaleFactorChanged { .. }
            )
        {
            self.repaint = true;
        }
        None
    }

    pub(super) fn prepare(
        &mut self,
        events: &ActiveEventLoop,
        check: bool,
    ) -> Result<Option<Size>> {
        if check {
            #[cfg(target_os = "linux")]
            let area = {
                if self.shown {
                    self.work.keep_above_desktop(&self.window);
                }
                self.work.current()?
            };
            #[cfg(not(target_os = "linux"))]
            let area = work_area(events);
            if let Some(next) = placement(events, area) {
                if next != self.placement {
                    if next.size != self.placement.size {
                        let _ = self.window.request_inner_size(next.size);
                        #[cfg(target_os = "linux")]
                        self.work.grid_input(&self.window, next.size)?;
                    }
                    #[cfg(not(windows))]
                    self.window.set_outer_position(next.position);
                    #[cfg(windows)]
                    position_window(&self.window, next.position)?;
                    self.placement = next;
                    self.repaint = true;
                }
            }
        }
        if !self.repaint {
            return Ok(Some(self.placement.size));
        }
        // While a resize request is in flight, wait for the native resize event.
        let size = self.window.inner_size();
        Ok((size == self.placement.size).then_some(size))
    }

    pub(super) fn present(&mut self, pixels: &[u32], size: Size, changed: bool) -> Result<()> {
        if !(changed || self.repaint) {
            return Ok(());
        }
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        self.surface.resize(w, h).map_err(|e| anyhow!("{e}"))?;
        let mut frame = self.surface.buffer_mut().map_err(|e| anyhow!("{e}"))?;
        frame.copy_from_slice(pixels);
        frame.present().map_err(|e| anyhow!("{e}"))?;
        self.repaint = false;
        if !self.shown {
            #[cfg(target_os = "linux")]
            self.work.show(&self.window)?;
            #[cfg(not(target_os = "linux"))]
            show(&self.window)?;
            self.shown = true;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "macos")]
fn work_area(events: &ActiveEventLoop) -> Option<Bounds> {
    use objc2::{msg_send, runtime::AnyObject};
    use objc2_foundation::NSRect;
    use winit::platform::macos::MonitorHandleExtMacOS;
    let monitor = events.primary_monitor()?;
    let origin = monitor.position();
    let scale = monitor.scale_factor();
    // SAFETY: the event loop runs on the AppKit thread. Read both frames from
    // the monitor's NSScreen without retaining the borrowed pointer.
    let (frame, visible): (NSRect, NSRect) = unsafe {
        let screen = monitor.ns_screen()?.cast::<AnyObject>().as_ref()?;
        (msg_send![screen, frame], msg_send![screen, visibleFrame])
    };
    // AppKit measures points upward from the bottom. Winit uses pixels
    // downward from the top. Exclude both the menu bar and the Dock.
    let left = visible.origin.x - frame.origin.x;
    let top = frame.origin.y + frame.size.height - visible.origin.y - visible.size.height;
    Some(Bounds {
        x: origin.x + (left * scale).round() as i32,
        y: origin.y + (top * scale).round() as i32,
        w: (visible.size.width * scale).round() as u32,
        h: (visible.size.height * scale).round() as u32,
    })
}

#[cfg(windows)]
fn work_area(_events: &ActiveEventLoop) -> Option<Bounds> {
    use windows_sys::Win32::{Foundation::RECT, UI::WindowsAndMessaging::*};
    let mut area = RECT::default();
    // SAFETY: SPI_GETWORKAREA writes a single RECT to the supplied storage.
    let ok =
        unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut area as *mut RECT).cast(), 0) };
    (ok != 0).then(|| Bounds {
        x: area.left,
        y: area.top,
        w: area.right.abs_diff(area.left),
        h: area.bottom.abs_diff(area.top),
    })
}

#[cfg(windows)]
fn position_window(window: &Native, position: PhysicalPosition<i32>) -> Result<()> {
    use windows_sys::Win32::{
        Foundation::POINT, Graphics::Gdi::ScreenToClient, UI::WindowsAndMessaging::*,
    };
    let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
        anyhow::bail!("expected HWND")
    };
    let hwnd = handle.hwnd.get() as _;
    let mut point = POINT {
        x: position.x,
        y: position.y,
    };
    // SAFETY: the live calendar window may be a child of an Explorer wallpaper host.
    unsafe {
        let parent = GetParent(hwnd);
        if !parent.is_null() && ScreenToClient(parent, &mut point) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if SetWindowPos(
            hwnd,
            HWND_BOTTOM,
            point.x,
            point.y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
        ) == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

// Use an existing Explorer wallpaper host only when it belongs to the shell
// and sits below the icon view. Never reconfigure Explorer to create a host.
#[cfg(windows)]
fn wallpaper_host() -> Option<windows_sys::Win32::Foundation::HWND> {
    use std::ptr::null_mut;
    use windows_sys::{
        core::w,
        Win32::{Foundation::HWND, UI::WindowsAndMessaging::*},
    };
    // SAFETY: these calls only query window handles and write to local PID variables.
    unsafe {
        let shell = GetShellWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(shell, &mut pid);
        if pid == 0 {
            return None;
        }
        let belongs = |handle: HWND| {
            let mut owner = 0;
            GetWindowThreadProcessId(handle, &mut owner);
            pid == owner && IsWindowVisible(handle) != 0
        };
        let icon_view =
            |parent| FindWindowExW(parent, null_mut(), w!("SHELLDLL_DefView"), std::ptr::null());
        let mut host = GetTopWindow(null_mut());
        while !host.is_null() {
            if belongs(host) {
                let icons = icon_view(host);
                if !icons.is_null() && belongs(icons) {
                    for (parent, after) in [(host, icons), (null_mut(), host)] {
                        let worker = FindWindowExW(parent, after, w!("WorkerW"), std::ptr::null());
                        if !worker.is_null() && belongs(worker) && icon_view(worker).is_null() {
                            return Some(worker);
                        }
                    }
                }
            }
            host = GetWindow(host, GW_HWNDNEXT);
        }
        None
    }
}

#[cfg(windows)]
fn show(window: &Native) -> Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::*;
    let position = window.outer_position()?;
    let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
        anyhow::bail!("expected HWND")
    };
    let hwnd = handle.hwnd.get() as _;
    // SAFETY: the window owns this HWND and the event loop is on its creating thread.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongW(
            hwnd,
            GWL_EXSTYLE,
            ((style & !(WS_EX_APPWINDOW | WS_EX_TRANSPARENT))
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE
                | WS_EX_LAYERED) as i32,
        );
        if SetLayeredWindowAttributes(hwnd, 0, 215, LWA_ALPHA) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if let Some(parent) = wallpaper_host() {
            let original = GetWindowLongW(hwnd, GWL_STYLE);
            SetWindowLongW(
                hwnd,
                GWL_STYLE,
                ((original as u32 & !WS_POPUP) | WS_CHILD | WS_CLIPSIBLINGS) as i32,
            );
            SetParent(hwnd, parent);
            if GetParent(hwnd) != parent {
                SetWindowLongW(hwnd, GWL_STYLE, original);
            }
        }
    }
    position_window(window, position)
}

#[cfg(target_os = "macos")]
fn show(window: &Native) -> Result<()> {
    use objc2::{msg_send, runtime::AnyObject};
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGWindowLevelForKey(key: i32) -> i32;
    }
    let RawWindowHandle::AppKit(handle) = window.window_handle()?.as_raw() else {
        anyhow::bail!("expected NSView")
    };
    // SAFETY: winit keeps the NSView and its NSWindow alive on the AppKit thread.
    unsafe {
        let view = handle.ns_view.cast::<AnyObject>().as_ref();
        let win: *mut AnyObject = msg_send![view, window];
        let win = win.as_ref().context("missing NSWindow")?;
        let level = CGWindowLevelForKey(2) as isize + 1; // kCGDesktopWindowLevelKey
        let _: () = msg_send![win,setLevel:level];
        let _: () = msg_send![win,setAlphaValue:0.84f64];
        let _: () = msg_send![win,setCollectionBehavior: (1usize | 16 | 64)];
        let _: () = msg_send![win,orderBack:std::ptr::null::<AnyObject>()];
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_intersects_panels_and_handles_negative_monitor_origins() {
        let display = Bounds {
            x: -1024,
            y: -80,
            w: 1024,
            h: 600,
        };
        let panels = Bounds {
            x: -960,
            y: -40,
            w: 2880,
            h: 530,
        };
        let usable = display.intersect(panels).unwrap();
        let p = usable.fit(1.5);
        assert_eq!(p.size, Size::new(461, 506));
        assert_eq!(p.position, PhysicalPosition::new(-473, -28));
        assert!(display.intersect(Bounds { x: 0, ..panels }).is_none());
    }

    #[test]
    fn fit_stays_in_bounds_at_fractional_and_extreme_scales() {
        for (w, h) in [
            (1, 1),
            (20, 100),
            (320, 360),
            (1024, 600),
            (1920, 1080),
            (7680, 4320),
        ] {
            for scale in [1., 1.25, 1.5, 2., 4., f64::INFINITY] {
                let p = Bounds { x: 0, y: 0, w, h }.fit(scale);
                assert!(p.size.width > 0 && p.size.height > 0);
                assert!(
                    p.size.width <= super::super::WIDTH * 3
                        && p.size.height <= super::super::HEIGHT * 3
                );
                assert!(p.position.x >= 0 && p.position.y >= 0);
                assert!(p.position.x as u32 + p.size.width <= w);
                assert!(p.position.y as u32 + p.size.height <= h);
                if w >= 25 && h >= 25 {
                    assert_eq!(p.position.x as u32 + p.size.width, w - 12);
                    assert_eq!(p.position.y as u32 + p.size.height, h - 12);
                }
            }
        }
    }
}
