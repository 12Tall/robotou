//! Core of robotou: the pane API, the layout tree, workspace tabs, commands, keymap,
//! command-line parsing, the session model and the workspace file backend contract. This crate
//! does no terminal I/O.

/// How many quick tries follow a lost or unreachable host connection before it slows to once a
/// minute. A remote terminal also makes this many quick reattach tries before waiting for that
/// connection.
pub const RECONNECT_TRIES: u32 = 3;

pub mod branding;
pub mod capability;
pub mod caret;
pub mod cells;
pub mod clipboard;
pub mod cmdline;
pub mod command;
pub mod config;
pub mod debug;
pub mod graphics;
pub mod hitmap;
pub mod i18n;
pub mod jobs;
pub mod keymap;
pub mod layout;
pub mod links;
pub mod list;
pub mod lsp;
pub mod marking;
pub mod pane;
pub mod path_complete;
pub mod quark_files;
pub mod scoped_fs;
pub mod scrollbar;
pub mod session;
pub mod sessions;
pub mod shell_integration;
pub mod ssh_config;
pub mod ssh_hosts;
pub mod sticky;
pub mod suggest;
pub mod tabstrip;
pub mod terminal_completion;
pub mod terminal_config;
pub mod text_search;
pub mod theme;
pub mod transfer;
pub mod watch;
pub mod web_edit;
pub mod workspace;
pub mod workspace_fs;

pub use command::{CommandId, CommandRegistry, CommandSpec};
pub use debug::{DebugFrame, DebugMarks, DebugScope, DebugVar, DebugView};
pub use hitmap::{DividerId, Hit, HitMap};
pub use keymap::{Binding, Chord, Keymap, KeymapError, When};
pub use layout::{neighbor_in, Direction, Layout, SplitDir};
pub use links::{find_place_at, find_url_at, Place};
pub use lsp::{
    CodeActionC, CompletionItem, Diagnostic, DocSync, FileEdits, Location, LocationKind, LspCall,
    LspCallKind, LspPos, LspRange, LspReply, Severity, SignatureInfo, SignatureParam, SymbolC,
    TextEditC,
};
pub use marking::Marking;
pub use pane::{
    is_text_field_key, take_confirmed, AgentDraftReference, Confirm, Ctx, DirtyPathHook, Handled,
    MenuItem, PageLoad, PageSnapshot, Pane, PaneEvent, PaneId, PaneKind, Request, SqlSnapshot,
    Tool, WorkspaceFileOperation, CONFIRMED,
};
pub use scrollbar::{ScrollPosition, Scrollbar, ScrollbarPart, ScrollbarRegion};
pub use session::{PaneRecord, SessionError, SessionFile};
pub use sticky::StickyRows;
pub use transfer::{
    LocalPublicationGate, LocalPublicationGuard, TransferCollisionPolicy, TransferConflict,
    TransferConflictDecision, TransferConflictGeneration, TransferConflictId, TransferConflictRef,
    TransferConflictReply, TransferCounts, TransferDestinationIntent, TransferEntry,
    TransferEntryKind, TransferFileOutcome, TransferInventory, TransferJobGeneration,
    TransferJobId, TransferJobRef, TransferOperation, TransferPaneEvent, TransferPath,
    TransferPhase, TransferRequest, TransferRequestId, TransferSkipReason, TransferStatus,
    TransferTargetKind, TransferTargetVersion,
};
pub use web_edit::{
    DocumentApply, DocumentApplyResult, DocumentGeneration, DocumentId, DocumentRef, DocumentSave,
    DocumentSaveResult, DocumentSnapshot, EditEpoch, EditOperationId, SaveLocation, SaveStage,
};
pub use workspace::{DockSizes, DockVisibility, Tab, Workspace, WorkspaceTarget};

/// True when `a` and `b` name the same file: equal as written, or equal once both are
/// canonicalised (so Windows short names such as `RUNNER~1`, `\\?\` prefixes and symlinks match).
pub fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

#[cfg(test)]
mod same_file_tests {
    #[test]
    fn same_file_matches_equal_and_canonical_paths() {
        let dir = std::env::temp_dir().join(format!("robotou-same-file-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        let file = dir.join("a").join("f.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(super::same_file(&file, &file));
        assert!(super::same_file(
            &file,
            &dir.join("a").join("..").join("a").join("f.txt")
        ));
        assert!(!super::same_file(&file, &dir.join("a").join("g.txt")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
