#![allow(dead_code, unused_imports)]
mod call_graph;
mod diagnostic;
mod formatter;
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
mod host;
mod inheritance;
mod lexer;
mod lsp;
mod module;
mod proto;
mod recover;
mod safety;
mod scope;
mod stdlib;
mod suggest;
mod syntax;
mod tty;
mod unsigned;
mod value;
mod vm;

use vm::Vm;

pub use lsp::{run, serve};

/// UTF-8 byte ranges and indices into the JX semantic token legend.
pub fn spans(source: &str) -> Vec<(usize, usize, u8)> {
    lsp::assist::colors(source)
}
