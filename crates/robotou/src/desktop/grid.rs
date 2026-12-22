//! Consume the completed frame directly. A terminal diff skips the trailing cells
//! of wide characters, so replaying it into another text grid can leave stale text.
use ratatui::{
    backend::{Backend, ClearType, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
};
use std::{cell::Cell as Slot, convert::Infallible, rc::Rc};

#[derive(Default)]
pub(super) struct Grid {
    pub size: Size,
    pub cursor: Rc<Slot<Option<Position>>>,
}
impl Backend for Grid {
    type Error = Infallible;
    fn draw<'a, I: Iterator<Item = (u16, u16, &'a Cell)>>(
        &mut self,
        _content: I,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.cursor.set(None);
        Ok(())
    }
    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        Ok(self.cursor.get().unwrap_or_default())
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, p: P) -> Result<(), Self::Error> {
        self.cursor.set(Some(p.into()));
        Ok(())
    }
    fn clear(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn clear_region(&mut self, _: ClearType) -> Result<(), Self::Error> {
        Ok(())
    }
    fn size(&self) -> Result<Size, Self::Error> {
        Ok(self.size)
    }
    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        let (cw, ch) = robotou_core::graphics::cell_size().unwrap_or_default();
        Ok(WindowSize {
            columns_rows: self.size,
            pixels: Size::new(
                self.size.width.saturating_mul(cw),
                self.size.height.saturating_mul(ch),
            ),
        })
    }
    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}
