//! TOML settings for freefall-win-gui (`%APPDATA%\freefall-win-gui\config.toml`).
//! Mirrors the macOS Settings panes (General / Voice / Models / Safety /
//! Shortcuts / Privacy) — see docs/WINDOWS_GUI_SPEC.md section 4.5.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub brain: BrainConfig,
    pub provider: ProviderConfig,
    /// dry-run | background | drive | guide (dry-run is the protocol default).
    pub mode: String,
    pub shortcuts: ShortcutsConfig,
    /// Drive consent (spec 3.7): the user confirmed that Freefall may move
    /// the real mouse and keyboard. Granted once through the Command Box
    /// consent dialog; drive mode stays refused until then.
    pub drive_consent: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            brain: BrainConfig::default(),
            provider: ProviderConfig::default(),
            mode: "dry-run".to_string(),
            shortcuts: ShortcutsConfig::default(),
            drive_consent: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BrainConfig {
    pub host: String,
    pub port: u16,
    /// Start the brain automatically when nothing listens on the port.
    pub auto_start: bool,
    /// Path to the brain's Python. None: look for `python` on PATH. In the
    /// upstream MSI install this is `<install>\brain\python\python.exe`.
    pub python: Option<String>,
    /// Extra `freefall.cli serve` arguments (e.g. --only-named-hosted).
    pub serve_args: Vec<String>,
}

impl Default for BrainConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 8765,
            auto_start: true,
            python: None,
            serve_args: vec!["--only-named-hosted".to_string()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// Provider name as in FreefallCore/BrainLaunch.swift::providers:
    /// OpenRouter, OpenAI, Anthropic, Gemini, DeepSeek, Local (ollama),
    /// ChatGPT, Demo (fake, scripted, dry-run only).
    pub name: String,
    pub model: String,
    /// Environment variable holding the API key (e.g. OPENAI_API_KEY).
    /// Keys are stored in the Windows Credential Manager (DPAPI) from
    /// sprint-4; until then the environment is the source.
    pub key_env: Option<String>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            // Demo (fake) is the safe default: scripted, dry-run only,
            // no key, nothing leaves the machine.
            name: "Demo".to_string(),
            model: "demo".to_string(),
            key_env: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutsConfig {
    /// Opens the Command Box (global shortcut).
    pub command_box: String,
    /// Push-to-talk: hold to record, release to send.
    pub talk: String,
}

impl Default for ShortcutsConfig {
    fn default() -> Self {
        // macOS: talk defaults to Ctrl+Space (Ctrl+Shift+Space when the system
        // holds it). The command box shortcut must differ from the talk
        // shortcut (FreefallCore/CommandBox.swift conflict rule).
        Self {
            command_box: "Ctrl+Shift+Space".to_string(),
            talk: "Ctrl+Space".to_string(),
        }
    }
}

impl Config {
    pub fn config_dir() -> Option<PathBuf> {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return Some(PathBuf::from(appdata).join("freefall-win-gui"));
        }
        std::env::var("HOME")
            .ok()
            .map(|home| PathBuf::from(home).join(".config").join("freefall-win-gui"))
    }

    pub fn config_path() -> Option<PathBuf> {
        Self::config_dir().map(|dir| dir.join("config.toml"))
    }

    /// Load, or defaults when the file does not exist yet.
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(format!("read {}: {err}", path.display())),
        }
    }

    pub fn save(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
        }
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_toml_roundtrip() {
        let config = Config::default();
        let text = toml::to_string_pretty(&config).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.brain.port, 8765);
        assert_eq!(back.brain.host, "127.0.0.1");
        assert!(back.brain.auto_start);
        assert_eq!(back.mode, "dry-run");
        assert_eq!(back.provider.name, "Demo");
        assert_eq!(back.shortcuts.talk, "Ctrl+Space");
    }

    #[test]
    fn partial_config_fills_defaults() {
        let text = "[brain]\nport = 9001\n";
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.brain.port, 9001);
        assert_eq!(config.brain.host, "127.0.0.1");
        assert_eq!(config.mode, "dry-run");
        assert_eq!(config.provider.name, "Demo");
    }

    #[test]
    fn load_missing_file_returns_defaults() {
        let path = std::env::temp_dir().join("freefall-win-gui-missing-config.toml");
        let _ = std::fs::remove_file(&path);
        let config = Config::load(&path).unwrap();
        assert_eq!(config.brain.port, 8765);
    }

    #[test]
    fn save_then_load() {
        let path = std::env::temp_dir().join("freefall-win-gui-test-config.toml");
        let mut config = Config::default();
        config.brain.port = 8799;
        config.mode = "background".to_string();
        config.save(&path).unwrap();
        let back = Config::load(&path).unwrap();
        assert_eq!(back.brain.port, 8799);
        assert_eq!(back.mode, "background");
        let _ = std::fs::remove_file(&path);
    }
}
