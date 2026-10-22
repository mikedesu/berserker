//! Configuration resolution.
//!
//! Precedence (highest wins): CLI flag > environment variable > config file >
//! built-in default. The model name and base URL are never hardcoded into the
//! request path — they always flow through here.
//!
//! API keys come from the environment, never from the committed tree. A key in
//! the config file is honoured as a last resort, but `~/.config/berserker/`
//! and `config.toml` are git-ignored for exactly this reason.

use std::path::PathBuf;

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::Deserialize;

/// Default provider endpoint (DeepSeek is OpenAI-compatible; `/v1` is optional).
pub const DEFAULT_BASE_URL: &str = "https://api.deepseek.com";
/// Default model. Always overridable — providers rotate aliases.
pub const DEFAULT_MODEL: &str = "deepseek-chat";

/// Fully-resolved runtime configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
}

/// The on-disk `config.toml` shape. Everything optional so a partial (or
/// missing) file is fine.
#[derive(Debug, Default, Deserialize)]
pub struct FileConfig {
    #[serde(default)]
    pub provider: ProviderFile,
}

#[derive(Debug, Default, Deserialize)]
pub struct ProviderFile {
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
}

impl Config {
    /// Pure resolver — no I/O — so precedence is unit-testable.
    ///
    /// `get_env` is the environment accessor (injected for testability).
    pub fn resolve(
        file: FileConfig,
        get_env: impl Fn(&str) -> Option<String>,
        cli_model: Option<String>,
        cli_base_url: Option<String>,
    ) -> Config {
        let base_url = cli_base_url
            .or_else(|| get_env("BERSERKER_BASE_URL"))
            .or(file.provider.base_url)
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());

        let model = cli_model
            .or_else(|| get_env("BERSERKER_MODEL"))
            .or(file.provider.model)
            .unwrap_or_else(|| DEFAULT_MODEL.to_string());

        // Generic key wins over the provider-specific one; file is last resort.
        let api_key = get_env("BERSERKER_API_KEY")
            .or_else(|| get_env("DEEPSEEK_API_KEY"))
            .or(file.provider.api_key);

        Config {
            base_url,
            model,
            api_key,
        }
    }
}

/// Path to the config file: `$BERSERKER_CONFIG` if set, else
/// `~/.config/berserker/config.toml`.
pub fn config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BERSERKER_CONFIG") {
        return Some(PathBuf::from(p));
    }
    ProjectDirs::from("", "evildojo", "berserker").map(|dirs| dirs.config_dir().join("config.toml"))
}

/// Load and resolve configuration from disk + environment + CLI overrides.
/// A missing config file is not an error (defaults are used).
pub fn load(cli_model: Option<String>, cli_base_url: Option<String>) -> Result<Config> {
    let file = match config_path() {
        Some(path) if path.exists() => {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading config {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("parsing config {}", path.display()))?
        }
        _ => FileConfig::default(),
    };
    Ok(Config::resolve(
        file,
        |k| std::env::var(k).ok(),
        cli_model,
        cli_base_url,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn defaults_when_nothing_set() {
        let cfg = Config::resolve(FileConfig::default(), |_| None, None, None);
        assert_eq!(cfg.base_url, DEFAULT_BASE_URL);
        assert_eq!(cfg.model, DEFAULT_MODEL);
        assert!(cfg.api_key.is_none());
    }

    #[test]
    fn file_overrides_default() {
        let file = FileConfig {
            provider: ProviderFile {
                base_url: Some("https://file.example".into()),
                ..Default::default()
            },
        };
        let cfg = Config::resolve(file, |_| None, None, None);
        assert_eq!(cfg.base_url, "https://file.example");
    }

    #[test]
    fn env_overrides_file() {
        let file = FileConfig {
            provider: ProviderFile {
                model: Some("file-model".into()),
                ..Default::default()
            },
        };
        let cfg = Config::resolve(
            file,
            env_from(&[("BERSERKER_MODEL", "env-model")]),
            None,
            None,
        );
        assert_eq!(cfg.model, "env-model");
    }

    #[test]
    fn cli_overrides_env() {
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("BERSERKER_MODEL", "env-model")]),
            Some("cli-model".into()),
            None,
        );
        assert_eq!(cfg.model, "cli-model");
    }

    #[test]
    fn generic_api_key_beats_provider_specific() {
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[
                ("DEEPSEEK_API_KEY", "dsk"),
                ("BERSERKER_API_KEY", "generic"),
            ]),
            None,
            None,
        );
        assert_eq!(cfg.api_key.as_deref(), Some("generic"));
    }

    #[test]
    fn deepseek_key_used_when_no_generic() {
        let cfg = Config::resolve(
            FileConfig::default(),
            env_from(&[("DEEPSEEK_API_KEY", "dsk")]),
            None,
            None,
        );
        assert_eq!(cfg.api_key.as_deref(), Some("dsk"));
    }
}
