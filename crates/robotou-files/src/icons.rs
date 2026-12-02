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

/// The icon of a directory (open or closed), or of the file called `name`, and its colour: one
/// per language or kind, from the 256-colour palette, so a glance tells files apart.
pub fn icon(name: &str, is_dir: bool, expanded: bool) -> (&'static str, Color) {
    if is_dir {
        return (if expanded { "🗁" } else { "🗀" }, Color::Indexed(179));
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with(".git") {
        return ("⚑", Color::Indexed(203));
    }
    let ext = lower.rsplit_once('.').map_or("", |(_, ext)| ext);
    let code = |colour: u8| ("✎", Color::Indexed(colour));
    match ext {
        "rs" => code(208),
        "py" => code(221),
        "js" | "mjs" | "cjs" | "jsx" => code(185),
        "ts" | "tsx" => code(39),
        "go" => code(80),
        "c" | "h" | "cc" | "cpp" | "hpp" => code(68),
        "cs" => code(98),
        "java" | "kt" | "scala" => code(166),
        "swift" => code(209),
        "rb" => code(160),
        "php" => code(104),
        "lua" | "zig" | "hs" | "ml" | "ex" | "exs" => code(141),
        "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" => code(113),
        "html" | "vue" | "svelte" => code(202),
        "css" | "scss" => code(75),
        "md" | "markdown" | "rst" | "adoc" | "org" => ("🗎", Color::Indexed(117)),
        "txt" | "doc" | "docx" | "odt" | "rtf" => ("🗎", Color::Indexed(252)),
        "pdf" => ("🗎", Color::Indexed(167)),
        "json" | "jsonc" => ("⚙", Color::Indexed(178)),
        "toml" | "yaml" | "yml" | "ini" | "cfg" | "conf" | "xml" | "editorconfig" => {
            ("⚙", Color::Indexed(180))
        }
        "env" => ("⚙", Color::Indexed(186)),
        "lock" => ("⚙", Color::Indexed(243)),
        "sqlite" | "sqlite3" | "db" | "sql" => ("⛁", Color::Indexed(170)),
        "csv" | "tsv" | "parquet" | "xls" | "xlsx" => ("⛁", Color::Indexed(71)),
        "png" | "jpg" | "jpeg" | "gif" | "svg" | "webp" | "bmp" | "ico" | "tiff" => {
            ("◰", Color::Indexed(176))
        }
        "zip" | "tar" | "gz" | "tgz" | "xz" | "bz2" | "zst" | "7z" | "rar" => {
            ("⬢", Color::Indexed(131))
        }
        _ if matches!(lower.as_str(), "makefile" | "dockerfile" | "justfile") => {
            ("⚙", Color::Indexed(74))
        }
        _ => ("🗋", Color::Indexed(245)),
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
    fn languages_get_colours_of_their_own() {
        let colour = |name: &str| icon(name, false, false).1;
        assert_ne!(colour("main.rs"), colour("app.py"));
        assert_ne!(colour("app.ts"), colour("app.js"));
        assert_ne!(colour("Cargo.toml"), colour("package.json"));
        assert_ne!(icon("src", true, false).1, colour("notes"));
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
