//! The icon drawn before each name in the files tree: a folder, or the kind of file its
//! extension says it is. Every icon is one cell wide (East Asian Width neutral, never an emoji),
//! from fonts Linux and Windows ship (DejaVu, Noto Sans Symbols 2, Segoe UI Symbol). Turned off
//! with `[files] icons = false`, for a font that has none of them.

use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::style::Color;

static SHOWN: AtomicBool = AtomicBool::new(true);

/// Shows or hides the icons, from `[files] icons`.
pub fn set_shown(on: bool) {
    SHOWN.store(on, Ordering::Relaxed);
}

/// Whether icons are shown.
pub fn shown() -> bool {
    SHOWN.load(Ordering::Relaxed)
}

/// The icon of a directory (open or closed), or of the file called `name`, and its colour.
pub fn icon(name: &str, is_dir: bool, expanded: bool) -> (&'static str, Color) {
    if is_dir {
        return (if expanded { "🗁" } else { "🗀" }, Color::Yellow);
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with(".git") {
        return ("⚑", Color::LightRed);
    }
    let ext = lower.rsplit_once('.').map_or("", |(_, ext)| ext);
    match ext {
        "rs" | "py" | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "go" | "c" | "h" | "cc"
        | "cpp" | "hpp" | "cs" | "java" | "kt" | "swift" | "rb" | "php" | "lua" | "zig" | "hs"
        | "ml" | "ex" | "exs" | "scala" | "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat"
        | "html" | "css" | "scss" | "vue" | "svelte" => ("✎", Color::Cyan),
        "md" | "markdown" | "txt" | "rst" | "adoc" | "org" | "pdf" | "doc" | "docx" | "odt"
        | "rtf" => ("🗎", Color::White),
        "toml" | "json" | "jsonc" | "yaml" | "yml" | "ini" | "cfg" | "conf" | "lock" | "env"
        | "xml" | "editorconfig" => ("⚙", Color::Gray),
        "sqlite" | "sqlite3" | "db" | "sql" | "csv" | "tsv" | "parquet" | "xls" | "xlsx" => {
            ("⛁", Color::Magenta)
        }
        "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "bmp" | "ico" | "tiff" => {
            ("◰", Color::Green)
        }
        "zip" | "tar" | "gz" | "tgz" | "xz" | "bz2" | "zst" | "7z" | "rar" => ("⬢", Color::Red),
        _ if matches!(lower.as_str(), "makefile" | "dockerfile" | "justfile") => ("⚙", Color::Gray),
        _ => ("🗋", Color::DarkGray),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn files_get_the_icon_of_their_kind() {
        assert_eq!(icon("src", true, false).0, "🗀");
        assert_eq!(icon("src", true, true).0, "🗁");
        assert_eq!(icon("main.rs", false, false).0, "✎");
        assert_eq!(icon("README.MD", false, false).0, "🗎");
        assert_eq!(icon("Cargo.toml", false, false).0, "⚙");
        assert_eq!(icon("Makefile", false, false).0, "⚙");
        assert_eq!(icon(".gitignore", false, false).0, "⚑");
        assert_eq!(icon("notes", false, false).0, "🗋");
    }

    #[test]
    fn every_icon_is_one_cell_wide() {
        let names = [
            "a.rs", "a.md", "a.toml", "a.db", "a.png", "a.zip", ".git", "a",
        ];
        for (name, dir) in names.iter().map(|n| (*n, false)).chain([("d", true)]) {
            for expanded in [false, true] {
                let (icon, _) = icon(name, dir, expanded);
                assert_eq!(icon.width(), 1, "{icon} for {name}");
            }
        }
    }
}
