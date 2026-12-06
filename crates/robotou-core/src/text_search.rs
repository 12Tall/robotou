//! The agent's `search_text`: lines that match a regular expression in the files of a folder,
//! with the workspace's ignore rules. Here so a host's robotou server runs the same search.

use std::fs;
use std::path::Path;

use ignore::WalkBuilder;
use regex::Regex;

/// Largest file the search reads.
pub const SEARCH_FILE_BYTES: u64 = 1024 * 1024;

/// `text` cut to `max` chars.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let head: String = text.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// Lines of `dir` (and below) that match `pattern`, as `path:line: text`, respecting `.gitignore`.
/// Binary files and files over [`SEARCH_FILE_BYTES`] are skipped. At most `max` matches.
pub fn search(root: &Path, pattern: &str, dir: &Path, max: usize) -> Result<String, String> {
    let re = Regex::new(pattern).map_err(|e| format!("bad pattern: {e}"))?;
    let walk = WalkBuilder::new(dir)
        .require_git(false)
        .hidden(false)
        .filter_entry(|e| e.file_name() != ".git")
        .build();
    // `dir` may be the root's real path (`\\?\C:\…` on Windows, a link resolved): the shown
    // paths are relative to either spelling.
    let real_root = fs::canonicalize(root).ok();
    let mut matches = Vec::new();
    let mut stopped = false;
    'files: for entry in walk.flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let small = fs::metadata(path).is_ok_and(|m| m.len() <= SEARCH_FILE_BYTES);
        if !small {
            continue;
        }
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let head = &bytes[..bytes.len().min(8192)];
        if head.contains(&0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let shown = path
            .strip_prefix(root)
            .or_else(|e| match &real_root {
                Some(real) => path.strip_prefix(real),
                None => Err(e),
            })
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        for (index, line) in text.lines().enumerate() {
            if re.is_match(line) {
                if matches.len() >= max {
                    stopped = true;
                    break 'files;
                }
                matches.push(format!(
                    "{shown}:{}: {}",
                    index + 1,
                    cut(line.trim_end(), 200)
                ));
            }
        }
    }
    if matches.is_empty() {
        return Ok("no matches".to_string());
    }
    let mut out = matches.join("\n");
    if stopped {
        out.push_str(&format!("\n… stopped at {max} matches"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_relative_to_the_root_also_when_the_folder_is_its_real_path() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("src")).unwrap();
        fs::write(root.path().join("src/a.rs"), "// TODO here\n").unwrap();
        // As the agent's tools give it: canonical (`\\?\C:\…` on Windows, links resolved).
        let real = fs::canonicalize(root.path().join("src")).unwrap();
        assert_eq!(
            search(root.path(), "TODO", &real, 10).unwrap(),
            "src/a.rs:1: // TODO here"
        );
    }
}
