//! The selected revision owns its renderer. Selection changes, hiding the
//! plugin and switching workspace all drop pending work and private pixels.
use super::*;
use crate::preview::RichPane;

#[derive(Default)]
pub(super) struct Preview {
    pane: Option<Box<RichPane>>,
    pending: Option<Instant>,
    pub(super) workspace: Option<PathBuf>,
}

impl Preview {
    pub fn clear(&mut self) {
        self.pane = None;
        self.pending = None;
    }

    pub fn workspace(&mut self, root: Option<&std::path::Path>) -> bool {
        if self.workspace.as_deref() == root {
            return false;
        }
        self.clear();
        self.workspace = root.map(ToOwned::to_owned);
        true
    }

    pub fn tick(&mut self, text: Option<&str>) -> bool {
        if self.pending.is_some_and(|when| Instant::now() >= when) {
            self.pending = None;
            self.pane = text.map(|s| Box::new(RichPane::memo(s, self.workspace.clone())));
            return true;
        }
        self.pane.as_mut().is_some_and(|p| p.tick())
    }

    pub fn active(&mut self) -> Option<&mut RichPane> {
        self.pane.as_deref_mut().filter(|p| !p.failed())
    }

    pub fn failed(&self) -> bool {
        self.pane.as_deref().is_some_and(RichPane::failed)
    }

    pub fn has_links(&self) -> bool {
        self.pane.as_deref().is_some_and(RichPane::has_links)
    }

    pub fn link(&self) -> Option<&str> {
        self.pane.as_deref()?.selected_href()
    }

    pub fn draw(&mut self, area: Rect, buf: &mut Buffer) -> bool {
        if robotou_core::graphics::cell_size().is_none() || area.height < 2 {
            self.clear();
            return false;
        }
        if let Some(pane) = &mut self.pane {
            if pane.failed() {
                return false;
            }
            pane.render(area, buf, true, &mut Vec::new());
        } else {
            // Avoid starting a renderer for each row traversed with the wheel.
            self.pending
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
            buf.set_stringn(
                area.x,
                area.y,
                tr("Rendering rich preview…"),
                area.width as usize,
                Style::default(),
            );
        }
        true
    }
}

impl Notebook {
    pub(crate) fn preview_workspace(&mut self, root: Option<&std::path::Path>) -> bool {
        self.rich.workspace(root)
    }
}
