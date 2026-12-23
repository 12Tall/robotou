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
        self.c
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                id,
                0,
                0,
                &[Rectangle {
                    x: area.x as i16,
                    y: area.y as i16,
                    width: area.width,
                    height: area.height,
                }],
            )?
            .check()?;
        Ok(())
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
        // Winit raises on map. Keep it below normal clients even without a WM.
        c.configure_window(id, &ConfigureWindowAux::new().stack_mode(StackMode::BELOW))?
            .check()?;
        Ok(())
    }
}
