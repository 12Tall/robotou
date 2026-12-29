//! Server table (defaults and `[lsp.<language>]` overrides), language detection, and project-root
//! detection by marker files.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use robotou_core::t;

/// How one language server is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// Program and arguments, e.g. `["pyright-langserver", "--stdio"]`.
    pub command: Vec<String>,
    /// When false the language gets no server.
    pub enabled: bool,
    /// When false robotou never offers to install this language's missing default server.
    pub install: bool,
    /// A user command is authoritative and is never replaced by an installed default.
    pub command_overridden: bool,
}

/// What to do when a default language server is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallPolicy {
    Ask,
    Always,
    Never,
}

/// The server table, keyed by language name (`rust`, `python`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspConfig {
    servers: BTreeMap<String, ServerConfig>,
    install: InstallPolicy,
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|word| word.to_string()).collect()
}

impl LspConfig {
    /// No servers at all: every language is left alone.
    pub fn none() -> LspConfig {
        LspConfig {
            servers: BTreeMap::new(),
            install: InstallPolicy::Never,
        }
    }

    /// The default servers from the language-server table.
    pub fn defaults() -> LspConfig {
        let table: &[(&str, &[&str])] = &[
            ("jx", &["robotou", "jx-lsp", "--stdio"]),
            ("rust", &["rust-analyzer"]),
            ("python", &["pyright-langserver", "--stdio"]),
            ("typescript", &["typescript-language-server", "--stdio"]),
            ("javascript", &["typescript-language-server", "--stdio"]),
            ("c", &["clangd"]),
            ("cpp", &["clangd"]),
            ("go", &["gopls"]),
            ("toml", &["taplo", "lsp", "stdio"]),
            ("json", &["vscode-json-language-server", "--stdio"]),
            ("yaml", &["yaml-language-server", "--stdio"]),
            ("bash", &["bash-language-server", "start"]),
            (
                "powershell",
                &["Start-EditorServices.ps1", "-Stdio", "-LogLevel", "Error"],
            ),
            ("ruby", &["ruby-lsp"]),
            ("php", &["intelephense", "--stdio"]),
            ("cmake", &["cmake-language-server"]),
            ("vue", &["vue-language-server", "--stdio"]),
            ("svelte", &["svelteserver", "--stdio"]),
            ("kotlin", &["kotlin-language-server"]),
            ("swift", &["sourcekit-lsp"]),
            ("haskell", &["haskell-language-server-wrapper", "--lsp"]),
            ("terraform", &["terraform-ls", "serve"]),
            ("latex", &["texlab"]),
            ("typst", &["tinymist"]),
            ("elixir", &["elixir-ls"]),
            ("markdown", &["marksman", "server"]),
            ("html", &["vscode-html-language-server", "--stdio"]),
            ("css", &["vscode-css-language-server", "--stdio"]),
            ("lua", &["lua-language-server"]),
            ("java", &["jdtls"]),
            ("csharp", &["omnisharp", "--languageserver"]),
            ("dockerfile", &["docker-langserver", "--stdio"]),
            ("sql", &["sqls"]),
            ("zig", &["zls"]),
        ];
        let servers = table
            .iter()
            .map(|(language, command)| {
                (
                    language.to_string(),
                    ServerConfig {
                        command: words(command),
                        enabled: true,
                        install: *language != "jx",
                        command_overridden: false,
                    },
                )
            })
            .collect();
        LspConfig {
            servers,
            install: InstallPolicy::Ask,
        }
    }

    /// Defaults with the `[lsp.<language>]` tables of a `config.toml` applied. Other tables are
    /// ignored. A table may set `command` (a list of strings) and/or `enabled` (a bool).
    pub fn from_toml(text: &str) -> Result<LspConfig> {
        let mut config = LspConfig::defaults();
        let document: toml::Table =
            toml::from_str(text).with_context(|| t!("config.toml is not valid TOML"))?;
        let Some(lsp) = document.get("lsp") else {
            return Ok(config);
        };
        let lsp = lsp
            .as_table()
            .ok_or_else(|| anyhow!("{}", t!("[lsp] must be a table")))?;
        if let Some(install) = lsp.get("install") {
            config.install = match install.as_str() {
                Some("ask") => InstallPolicy::Ask,
                Some("always") => InstallPolicy::Always,
                Some("never") => InstallPolicy::Never,
                _ => bail!("{}", t!("[lsp] install must be ask, always or never")),
            };
        }
        for (language, value) in lsp {
            if language == "install_root" {
                crate::install::configured(Some(value))?;
                continue;
            }
            if language == "install" {
                continue;
            }
            let table = value
                .as_table()
                .ok_or_else(|| anyhow!("{}", t!("[lsp.{language}] must be a table", language)))?;
            let entry = config
                .servers
                .entry(language.clone())
                .or_insert_with(|| ServerConfig {
                    command: Vec::new(),
                    enabled: true,
                    install: true,
                    command_overridden: false,
                });
            if let Some(command) = table.get("command") {
                let items = command.as_array().ok_or_else(|| {
                    anyhow!(
                        "{}",
                        t!("[lsp.{language}] command must be a list", language)
                    )
                })?;
                let mut argv = Vec::new();
                for item in items {
                    let word = item.as_str().ok_or_else(|| {
                        anyhow!(
                            "{}",
                            t!("[lsp.{language}] command must hold strings", language)
                        )
                    })?;
                    argv.push(word.to_string());
                }
                if argv.is_empty() {
                    bail!("{}", t!("[lsp.{language}] command is empty", language));
                }
                entry.command = argv;
                entry.command_overridden = true;
            }
            if let Some(enabled) = table.get("enabled") {
                entry.enabled = enabled.as_bool().ok_or_else(|| {
                    anyhow!(
                        "{}",
                        t!("[lsp.{language}] enabled must be true or false", language)
                    )
                })?;
            }
            if let Some(install) = table.get("install") {
                entry.install = install.as_bool().ok_or_else(|| {
                    anyhow!(
                        "{}",
                        t!("[lsp.{language}] install must be true or false", language)
                    )
                })?;
            }
        }
        Ok(config)
    }

    /// Every configured language, enabled or not, with its command.
    pub fn languages(&self) -> impl Iterator<Item = (&str, &[String])> {
        self.servers
            .iter()
            .map(|(language, server)| (language.as_str(), server.command.as_slice()))
    }

    pub(crate) fn built_in(&self, language: &str) -> bool {
        language == "jx"
            && self.servers.get(language).is_some_and(|s| {
                !s.command_overridden || s.command == ["robotou", "jx-lsp", "--stdio"]
            })
    }

    /// Old settings sometimes name a standalone JX installation. Prefer it
    /// when present. Never take over an arbitrary command, path or extra flags.
    pub(crate) fn legacy_jx(&self, language: &str) -> bool {
        language == "jx"
            && self.server(language).is_some_and(|server| {
                let cmd = &server.command;
                cmd == &["jx-lsp"]
                    || cmd == &["jx-lsp", "--stdio"]
                    || cmd == &["jx", "lsp"]
                    || cmd == &["jx", "lsp", "--stdio"]
            })
    }

    /// The missing-server install policy.
    pub fn install_policy(&self) -> InstallPolicy {
        self.install
    }

    pub(crate) fn set_install_policy(&mut self, policy: InstallPolicy) {
        self.install = policy;
    }

    pub(crate) fn disable_install(&mut self, language: &str) {
        if let Some(server) = self.servers.get_mut(language) {
            server.install = false;
        }
    }

    /// The server for a language, when one is configured and enabled.
    pub fn server(&self, language: &str) -> Option<&ServerConfig> {
        self.servers
            .get(language)
            .filter(|server| server.enabled && !server.command.is_empty())
    }
}

pub use robotou_core::lsp::{language_for_document, language_for_path};

/// The `languageId` sent in `textDocument/didOpen` for a detected language.
pub fn language_id(language: &'static str, path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("tsx") => "typescriptreact",
        Some("jsx") => "javascriptreact",
        _ => language,
    }
}

/// The `languageId` sent for a language detected from the path alone.
pub fn language_id_for_path(path: &Path) -> Option<&'static str> {
    Some(language_id(language_for_path(path)?, path))
}

/// Files whose presence marks the root of a project in this language, nearest one wins.
pub fn root_markers(language: &str) -> &'static [&'static str] {
    match language {
        "rust" => &["Cargo.toml"],
        "python" => &["pyproject.toml", "setup.py"],
        "typescript" | "javascript" => &["package.json", "tsconfig.json"],
        "c" | "cpp" => &["compile_commands.json", "CMakeLists.txt"],
        "go" => &["go.mod"],
        "java" => &["pom.xml", "build.gradle", "build.gradle.kts"],
        "csharp" => &["global.json"],
        "php" => &["composer.json"],
        "ruby" => &["Gemfile"],
        "vue" | "svelte" => &["package.json"],
        "cmake" => &["CMakeLists.txt"],
        "kotlin" => &[
            "settings.gradle.kts",
            "settings.gradle",
            "build.gradle.kts",
            "build.gradle",
        ],
        "elixir" => &["mix.exs"],
        "swift" => &["Package.swift"],
        "haskell" => &["stack.yaml", "cabal.project"],
        "zig" => &["build.zig"],
        "dockerfile" => &[
            "compose.yaml",
            "compose.yml",
            "docker-compose.yaml",
            "docker-compose.yml",
        ],
        _ => &[],
    }
}

/// The project root for a file: the outermost directory with a marker file, between the file's
/// directory and `workspace` (inclusive). A file outside the workspace uses the nearest marker.
/// Without any marker the workspace root is used.
pub fn find_root(path: &Path, language: &str, workspace: &Path) -> PathBuf {
    let markers = root_markers(language);
    let has_marker = |dir: &Path| markers.iter().any(|marker| dir.join(marker).is_file());
    let inside = path.starts_with(workspace);
    let mut found: Option<PathBuf> = None;
    let mut dir = path.parent();
    while let Some(current) = dir {
        if has_marker(current) {
            found = Some(current.to_path_buf());
            if !inside {
                break;
            }
        }
        if current == workspace {
            break;
        }
        dir = current.parent();
    }
    found.unwrap_or_else(|| workspace.to_path_buf())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    thread_local! {
        static TEST_ROOT: tempfile::TempDir = tempfile::Builder::new()
            .prefix("robotou-lsp-root-")
            .tempdir()
            .unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        TEST_ROOT.with(|root| {
            let dir = root.path().join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        })
    }

    #[test]
    fn defaults_cover_the_spec_servers() {
        let config = LspConfig::defaults();
        assert_eq!(config.server("rust").unwrap().command, ["rust-analyzer"]);
        assert_eq!(
            config.server("python").unwrap().command,
            ["pyright-langserver", "--stdio"]
        );
        assert_eq!(config.server("c").unwrap().command, ["clangd"]);
        assert_eq!(
            config.server("toml").unwrap().command,
            ["taplo", "lsp", "stdio"]
        );
        assert_eq!(
            config.server("json").unwrap().command,
            ["vscode-json-language-server", "--stdio"]
        );
        assert_eq!(
            config.server("bash").unwrap().command,
            ["bash-language-server", "start"]
        );
        assert_eq!(config.server("zig").unwrap().command, ["zls"]);
        assert!(config.server("cobol").is_none());
    }

    #[test]
    fn toml_overrides_command_and_enabled() {
        let text = r#"
            theme = "dark"
            [lsp.rust]
            command = ["ra-multiplex", "client"]
            [lsp]
            install = "always"
            [lsp.python]
            enabled = false
            install = false
            [lsp.zig]
            command = ["zls-custom"]
        "#;
        let config = LspConfig::from_toml(text).unwrap();
        assert_eq!(
            config.server("rust").unwrap().command,
            ["ra-multiplex", "client"]
        );
        assert!(config.server("python").is_none());
        assert_eq!(config.server("zig").unwrap().command, ["zls-custom"]);
        assert!(config.server("zig").unwrap().command_overridden);
        assert_eq!(config.install_policy(), InstallPolicy::Always);
        assert!(!config.servers["python"].install);
        // Untouched entries keep their defaults.
        assert_eq!(config.server("go").unwrap().command, ["gopls"]);
    }

    #[test]
    fn bad_overrides_are_errors() {
        assert!(LspConfig::from_toml("[lsp.rust]\ncommand = \"rust-analyzer\"").is_err());
        assert!(LspConfig::from_toml("[lsp.rust]\ncommand = []").is_err());
        assert!(LspConfig::from_toml("[lsp.rust]\nenabled = \"yes\"").is_err());
        assert!(LspConfig::from_toml("[lsp.rust]\ninstall = \"yes\"").is_err());
        assert!(LspConfig::from_toml("[lsp]\ninstall = \"sometimes\"").is_err());
        assert!(LspConfig::from_toml("[lsp]\ninstall_root = ''").is_ok());
        assert!(LspConfig::from_toml("[lsp]\ninstall_root = '../unsafe'").is_err());
        assert!(LspConfig::from_toml("lsp = 3").is_err());
        assert!(LspConfig::from_toml("not = [valid").is_err());
        assert!(LspConfig::from_toml("").is_ok());
    }

    #[test]
    fn jx_is_embedded_unless_disabled_or_overridden() {
        let defaults = LspConfig::defaults();
        assert_eq!(language_id_for_path(Path::new("main.jx")), Some("jx"));
        assert!(defaults.built_in("jx"));
        let server = defaults.server("jx").unwrap();
        assert_eq!(server.command, ["robotou", "jx-lsp", "--stdio"]);
        assert!(!server.install);
        let custom = LspConfig::from_toml("[lsp.jx]\ncommand = ['jx', 'lsp']").unwrap();
        assert!(!custom.built_in("jx"));
        assert_eq!(custom.server("jx").unwrap().command, ["jx", "lsp"]);
        let off = LspConfig::from_toml("[lsp.jx]\nenabled = false").unwrap();
        assert!(off.server("jx").is_none());
    }

    #[test]
    fn languages_from_extensions() {
        assert_eq!(language_for_path(Path::new("a/b.rs")), Some("rust"));
        assert_eq!(language_for_path(Path::new("x.PY")), Some("python"));
        assert_eq!(language_for_path(Path::new("x.tsx")), Some("typescript"));
        assert_eq!(language_for_path(Path::new("x.jsx")), Some("javascript"));
        assert_eq!(language_for_path(Path::new("x.h")), Some("c"));
        assert_eq!(language_for_path(Path::new("x.hpp")), Some("cpp"));
        assert_eq!(language_for_path(Path::new("x.go")), Some("go"));
        assert_eq!(language_for_path(Path::new("Cargo.toml")), Some("toml"));
        assert_eq!(language_for_path(Path::new("README.md")), Some("markdown"));
        assert_eq!(language_for_path(Path::new("Makefile")), Some("make"));
        assert_eq!(
            language_for_path(Path::new("Dockerfile.dev")),
            Some("dockerfile")
        );
        assert_eq!(
            language_id_for_path(Path::new("x.tsx")),
            Some("typescriptreact")
        );
        assert_eq!(language_id_for_path(Path::new("x.ts")), Some("typescript"));
    }

    #[test]
    fn root_is_the_outermost_marker_inside_the_workspace() {
        let ws = temp_dir("root-outer");
        fs::write(ws.join("Cargo.toml"), "[workspace]").unwrap();
        let member = ws.join("crates").join("core");
        fs::create_dir_all(member.join("src")).unwrap();
        fs::write(member.join("Cargo.toml"), "[package]").unwrap();
        let file = member.join("src").join("lib.rs");
        fs::write(&file, "").unwrap();
        assert_eq!(find_root(&file, "rust", &ws), ws);
    }

    #[test]
    fn root_falls_back_to_the_workspace() {
        let ws = temp_dir("root-fallback");
        let file = ws.join("scripts").join("run.py");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "").unwrap();
        assert_eq!(find_root(&file, "python", &ws), ws);
        assert_eq!(find_root(&file, "go", &ws), ws);
    }

    #[test]
    fn root_for_a_file_outside_the_workspace_uses_the_nearest_marker() {
        let base = temp_dir("root-outside");
        let other = base.join("other");
        let nested = other.join("pkg");
        fs::create_dir_all(&nested).unwrap();
        fs::write(other.join("go.mod"), "module x").unwrap();
        fs::write(nested.join("main.go"), "").unwrap();
        let ws = base.join("ws");
        fs::create_dir_all(&ws).unwrap();
        assert_eq!(find_root(&nested.join("main.go"), "go", &ws), other);
    }
}
