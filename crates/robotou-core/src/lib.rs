//! Core of robotou: the pane API, the layout tree, workspace tabs, commands, keymap,
//! command-line parsing and the session model. This crate does no terminal I/O.

pub mod cmdline;
pub mod command;
pub mod hitmap;
pub mod keymap;
pub mod layout;
pub mod pane;
pub mod session;
pub mod theme;
pub mod workspace;

pub use command::{CommandId, CommandRegistry, CommandSpec};
pub use hitmap::{DividerId, Hit, HitMap};
pub use keymap::{Binding, Chord, Keymap, KeymapError, When};
pub use layout::{neighbor_in, Direction, Layout, SplitDir};
pub use pane::{Ctx, Handled, MenuItem, Pane, PaneEvent, PaneId, PaneKind, Request};
pub use session::{PaneRecord, SessionError, SessionFile};
pub use workspace::{DockSizes, DockVisibility, Tab, Workspace};
