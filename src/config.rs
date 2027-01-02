use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use tracing::warn;

/// Local client pointer configuration stored at `~/.config/everyd/config.yaml` (no secrets).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientConfig {
    pub database_url: String,
}

/// Resolves the path to the local Everyd client configuration file.
///
/// Checks `EVERYD_CONFIG`, then `$XDG_CONFIG_HOME/everyd/config.yaml`, then
/// `$HOME/.config/everyd/config.yaml`.
pub fn config_path() -> Result<PathBuf> {
    if let Ok(path) = std::env::var("EVERYD_CONFIG")
        && !path.trim().is_empty()
    {
        return Ok(PathBuf::from(path.trim()));
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Ok(PathBuf::from(xdg.trim()).join("everyd").join("config.yaml"));
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return Ok(PathBuf::from(home.trim())
            .join(".config")
            .join("everyd")
            .join("config.yaml"));
    }
    bail!("cannot determine config path: set EVERYD_CONFIG, XDG_CONFIG_HOME, or HOME")
}

/// Loads `~/.config/everyd/config.yaml` if present and valid.
#[must_use]
pub fn load_client_config() -> Option<ClientConfig> {
    let path = match config_path() {
        Ok(p) => p,
        Err(e) => {
            warn!(error = %e, "skipping local client config");
            return None;
        }
    };
    if !path.exists() {
        return None;
    }
    let raw = match fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) => {
            warn!(path = %path.display(), error = %e, "failed to read local client config");
            return None;
        }
    };
    match serde_yaml_ng::from_str::<ClientConfig>(&raw) {
        Ok(cfg) if !cfg.database_url.trim().is_empty() => Some(cfg),
        Ok(_) => None,
        Err(e) => {
            warn!(path = %path.display(), error = %e, "failed to parse local client config");
            None
        }
    }
}

/// Persists the passwordless state store URL to `~/.config/everyd/config.yaml`.
pub fn save_client_config(database_url: &str) -> Result<PathBuf> {
    let path = config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let body = serde_yaml_ng::to_string(&ClientConfig {
        database_url: database_url.to_string(),
    })
    .context("failed to serialize client config")?;
    fs::write(&path, body).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}
