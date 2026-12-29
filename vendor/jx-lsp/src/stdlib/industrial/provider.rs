//! No runtime subprocess services in the editor.
pub(super) fn run(_: &'static str, _: &[u8], _: usize) -> super::Result<Vec<u8>> {
    Err("unavailable in the language server")
}
