use super::*;
use x11rb::{
    connection::Connection, properties::WmHints, protocol::xproto::*, wrapper::ConnectionExt as _,
};
pub(super) struct WorkArea {
    c: x11rb::rust_connection::RustConnection,
    root: u32,
    work: u32,
    desktop: u32,
    bounds: Option<Bounds>,
    dirty: bool,
}
impl WorkArea {
    pub(super) fn connect() -> Result<Self> {
        let (c, screen) = x11rb::connect(None)?;
        let root = c.setup().roots[screen].root;
        let work = c.intern_atom(false, b"_NET_WORKAREA")?.reply()?.atom;
        let desktop = c.intern_atom(false, b"_NET_CURRENT_DESKTOP")?.reply()?.atom;
        c.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?
        .check()?;
        Ok(Self {
            c,
            root,
            work,
            desktop,
            bounds: None,
            dirty: true,
        })
    }
    pub(super) fn current(&mut self) -> Result<Option<Bounds>> {
        while let Some(event) = self.c.poll_for_event()? {
            if let x11rb::protocol::Event::PropertyNotify(e) = event {
                self.dirty |= e.atom == self.work || e.atom == self.desktop;
            }
        }
        if self.dirty {
            let desktop = self
                .c
                .get_property(false, self.root, self.desktop, AtomEnum::CARDINAL, 0, 1)?
                .reply()?;
            let index = desktop
                .value32()
                .and_then(|mut values| values.next())
                .unwrap_or(0);
            let area = self
                .c
                .get_property(false, self.root, self.work, AtomEnum::CARDINAL, 0, 4096)?
                .reply()?;
            self.bounds = area.value32().and_then(|values| {
                let all: Vec<_> = values.collect();
                let (areas, _) = all.as_chunks::<4>();
                let [x, y, w, h] = areas.get(index as usize).or_else(|| areas.first())?;
                Some(Bounds {
                    x: *x as i32,
                    y: *y as i32,
                    w: *w,
                    h: *h,
                })
            });
            self.dirty = false;
        }
        Ok(self.bounds)
    }
    pub(super) fn control(&self) -> bool {
        self.c
            .query_pointer(self.root)
            .ok()
            .and_then(|q| q.reply().ok())
            .is_some_and(|reply| reply.mask.contains(KeyButMask::CONTROL))
    }
    pub(super) fn grid_input(&self, window: &Native, size: Size) -> Result<()> {
        use x11rb::protocol::shape::{self, ConnectionExt as _};
        let id = match window.window_handle()?.as_raw() {
            RawWindowHandle::Xlib(x) => x.window as u32,
            RawWindowHandle::Xcb(x) => x.window.get(),
            _ => anyhow::bail!("expected X11 window"),
        };
        let area = super::super::grid_input(size);
        let settings = super::super::settings_input(size);
        self.c
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                id,
                0,
                0,
                &[
                    Rectangle {
                        x: area.x as i16,
                        y: area.y as i16,
                        width: area.width,
                        height: area.height,
                    },
                    Rectangle {
                        x: settings.x as i16,
                        y: settings.y as i16,
                        width: settings.width,
                        height: settings.height,
                    },
                ],
            )?
            .check()?;
        Ok(())
    }
    // Let an EWMH window manager order the BELOW normal window above desktop
    // icons. Without a WM, restack only against a desktop sibling, never raise
    // the calendar over other application windows.
    pub(super) fn keep_above_desktop(&self, window: &Native) {
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let id = match handle.as_raw() {
            RawWindowHandle::Xlib(x) => x.window as u32,
            RawWindowHandle::Xcb(x) => x.window.get(),
            _ => return,
        };
        let c = &self.c;
        let atom = |name: &[u8]| {
            c.intern_atom(true, name)
                .ok()?
                .reply()
                .ok()
                .map(|r| r.atom)
                .filter(|a| *a != 0)
        };
        if let Some(wm) = atom(b"_NET_SUPPORTING_WM_CHECK") {
            if c.get_property(false, self.root, wm, AtomEnum::WINDOW, 0, 1)
                .ok()
                .and_then(|r| r.reply().ok())
                .is_some_and(|r| !r.value.is_empty())
            {
                return;
            }
        }
        let (Some(kind), Some(desktop)) = (
            atom(b"_NET_WM_WINDOW_TYPE"),
            atom(b"_NET_WM_WINDOW_TYPE_DESKTOP"),
        ) else {
            return;
        };
        let Some(tree) = c.query_tree(self.root).ok().and_then(|r| r.reply().ok()) else {
            return;
        };
        let Some(pos) = tree.children.iter().position(|w| *w == id) else {
            return;
        };
        for &other in &tree.children[pos + 1..] {
            let Some(prop) = c
                .get_property(false, other, kind, AtomEnum::ATOM, 0, 1)
                .ok()
                .and_then(|p| p.reply().ok())
            else {
                continue;
            };
            if prop.value32().and_then(|mut it| it.next()) == Some(desktop) {
                let _ = c.configure_window(
                    id,
                    &ConfigureWindowAux::new()
                        .sibling(other)
                        .stack_mode(StackMode::ABOVE),
                );
                let _ = c.flush();
            }
        }
    }
    pub(super) fn show(&self, window: &Native) -> Result<()> {
        let id = match window.window_handle()?.as_raw() {
            RawWindowHandle::Xlib(x) => x.window as u32,
            RawWindowHandle::Xcb(x) => x.window.get(),
            _ => anyhow::bail!("expected X11 window"),
        };
        let c = &self.c;
        let atom = |name: &str| -> Result<u32> {
            Ok(c.intern_atom(false, name.as_bytes())?.reply()?.atom)
        };
        let states = [
            "_NET_WM_STATE_BELOW",
            "_NET_WM_STATE_SKIP_TASKBAR",
            "_NET_WM_STATE_SKIP_PAGER",
            "_NET_WM_STATE_STICKY",
        ]
        .into_iter()
        .map(atom)
        .collect::<Result<Vec<_>>>()?;
        c.change_property32(
            PropMode::REPLACE,
            id,
            atom("_NET_WM_STATE")?,
            AtomEnum::ATOM,
            &states,
        )?
        .check()?;
        c.change_property32(
            PropMode::REPLACE,
            id,
            atom("_NET_WM_DESKTOP")?,
            AtomEnum::CARDINAL,
            &[u32::MAX],
        )?
        .check()?;
        let mut hints = WmHints::get(c, id)?.reply()?.unwrap_or_default();
        hints.input = Some(false);
        hints.set(c, id)?.check()?;
        window.set_visible(true);
        let wm = c
            .get_property(
                false,
                self.root,
                atom("_NET_SUPPORTING_WM_CHECK")?,
                AtomEnum::WINDOW,
                0,
                1,
            )?
            .reply()?;
        if wm.value.is_empty() {
            c.configure_window(id, &ConfigureWindowAux::new().stack_mode(StackMode::BELOW))?
                .check()?;
            self.keep_above_desktop(window);
        }
        Ok(())
    }
}
