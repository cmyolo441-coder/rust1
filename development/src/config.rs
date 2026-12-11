use anyhow::{Context, bail};
use serde::Deserialize;
use std::{fs, path::Path};
use url::Url;

#[derive(Clone, Debug, Deserialize)]
pub struct AppConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

impl AppConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let contents = fs::read_to_string(path).with_context(|| {
            format!(
                "Could not read {}. Copy config.example.toml to config.toml and add your API key.",
                path.display()
            )
        })?;
        let config: Self = toml::from_str(&contents)
            .with_context(|| format!("Invalid TOML in {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.api_key.trim().is_empty() || self.api_key == "replace-with-your-api-key" {
            bail!("Set api_key in config.toml before starting the app");
        }
        if self.model.trim().is_empty() {
            bail!("model in config.toml cannot be empty");
        }
        if self.reasoning_effort.as_deref().is_some_and(|effort| {
            !matches!(
                effort,
                "none" | "minimal" | "low" | "medium" | "high" | "xhigh"
            )
        }) {
            bail!("reasoning_effort must be one of: none, minimal, low, medium, high, xhigh");
        }

        let url = Url::parse(&self.base_url).context("base_url must be a valid absolute URL")?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!("base_url must use http or https and must not contain a query or fragment");
        }
        Ok(())
    }

    pub fn chat_completions_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }

    pub fn parse_reasoning_effort(value: &str) -> anyhow::Result<Option<String>> {
        let value = value.trim().to_ascii_lowercase();
        match value.as_str() {
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" => Ok(Some(value)),
            "off" => Ok(None),
            _ => bail!("Use none, minimal, low, medium, high, xhigh, or off"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(api_key: &str, base_url: &str, model: &str) -> AppConfig {
        AppConfig {
            api_key: api_key.to_owned(),
            base_url: base_url.to_owned(),
            model: model.to_owned(),
            reasoning_effort: None,
        }
    }

    #[test]
    fn validates_and_builds_endpoint() {
        let config = config("secret", "https://example.com/v1/", "model-a");
        assert!(config.validate().is_ok());
        assert_eq!(
            config.chat_completions_url(),
            "https://example.com/v1/chat/completions"
        );
    }

    #[test]
    fn rejects_placeholder_key_and_invalid_url() {
        assert!(
            config("replace-with-your-api-key", "https://example.com/v1", "m")
                .validate()
                .is_err()
        );
        assert!(config("secret", "file:///tmp/api", "m").validate().is_err());
    }

    #[test]
    fn loads_toml_configuration() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            "api_key = \"secret\"\nbase_url = \"https://example.com/v1\"\nmodel = \"model-a\"\n",
        )
        .expect("write config");

        let loaded = AppConfig::load(&path).expect("valid config");
        assert_eq!(loaded.model, "model-a");
        assert_eq!(loaded.reasoning_effort, None);

        fs::write(
            &path,
            "api_key = \"secret\"\nbase_url = \"https://example.com/v1\"\nmodel = \"model-a\"\nreasoning_effort = \"high\"\n",
        )
        .expect("write config with effort");
        let loaded = AppConfig::load(&path).expect("valid config with effort");
        assert_eq!(loaded.reasoning_effort.as_deref(), Some("high"));

        fs::write(
            &path,
            "api_key = \"secret\"\nbase_url = \"https://example.com/v1\"\nmodel = \"model-a\"\nreasoning_effort = \"ultra\"\n",
        )
        .expect("write invalid effort config");
        assert!(AppConfig::load(&path).is_err());
    }

    #[test]
    fn validates_optional_reasoning_effort() {
        let mut config = config("secret", "https://example.com/v1", "model-a");
        for effort in ["none", "minimal", "medium", "xhigh"] {
            config.reasoning_effort = Some(effort.to_owned());
            assert!(config.validate().is_ok(), "accepted effort: {effort}");
        }

        config.reasoning_effort = Some("ultra".to_owned());
        assert!(config.validate().is_err());
    }

    #[test]
    fn parses_runtime_effort_values_and_off_mode() {
        assert_eq!(
            AppConfig::parse_reasoning_effort(" high ").expect("valid effort"),
            Some("high".to_owned())
        );
        assert_eq!(
            AppConfig::parse_reasoning_effort("minimal").expect("minimal"),
            Some("minimal".to_owned())
        );
        assert_eq!(
            AppConfig::parse_reasoning_effort("xhigh").expect("xhigh"),
            Some("xhigh".to_owned())
        );
        assert_eq!(AppConfig::parse_reasoning_effort("off").expect("off"), None);
        assert_eq!(
            AppConfig::parse_reasoning_effort("none").expect("none"),
            Some("none".to_owned())
        );
        assert!(AppConfig::parse_reasoning_effort("ultra").is_err());
    }
}
