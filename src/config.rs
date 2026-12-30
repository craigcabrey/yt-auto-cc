use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

fn default_language() -> String {
    "en".to_string()
}

fn default_remote_name() -> String {
    "yt-auto-cc".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default)]
    pub re_enable_on_drop: bool,
    #[serde(default = "default_remote_name")]
    pub remote_name: String,
    #[serde(default)]
    pub devices: Vec<DeviceConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            language: default_language(),
            re_enable_on_drop: false,
            remote_name: default_remote_name(),
            devices: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceConfig {
    pub name: String,
    pub screen_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub re_enable_on_drop: Option<bool>,
}

impl DeviceConfig {
    pub fn effective_language(&self, global: &str) -> String {
        self.language
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(global)
            .to_string()
    }

    pub fn effective_re_enable_on_drop(&self, global: bool) -> bool {
        self.re_enable_on_drop.unwrap_or(global)
    }
}

pub fn default_config_path() -> Result<PathBuf> {
    let home = dirs::home_dir().ok_or_else(|| anyhow!("Could not determine home directory"))?;
    Ok(home.join(".config").join("yt-auto-cc").join("config.toml"))
}

pub fn resolve_config_path(override_path: Option<PathBuf>) -> Result<PathBuf> {
    match override_path {
        Some(path) => Ok(path),
        None => default_config_path(),
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file {}", path.display()))?;
        let cfg: Config = toml::from_str(&content)
            .with_context(|| format!("Failed to parse TOML config {}", path.display()))?;
        Ok(cfg)
    }

    pub fn load_or_default(path: &Path) -> Result<Self> {
        if path.exists() {
            Self::load(path)
        } else {
            Ok(Self::default())
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create config directory {}", parent.display())
            })?;
        }
        let serialized = toml::to_string_pretty(self).context("Failed to serialize config TOML")?;
        fs::write(path, serialized)
            .with_context(|| format!("Failed to write config file {}", path.display()))?;
        Ok(())
    }

    /// Inserts a device or updates the existing entry matching `screen_id`.
    /// Returns `true` if a new entry was inserted, `false` if an existing one was updated.
    pub fn upsert_device(&mut self, name: String, screen_id: String) -> bool {
        if let Some(existing) = self.devices.iter_mut().find(|d| d.screen_id == screen_id) {
            existing.name = name;
            false
        } else {
            self.devices.push(DeviceConfig {
                name,
                screen_id,
                language: None,
                re_enable_on_drop: None,
            });
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_config_and_upsert() {
        let mut cfg = Config::default();
        assert_eq!(cfg.language, "en");
        assert!(!cfg.re_enable_on_drop);
        assert!(cfg.upsert_device("Living Room TV".into(), "screen-1".into()));
        assert!(!cfg.upsert_device("Living Room".into(), "screen-1".into()));
        assert_eq!(cfg.devices.len(), 1);
        assert_eq!(cfg.devices[0].name, "Living Room");

        let toml_str = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(parsed.devices.len(), 1);
        assert_eq!(parsed.devices[0].effective_language(&parsed.language), "en");
        assert!(!parsed.devices[0].effective_re_enable_on_drop(parsed.re_enable_on_drop));
    }

    #[test]
    fn device_overrides_global_defaults() {
        let dev = DeviceConfig {
            name: "Bedroom".into(),
            screen_id: "s2".into(),
            language: Some("en-US".into()),
            re_enable_on_drop: Some(true),
        };
        assert_eq!(dev.effective_language("es"), "en-US");
        assert!(dev.effective_re_enable_on_drop(false));
    }
}
