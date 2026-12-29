//! Validate formatting before offering an edit to the client.
mod layout;
// Formatting over LSP returns edits. The VM's CLI-only write path is disabled.
pub(crate) fn replace_text(_: &Path, _: &str, _: &str) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

use crate::module::{ModuleError, diagnostic_text};
use layout::{Parsed, Plan};
use std::io;
use std::path::Path;

#[derive(Default)]
struct Options {
    fix: bool,
    migrate: bool,
}

fn checked_plan(parsed: &Parsed, source: &str, opt: &Options, file: &str) -> Result<Plan, String> {
    let plan = parsed.render(source, opt);
    validate(parsed, &plan.text, file, Some(opt))?;
    Ok(plan)
}

fn validate(
    parsed: &Parsed,
    text: &str,
    file: &str,
    stable: Option<&Options>,
) -> Result<(), String> {
    let new = Parsed::new(text)
        .map_err(|e| format!("{}; no changes written", ModuleError::new(file, e)))?;
    if !parsed.equivalent(&new) {
        return Err(format!(
            "{}: formatting would change parsing; no changes written",
            diagnostic_text(file)
        ));
    }
    if let Some(opt) = stable
        && new.render(text, opt).text != text
    {
        return Err(format!(
            "{}: formatting did not stabilize; no changes written",
            diagnostic_text(file)
        ));
    }
    Ok(())
}

pub(crate) fn format_document(source: &str) -> Option<String> {
    let parsed = Parsed::new(source).ok()?;
    let plan = checked_plan(&parsed, source, &Options::default(), "buffer").ok()?;
    (plan.text != source).then_some(plan.text)
}
