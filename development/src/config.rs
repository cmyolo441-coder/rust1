use anyhow::{Context, bail};
use serde::Deserialize;
use std::{fs, path::Path};
use url::Url;

#[derive(Clone, Debug, Deserialize)]
pub struct AppConfig {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(api_key: &str, base_url: &str, model: &str) -> AppConfig {
        AppConfig {
            api_key: api_key.to_owned(),
            base_url: base_url.to_owned(),
            model: model.to_owned(),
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
    }
}
