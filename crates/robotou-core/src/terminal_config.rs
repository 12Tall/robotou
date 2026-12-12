//! Portable terminal-completion settings shared by the app, terminal and host server.

use serde::{Deserialize, Serialize};

/// How robotou may retain shell-confirmed commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalHistory {
    /// Keep a bounded, volatile ring for this robotou run.
    #[default]
    Session,
    /// Do not retain command lines.
    Off,
}

/// Settings that affect newly launched terminal shells.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalConfig {
    /// Ghost text and explicit terminal completion are enabled when the adapter is safe.
    pub suggestions: bool,
    pub history: TerminalHistory,
    /// Full-line shell globs excluded in addition to the built-in privacy rules.
    pub history_ignore: Vec<String>,
    /// Explicit local shell executable. `None` uses the host default.
    pub shell: Option<String>,
    /// Load an installed bash-completion library when Bash has not initialized one.
    pub load_bash_completion: bool,
    /// Permit the bounded remote login-environment bootstrap (implemented in pass 3).
    pub login_environment: bool,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            suggestions: true,
            history: TerminalHistory::Session,
            history_ignore: Vec::new(),
            shell: None,
            load_bash_completion: true,
            login_environment: true,
        }
    }
}

impl TerminalConfig {
    /// Reject values that cannot be safely carried as one executable name or one shell pattern.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self
            .shell
            .as_deref()
            .is_some_and(|shell| shell.is_empty() || shell.chars().any(char::is_control))
        {
            return Err("terminal.shell must be a nonempty single-line executable");
        }
        if self
            .history_ignore
            .iter()
            .any(|pattern| pattern.chars().any(char::is_control))
        {
            return Err("terminal.history_ignore entries must be single-line patterns");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_enable_features_without_persistent_history() {
        let config = TerminalConfig::default();
        assert!(config.suggestions && config.load_bash_completion);
        assert_eq!(config.history, TerminalHistory::Session);
        assert!(config.shell.is_none());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn old_and_partial_config_get_safe_defaults() {
        let config: TerminalConfig = toml::from_str("history = 'off'\n").unwrap();
        assert_eq!(config.history, TerminalHistory::Off);
        assert!(config.suggestions && config.load_bash_completion);
    }

    #[test]
    fn control_bearing_values_are_refused() {
        let config = TerminalConfig {
            shell: Some("bash\n-c".into()),
            ..TerminalConfig::default()
        };
        assert!(config.validate().is_err());
    }
}
