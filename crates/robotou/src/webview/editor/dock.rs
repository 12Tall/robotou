//! X11 socket for a trusted Markdown child. The parent owns the container,
//! placement and input focus. The GTK process owns its own WebView and XID.
use anyhow::Result;
use std::sync::mpsc::{self, Receiver, SyncSender};

pub(super) struct Bridge {
    pub socket: u32,
    pub keys: serde_json::Value,
    pub nav: SyncSender<usize>,
}
use super::ACTIONS;
use ratatui::layout::Rect;

use x11rb::{connection::Connection, protocol::xproto::*, rust_connection::RustConnection};

pub(crate) struct Dock {
    conn: RustConnection,
    pub(super) parent: u32,
    pub(super) socket: u32,
    client: Option<u32>,
    area: Option<Rect>,
    embed: u32,
    nav: Receiver<usize>,
    send: SyncSender<usize>,
}

impl Dock {
    pub(super) fn new(parent: u32) -> Result<Self> {
        let (conn, _) = x11rb::connect(None)?;
        let socket = conn.generate_id()?;
        let embed = conn.intern_atom(false, b"_XEMBED")?.reply()?.atom;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            socket,
            parent,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT),
        )?
        .check()?;
        let (send, nav) = mpsc::sync_channel(1);
        Ok(Self {
            nav,
            send,
            conn,
            parent,
            socket,
            client: None,
            area: None,
            embed,
        })
    }
    pub(super) fn bridge(&self, map: &robotou_core::keymap::Keymap) -> Bridge {
        Bridge {
            socket: self.socket,
            nav: self.send.clone(),
            keys: super::tab_keys(map),
        }
    }

    pub(super) fn navigation(&self) -> Option<&'static str> {
        let index = self.nav.try_recv().ok()?;
        self.area?;
        ACTIONS.get(index).copied()
    }

    fn message(&self, id: u32, op: u32) -> Result<()> {
        let data = [0, op, 0, if op == 0 { self.socket } else { 0 }, 0];
        self.conn.send_event(
            false,
            id,
            EventMask::NO_EVENT,
            ClientMessageEvent::new(32, id, self.embed, data),
        )?;
        Ok(())
    }
    fn focus(&self, id: u32) -> Result<()> {
        // A slow renderer must never take focus back from another application.
        let focused = self.conn.get_input_focus()?.reply()?.focus;
        if focused != self.parent && focused != id && focused != self.socket {
            return Ok(());
        }
        self.conn
            .set_input_focus(InputFocus::PARENT, id, x11rb::CURRENT_TIME)?;
        self.message(id, 1)?;
        self.message(id, 4)?;
        self.conn.flush()?;
        Ok(())
    }
    pub(super) fn poll(&mut self) -> Result<()> {
        while let Some(event) = self.conn.poll_for_event()? {
            use x11rb::protocol::Event;
            match event {
                Event::CreateNotify(e) if self.client.is_none() && !e.override_redirect => {
                    self.client = Some(e.window);
                    self.message(e.window, 0)?;
                    self.resize_child()?;
                    self.conn.map_window(e.window)?;
                    if self.area.is_some() {
                        self.focus(e.window)?;
                    }
                    self.conn.flush()?;
                }
                Event::MapRequest(e) if self.client == Some(e.window) => {
                    self.conn.map_window(e.window)?;
                    self.conn.flush()?;
                }
                Event::ClientMessage(e)
                    if e.type_ == self.embed
                        && e.data.as_data32()[1] == 3
                        && self.area.is_some() =>
                {
                    if let Some(id) = self.client {
                        self.focus(id)?;
                    }
                }
                Event::DestroyNotify(e) if self.client == Some(e.window) => {
                    self.client = None;
                }
                _ => {}
            }
        }
        Ok(())
    }
    fn resize_child(&self) -> Result<()> {
        if let (Some(id), Some(r)) = (self.client, self.area) {
            self.conn.configure_window(
                id,
                &ConfigureWindowAux::new()
                    .x(0)
                    .y(0)
                    .width(u32::from(r.width))
                    .height(u32::from(r.height)),
            )?;
        }
        Ok(())
    }
    pub(super) fn place(&mut self, rect: Option<Rect>) -> Result<()> {
        if self.area == rect {
            return Ok(());
        }
        let showing = self.area.is_none();
        self.area = rect;
        if let Some(r) = rect {
            self.conn.configure_window(
                self.socket,
                &ConfigureWindowAux::new()
                    .x(i32::from(r.x))
                    .y(i32::from(r.y))
                    .width(u32::from(r.width))
                    .height(u32::from(r.height)),
            )?;
            self.resize_child()?;
            self.conn.map_window(self.socket)?;
            if showing {
                if let Some(id) = self.client {
                    self.focus(id)?;
                }
            }
        } else {
            if let Some(id) = self.client {
                self.message(id, 5)?;
                self.message(id, 2)?;
            }
            self.conn.unmap_window(self.socket)?;
        }
        self.conn.flush()?;
        Ok(())
    }
}
