//! Tab completion of a path typed by hand: the last component is completed against the entries
//! of its folder, as shells do.

use std::path::{Path, PathBuf};

/// What Tab makes of a typed path.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Completion {
    /// The text with its last component completed as far as it is the same for every match.
    pub text: String,
    /// The typed text up to and including the last separator: the folder the matches are in.
    pub dir: String,
    /// The matches, sorted, when there is more than one; a folder ends in `/`.
    pub candidates: Vec<String>,
}

/// Completes the last component of `text`, a path relative to `cwd`, absolute, or starting with
/// `~` (the home folder; the result keeps the `~`). One match is filled in, with `/` after a
/// folder; several are completed to their common start and listed. Dotfiles match only a name
/// typed with a leading dot. A folder that cannot be read gives `text` unchanged.
pub fn complete(text: &str, cwd: &Path) -> Completion {
    let split = text
        .rfind(['/', std::path::MAIN_SEPARATOR])
        .map_or(0, |at| at + 1);
    let (dir, typed) = if text == "~" {
        ("~/", "")
    } else {
        text.split_at(split)
    };
    let unchanged = || Completion {
        text: text.to_string(),
        dir: dir.to_string(),
        candidates: Vec::new(),
    };
    let Some(folder) = folder_of(dir, cwd) else {
        return unchanged();
    };
    let Ok(entries) = std::fs::read_dir(&folder) else {
        return unchanged();
    };
    let mut matches: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !name.starts_with(typed) || (name.starts_with('.') && !typed.starts_with('.')) {
                return None;
            }
            // A link to a folder completes as one.
            let is_dir = std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir());
            Some(if is_dir { format!("{name}/") } else { name })
        })
        .collect();
    matches.sort();
    match matches.as_slice() {
        [] => unchanged(),
        [only] => Completion {
            text: format!("{dir}{only}"),
            dir: dir.to_string(),
            candidates: Vec::new(),
        },
        [first, rest @ ..] => {
            let common = rest.iter().fold(first.as_str(), |common, name| {
                let same = common
                    .char_indices()
                    .zip(name.chars())
                    .take_while(|((_, a), b)| a == b)
                    .last()
                    .map_or(0, |((at, c), _)| at + c.len_utf8());
                &common[..same]
            });
            Completion {
                text: format!(
                    "{dir}{}",
                    if common.len() > typed.len() {
                        common
                    } else {
                        typed
                    }
                ),
                dir: dir.to_string(),
                candidates: matches.clone(),
            }
        }
    }
}

/// The folder `dir` (typed text ending in a separator, or empty) names.
fn folder_of(dir: &str, cwd: &Path) -> Option<PathBuf> {
    if dir.is_empty() {
        return Some(cwd.to_path_buf());
    }
    if let Some(rest) = dir.strip_prefix('~') {
        if !rest.is_empty() && !rest.starts_with(['/', std::path::MAIN_SEPARATOR]) {
            // `~user/` is not supported.
            return None;
        }
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
        return Some(PathBuf::from(home).join(rest.trim_start_matches(['/', '\\'])));
    }
    Some(cwd.join(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        std::fs::create_dir_all(r.join("exports/old")).unwrap();
        std::fs::write(r.join("exports/ente-2025.txt"), "").unwrap();
        std::fs::write(r.join("exports/ente-2026.txt"), "").unwrap();
        std::fs::write(r.join("exports/.hidden"), "").unwrap();
        std::fs::write(r.join("notes.md"), "").unwrap();
        dir
    }

    #[test]
    fn one_match_is_filled_in_and_a_folder_gets_a_slash() {
        let dir = tree();
        let c = complete("no", dir.path());
        assert_eq!((c.text.as_str(), c.candidates.len()), ("notes.md", 0));
        assert_eq!(complete("ex", dir.path()).text, "exports/");
        assert_eq!(complete("exports/o", dir.path()).text, "exports/old/");
        let abs = format!("{}/no", dir.path().display());
        assert!(complete(&abs, Path::new("/")).text.ends_with("/notes.md"));
    }

    #[test]
    fn several_matches_complete_their_common_start_and_are_listed() {
        let dir = tree();
        let c = complete("exports/e", dir.path());
        assert_eq!(c.text, "exports/ente-202");
        assert_eq!(c.dir, "exports/");
        assert_eq!(c.candidates, ["ente-2025.txt", "ente-2026.txt"]);
        let c = complete("exports/", dir.path());
        assert_eq!(c.text, "exports/", "nothing in common");
        assert_eq!(c.candidates, ["ente-2025.txt", "ente-2026.txt", "old/"]);
    }

    #[test]
    fn dotfiles_only_when_typed_with_a_dot() {
        let dir = tree();
        assert!(!complete("exports/", dir.path())
            .candidates
            .contains(&".hidden".to_string()));
        assert_eq!(complete("exports/.", dir.path()).text, "exports/.hidden");
    }

    #[test]
    fn a_missing_folder_or_no_match_leaves_the_text() {
        let dir = tree();
        assert_eq!(complete("nowhere/x", dir.path()).text, "nowhere/x");
        assert_eq!(complete("zzz", dir.path()).text, "zzz");
        assert!(complete("zzz", dir.path()).candidates.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn the_home_folder_keeps_its_tilde() {
        let home = std::env::var("HOME").unwrap();
        let c = complete("~", Path::new("/"));
        assert!(c.text.starts_with("~/"), "{c:?}");
        // Whatever is in the home folder, the completion is relative to it.
        if let Some(first) = std::fs::read_dir(&home)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .find(|n| !n.starts_with('.'))
        {
            let c = complete(&format!("~/{first}"), Path::new("/"));
            assert!(c.text.starts_with(&format!("~/{first}")), "{c:?}");
        }
    }
}
