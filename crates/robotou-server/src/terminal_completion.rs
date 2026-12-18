//! Dormant immutable terminal-completion context contracts.
//!
//! This module validates explicit owning-shell context only. Parsing, collection, caching,
//! workers, processes, and production callers are intentionally absent.

use std::collections::BTreeMap;
use std::fmt;

use robotou_core::shell_integration::{LaunchToken, PathFlavor, ShellKind};
use robotou_core::terminal_completion::{MappedPath, ShellPath, ValidationError};

#[derive(Clone, PartialEq, Eq)]
pub struct CacheScope {
    workspace: u64,
    host: u64,
    connection_epoch: u64,
    attachment_epoch: u64,
    launch: LaunchToken,
    context_generation: u64,
}
impl CacheScope {
    pub fn new(
        workspace: u64,
        host: u64,
        connection_epoch: u64,
        attachment_epoch: u64,
        launch: LaunchToken,
        context_generation: u64,
    ) -> Self {
        Self {
            workspace,
            host,
            connection_epoch,
            attachment_epoch,
            launch,
            context_generation,
        }
    }
}
impl fmt::Debug for CacheScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheScope")
            .field("workspace", &self.workspace)
            .field("host", &self.host)
            .field("connection_epoch", &self.connection_epoch)
            .field("attachment_epoch", &self.attachment_epoch)
            .field("launch", &self.launch)
            .field("context_generation", &self.context_generation)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ReportedCommandNames {
    builtins: Vec<String>,
    aliases: Vec<String>,
    functions: Vec<String>,
}
impl ReportedCommandNames {
    pub fn new(
        builtins: Vec<String>,
        aliases: Vec<String>,
        functions: Vec<String>,
    ) -> Result<Self, ValidationError> {
        let total = builtins
            .len()
            .saturating_add(aliases.len())
            .saturating_add(functions.len());
        if total > 1024 {
            return Err(ValidationError::TooMany);
        }
        let bytes = builtins
            .iter()
            .chain(&aliases)
            .chain(&functions)
            .map(|s| s.len())
            .sum::<usize>();
        if bytes > 32_768 {
            return Err(ValidationError::TooLarge);
        }
        let filter = |names: Vec<String>| {
            names
                .into_iter()
                .filter(|name| name.len() <= 1024 && valid_command(name))
                .collect()
        };
        Ok(Self {
            builtins: filter(builtins),
            aliases: filter(aliases),
            functions: filter(functions),
        })
    }
    fn iter(&self) -> impl Iterator<Item = &String> {
        self.builtins
            .iter()
            .chain(&self.aliases)
            .chain(&self.functions)
    }
}
impl fmt::Debug for ReportedCommandNames {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReportedCommandNames")
            .field("builtins", &self.builtins.len())
            .field("aliases", &self.aliases.len())
            .field("functions", &self.functions.len())
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CompletionContext {
    scope: CacheScope,
    shell: ShellKind,
    cwd: MappedPath,
    home: Option<MappedPath>,
    path: Option<String>,
    names: Option<ReportedCommandNames>,
    ssh_env: BTreeMap<String, String>,
    directory_mappings: Vec<MappedPath>,
}
impl CompletionContext {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        scope: CacheScope,
        shell: ShellKind,
        cwd: MappedPath,
        home: Option<MappedPath>,
        path: Option<String>,
        names: Option<ReportedCommandNames>,
        ssh_env: BTreeMap<String, String>,
        directory_mappings: Vec<MappedPath>,
    ) -> Result<Self, ValidationError> {
        let value = Self {
            scope,
            shell,
            cwd,
            home,
            path,
            names,
            ssh_env,
            directory_mappings,
        };
        value.validate()?;
        Ok(value)
    }
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.directory_mappings.len() > 64 || self.ssh_env.len() > 64 {
            return Err(ValidationError::TooMany);
        }
        if !absolute_shell(self.cwd.shell())
            || self.home.as_ref().is_some_and(|p| {
                !absolute_shell(p.shell())
                    || p.shell().flavor() != self.cwd.shell().flavor()
                    || p.native().flavor() != self.cwd.native().flavor()
            })
            || self.directory_mappings.iter().any(|p| {
                !absolute_shell(p.shell())
                    || p.shell().flavor() != self.cwd.shell().flavor()
                    || p.native().flavor() != self.cwd.native().flavor()
            })
        {
            return Err(ValidationError::InvalidShape);
        }
        let mut bytes = self.cwd.shell().text().len() + self.cwd.native().text().len();
        if let Some(home) = &self.home {
            bytes = bytes.saturating_add(home.shell().text().len() + home.native().text().len())
        }
        if let Some(path) = &self.path {
            if !valid_text(path) {
                return Err(ValidationError::ForbiddenCharacter);
            }
            bytes = bytes.saturating_add(path.len())
        }
        for (key, value) in &self.ssh_env {
            if key.len() > 256 || value.len() > 4096 {
                return Err(ValidationError::TooLong);
            }
            if !valid_text(key) || !valid_text(value) {
                return Err(ValidationError::ForbiddenCharacter);
            }
            bytes = bytes.saturating_add(key.len() + value.len())
        }
        for p in &self.directory_mappings {
            bytes = bytes.saturating_add(p.shell().text().len() + p.native().text().len())
        }
        if let Some(names) = &self.names {
            bytes = bytes.saturating_add(names.iter().map(|s| s.len()).sum::<usize>())
        }
        if bytes > 32_768 {
            return Err(ValidationError::TooLarge);
        }
        Ok(())
    }
    pub fn scope(&self) -> &CacheScope {
        &self.scope
    }
    pub fn shell(&self) -> ShellKind {
        self.shell
    }
    pub fn cwd(&self) -> &MappedPath {
        &self.cwd
    }
    pub fn home(&self) -> Option<&MappedPath> {
        self.home.as_ref()
    }
}
impl fmt::Debug for CompletionContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionContext")
            .field("scope", &self.scope)
            .field("shell", &self.shell)
            .field("cwd", &self.cwd)
            .field("has_home", &self.home.is_some())
            .field("has_path", &self.path.is_some())
            .field("has_names", &self.names.is_some())
            .field("ssh_env_count", &self.ssh_env.len())
            .field("mapping_count", &self.directory_mappings.len())
            .finish()
    }
}

fn absolute_shell(path: &ShellPath) -> bool {
    match path.flavor() {
        PathFlavor::Unix | PathFlavor::Msys => path.text().starts_with('/'),
        PathFlavor::Windows => windows_absolute(path.text()),
    }
}
fn windows_absolute(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && matches!(b[2], b'/' | b'\\')
        && !s.starts_with("\\\\")
        && !s.starts_with("//")
        && !s.starts_with("\\\\?\\")
}
fn valid_text(s: &str) -> bool {
    !s.chars().any(|c| {
        c.is_control()
            || matches!(c,'\u{2028}'|'\u{2029}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
    })
}

fn valid_command(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 1024
        && valid_text(name)
        && !name.contains(['/', '\\', '='])
        && !matches!(
            name,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "for"
                | "while"
                | "until"
                | "do"
                | "done"
                | "case"
                | "esac"
                | "in"
                | "select"
                | "function"
                | "time"
                | "coproc"
                | "!"
                | "{"
                | "}"
                | "[["
                | "]]"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::terminal_completion::{NativePath, NativePathFlavor};

    #[test]
    fn reported_names_filter_individual_invalid_rows_after_raw_cap() {
        let names = ReportedCommandNames::new(
            vec!["valid".into(), "bad/name".into(), "x".repeat(1025)],
            vec!["also-valid".into(), "if".into()],
            Vec::new(),
        )
        .unwrap();
        assert_eq!(
            names.iter().map(String::as_str).collect::<Vec<_>>(),
            ["valid", "also-valid"]
        );
        assert_eq!(
            ReportedCommandNames::new(vec!["x".into(); 1025], Vec::new(), Vec::new()),
            Err(ValidationError::TooMany)
        );
        assert_eq!(
            ReportedCommandNames::new(vec!["/".into(); 1025], Vec::new(), Vec::new()),
            Err(ValidationError::TooMany)
        );
    }

    #[test]
    fn server_completion_debug_redacts_all_nested_live_values() {
        let secret = "SECRETSENTINEL";
        let scope = CacheScope::new(1, 2, 3, 4, LaunchToken::new(secret.into()).unwrap(), 5);
        assert!(!format!("{scope:?}").contains(secret));
        let names = ReportedCommandNames::new(
            vec![secret.into()],
            vec![format!("{secret}alias")],
            vec![format!("{secret}function")],
        )
        .unwrap();
        assert!(!format!("{names:?}").contains(secret));
        let cwd = MappedPath::new(
            ShellPath::new(PathFlavor::Unix, format!("/{secret}")).unwrap(),
            NativePath::new(NativePathFlavor::Unix, format!("/{secret}")).unwrap(),
        )
        .unwrap();
        let mut env = BTreeMap::new();
        env.insert("SECRET_ENV".into(), secret.into());
        let completion_context = CompletionContext::new(
            scope,
            ShellKind::Bash,
            cwd.clone(),
            Some(cwd.clone()),
            Some(format!("/{secret}/bin")),
            Some(names),
            env,
            vec![cwd],
        )
        .unwrap();
        assert!(!format!("{completion_context:?}").contains(secret));
    }
}
