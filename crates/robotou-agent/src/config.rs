//! Pure configuration validation: no environment credentials, clients or network requests.
use robotou_core::t;
use serde::Deserialize;

use crate::{
    chat::DEFAULT_MAX_TOOL_ROUNDS,
    provider::{configured, ProviderConfig},
};

/// The effort levels accepted both at startup and by the agent effort command.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

pub fn validate_effort(level: &str) -> Result<(), String> {
    if EFFORTS.contains(&level) {
        Ok(())
    } else {
        Err(t!(
            "effort must be one of {efforts}",
            efforts = EFFORTS.join(", ")
        ))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AgentSettings {
    pub provider: String,
    pub effort: String,
    pub max_tool_rounds: u32,
    pub show_pages: bool,
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            provider: "claude".into(),
            effort: "medium".into(),
            max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            show_pages: true,
        }
    }
}

impl AgentSettings {
    /// Parse the agent section and providers together, without looking up API keys.
    pub fn from_toml(text: &str) -> Result<(Self, Vec<ProviderConfig>), String> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            agent: AgentSettings,
            #[serde(default)]
            providers: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
        }
        let settings: File = toml::from_str(text).map_err(|e| format!("[agent]: {e}"))?;
        let mut providers = configured(text).map_err(|e| t!("providers: {e}", e))?;
        let agent = settings.agent;
        // The keyless local preset builds even when no server was configured.
        if agent.provider != "ollama" && !settings.providers.contains_key("ollama") {
            providers.retain(|cfg| cfg.name != "ollama");
        }
        if !providers.iter().any(|p| p.name == agent.provider) {
            return Err(t!(
                "[agent] provider '{name}' is not configured",
                name = agent.provider
            ));
        }
        validate_effort(&agent.effort)?;
        if !(1..=100).contains(&agent.max_tool_rounds) {
            return Err(t!(
                "[agent] max_tool_rounds must be a whole number from 1 to 100"
            ));
        }
        Ok((agent, providers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_validation_needs_no_credentials() {
        let (agent, providers) = AgentSettings::from_toml("[agent]\nprovider='custom'\n[providers.custom]\nkind='openai'\nbase_url='http://localhost:1234/v1'\nmodel='test'\napi_key_env='ROBOTOU_NO_SUCH_ENV_VAR'").unwrap();
        assert_eq!(agent.provider, "custom");
        assert_eq!(providers.last().unwrap().name, "custom");
    }
    #[test]
    fn bad_agent_types_and_ranges_are_rejected() {
        for text in [
            "agent=1",
            "[agent]\nprovider=42",
            "[agent]\neffort='bad'",
            "[agent]\nmax_tool_rounds=0",
            "[agent]\nmax_tool_rounds=101",
            "[agent]\nshow_pages='false'",
            "[agent]\nprovider='missing'",
        ] {
            assert!(AgentSettings::from_toml(text).is_err(), "{text}");
        }
        assert!(AgentSettings::from_toml("").is_ok());
    }
}
