//! TOML settings for freefall-win-gui (`%APPDATA%\freefall-win-gui\config.toml`).
//! Mirrors the macOS Settings panes (General / Voice / Models / Safety /
//! Shortcuts / Privacy) — see docs/WINDOWS_GUI_SPEC.md section 4.5.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The providers the Settings UI offers. brain.rs maps them onto the
/// brain's `--provider` specs (`openai:gpt-5.2`, `fake:demo`, ...); the
/// macOS-style names (Demo, OpenAI, ...) still resolve through the same
/// lowercasing fallback. `custom` is an OpenAI-compatible server at an
/// arbitrary base_url (the upstream `openai-compatible` vendor).
pub const PROVIDERS: [&str; 7] = [
    "openai",
    "gemini",
    "deepseek",
    "openrouter",
    "ollama",
    "fake",
    "custom",
];

/// The provider name in its canonical (lowercase) form: the Settings UI
/// offers the canonical names; the old macOS-style ones (Demo, OpenAI, ...)
/// resolve to the same provider. `openai-compatible` (the upstream vendor
/// name) is the same provider as `custom`.
pub fn canonical_provider(provider: &str) -> String {
    let name = provider.trim().to_ascii_lowercase();
    if name == "openai-compatible" {
        return "custom".to_string();
    }
    name
}

/// The environment variable carrying a provider's API key. None: the
/// provider needs no key (a local server — ollama — or the scripted demo —
/// fake). Same variable names as `FreefallCore/BrainLaunch.swift::providers`.
pub fn key_env_for(provider: &str) -> Option<&'static str> {
    match canonical_provider(provider).as_str() {
        "openai" => Some("OPENAI_API_KEY"),
        "gemini" => Some("GEMINI_API_KEY"),
        "deepseek" => Some("DEEPSEEK_API_KEY"),
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        // ollama, fake, chatgpt, demo, unknown: no key through an env var.
        _ => None,
    }
}

/// A secret for logs and diagnostics: the result never contains the value
/// (spec 4.7 — a report never holds a key). Up to 8 characters are fully
/// masked; longer ones keep a 4-character head and tail (enough to tell two
/// keys apart, not enough to use one).
pub fn mask_secret(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 8 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// First run (spec 4.4): no config.toml on disk yet — the onboarding wizard
/// runs; saving a config (any settings save) ends it.
pub fn is_first_run(path: &Path) -> bool {
    !path.exists()
}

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
    pub safety: SafetyConfig,
    pub timeouts: TimeoutsConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            brain: BrainConfig::default(),
            provider: ProviderConfig::default(),
            mode: "dry-run".to_string(),
            shortcuts: ShortcutsConfig::default(),
            drive_consent: false,
            safety: SafetyConfig::default(),
            timeouts: TimeoutsConfig::default(),
        }
    }
}

/// The safety toggles (the Settings window's "Безопасность" pane): what the
/// brain must ask before it acts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyConfig {
    /// Request the user's confirmation before send/close actions
    /// (session.create's confirmations). The countdown pill can be turned
    /// off for routine tasks; the Drive consent stays a separate flag
    /// (Config::drive_consent). On by default: a fresh install asks.
    #[serde(default = "default_confirmations")]
    pub confirmations: bool,
}

/// Asking is the safe default; turning it off is a deliberate choice.
fn default_confirmations() -> bool {
    true
}

impl Default for SafetyConfig {
    fn default() -> Self {
        Self {
            confirmations: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TimeoutsConfig {
    /// How long our brain may take to listen, in seconds (brain.rs
    /// START_WAIT is the 60 s default; the Windows CLI waits the same).
    pub brain_start_secs: u64,
    /// One LLM request's hard limit, in seconds (FREEFALL_REQUEST_TIMEOUT in
    /// the child brain; the upstream providers' httpx read timeout). 0 = no
    /// hard limit. Local models on slow hardware read big screenshots for
    /// minutes; 300 covers them without hanging forever.
    #[serde(default = "default_request_timeout_secs")]
    pub request_timeout_s: u64,
}

/// 300 s: a local model on slow hardware reads big screenshots for minutes;
/// 0 (no hard limit) stays a deliberate user choice.
fn default_request_timeout_secs() -> u64 {
    300
}

impl Default for TimeoutsConfig {
    fn default() -> Self {
        Self {
            brain_start_secs: 60,
            request_timeout_s: 300,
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
    /// Legacy: the environment variable holding the API key (e.g.
    /// OPENAI_API_KEY). Since sprint-4 the key state comes from the
    /// provider name ([`key_env_for`]) and the keys live in [`KeyStore`]
    /// (secrets.json), with the environment as the fallback. Kept for
    /// configs written by earlier builds.
    pub key_env: Option<String>,
    /// Base URL of a custom OpenAI-compatible server (provider "custom"):
    /// e.g. "http://127.0.0.1:8080/v1" (llama.cpp),
    /// "https://integrate.api.nvidia.com/v1" (NVIDIA NIM). Empty: not set.
    /// The brain's openai vendor is pointed at it through the child's
    /// OPENAI_BASE_URL / FREEFALL_OPENAI_BASE_URL (brain.rs).
    pub base_url: String,
    /// Thinking/reasoning off (the Settings window's checkbox): the agent
    /// acts right away instead of long deliberation — Qwen3.5-class models
    /// burn minutes reasoning before the first command line. The child brain
    /// gets FREEFALL_DISABLE_THINKING=1 (brain.rs); the upstream providers
    /// turn the knobs off (chat_template_kwargs.enable_thinking / reasoning).
    /// On by default: a fresh install acts immediately.
    #[serde(default = "default_disable_thinking")]
    pub disable_thinking: bool,
}

/// Thinking off is on by default: a fresh install acts right away.
fn default_disable_thinking() -> bool {
    true
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            // Demo (fake) is the safe default: scripted, dry-run only,
            // no key, nothing leaves the machine.
            name: "Demo".to_string(),
            model: "demo".to_string(),
            key_env: None,
            base_url: String::new(),
            disable_thinking: true,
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

    /// The task history file (sprint 4): `%APPDATA%\freefall-win-gui\history.json`.
    pub fn history_path() -> Option<PathBuf> {
        Self::config_dir().map(|dir| dir.join("history.json"))
    }

    /// The API keys file (sprint 4), kept apart from config.toml:
    /// `%APPDATA%\freefall-win-gui\secrets.json`.
    pub fn secrets_path() -> Option<PathBuf> {
        Self::config_dir().map(|dir| dir.join("secrets.json"))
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
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, text).map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// The API keys (sprint 4): provider → key, stored in
/// `%APPDATA%\freefall-win-gui\secrets.json` — apart from config.toml, so a
/// config copy or a bug report never carries a key. The values go into the
/// child brain's environment only ([`crate::brain`]); logs and diagnostics
/// see names and [`mask_secret`]ed forms, never values. (The Credential
/// Manager/DPAPI upgrade is a later sprint, spec 4.5.)
pub struct KeyStore {
    path: PathBuf,
    map: Mutex<HashMap<String, String>>,
}

impl KeyStore {
    /// Load the store from `path` (a missing or broken file starts empty).
    pub fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<HashMap<String, String>>(&text).ok())
            .unwrap_or_default();
        Self {
            path,
            map: Mutex::new(map),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn persist(&self, map: &HashMap<String, String>) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
        }
        let text = serde_json::to_string_pretty(map).map_err(|e| e.to_string())?;
        std::fs::write(&self.path, text)
            .map_err(|e| format!("write {}: {e}", self.path.display()))?;
        Ok(())
    }

    /// The stored key for a provider, if any. The provider name is
    /// canonicalized, so "OpenAI" and "openai" hit the same entry.
    pub fn get(&self, provider: &str) -> Option<String> {
        let key = canonical_provider(provider);
        self.map
            .lock()
            .expect("keystore poisoned")
            .get(&key)
            .cloned()
    }

    /// Store a key (non-blank) and persist. Never logs the value.
    pub fn set(&self, provider: &str, key: &str) -> Result<(), String> {
        let key = key.trim();
        if key.is_empty() {
            return Err("empty key".to_string());
        }
        let name = canonical_provider(provider);
        let mut map = self.map.lock().expect("keystore poisoned");
        map.insert(name, key.to_string());
        self.persist(&map)
    }

    /// Remove a stored key and persist.
    pub fn delete(&self, provider: &str) -> Result<(), String> {
        let name = canonical_provider(provider);
        let mut map = self.map.lock().expect("keystore poisoned");
        map.remove(&name);
        self.persist(&map)
    }

    /// The key state a doctor report shows (as in DiagnosticReport.swift):
    /// saved | missing | not-needed. Local providers and the demo need no
    /// key at all. The custom provider's key is optional: a local
    /// OpenAI-compatible server often runs without one (the brain falls back
    /// to a placeholder), so "no key" is not-needed, never missing.
    pub fn state(&self, provider: &str) -> &'static str {
        if canonical_provider(provider) == "custom" {
            return if self.get(provider).is_some() {
                "saved"
            } else {
                "not-needed"
            };
        }
        if key_env_for(provider).is_none() {
            return "not-needed";
        }
        if self.get(provider).is_some() {
            "saved"
        } else {
            "missing"
        }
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

    // ── sprint 4: first run, providers, keys, masking ──────────────────────

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "freefall-win-gui-sprint4-{name}-{}.toml",
            std::process::id()
        ))
    }

    #[test]
    fn is_first_run_true_until_the_config_file_exists() {
        let path = temp_path("first-run");
        let _ = std::fs::remove_file(&path);
        // A fresh install: no config.toml — the onboarding wizard runs.
        assert!(is_first_run(&path));
        // Saving a config (any settings save) ends the first run.
        Config::default().save(&path).unwrap();
        assert!(!is_first_run(&path));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn mask_secret_never_contains_the_original() {
        let long = "sk-live-0123456789abcdef";
        let masked = mask_secret(long);
        assert!(!masked.contains(long), "{masked}");
        assert!(!masked.contains("0123456789abcdef"), "{masked}");
        let short = mask_secret("abc");
        assert!(!short.contains("abc"), "{short}");
        assert_eq!(mask_secret(""), "");
    }

    #[test]
    fn key_env_for_maps_the_known_providers() {
        assert_eq!(key_env_for("openai"), Some("OPENAI_API_KEY"));
        assert_eq!(key_env_for("gemini"), Some("GEMINI_API_KEY"));
        assert_eq!(key_env_for("deepseek"), Some("DEEPSEEK_API_KEY"));
        assert_eq!(key_env_for("openrouter"), Some("OPENROUTER_API_KEY"));
        // Local server and the scripted demo: no key at all.
        assert_eq!(key_env_for("ollama"), None);
        assert_eq!(key_env_for("fake"), None);
        // Every provider the Settings UI offers resolves one way or the other.
        for provider in PROVIDERS {
            let _ = key_env_for(provider);
        }
    }

    #[test]
    fn key_store_round_trip_and_state() {
        let path = temp_path("secrets");
        let _ = std::fs::remove_file(&path);
        let store = KeyStore::load(path.clone());
        assert_eq!(store.state("openai"), "missing");
        store.set("openai", "sk-test-123").unwrap();
        assert_eq!(store.get("openai").as_deref(), Some("sk-test-123"));
        assert_eq!(store.state("openai"), "saved");
        // The key survived a reload: it is persisted, not just held in memory.
        let reloaded = KeyStore::load(path.clone());
        assert_eq!(reloaded.get("openai").as_deref(), Some("sk-test-123"));
        store.delete("openai").unwrap();
        assert_eq!(store.get("openai"), None);
        assert_eq!(store.state("openai"), "missing");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn local_and_demo_providers_need_no_key() {
        let path = temp_path("no-key-needed");
        let _ = std::fs::remove_file(&path);
        let store = KeyStore::load(path);
        assert_eq!(store.state("ollama"), "not-needed");
        assert_eq!(store.state("fake"), "not-needed");
    }

    #[test]
    fn an_empty_key_is_refused() {
        let path = temp_path("empty-key");
        let _ = std::fs::remove_file(&path);
        let store = KeyStore::load(path.clone());
        assert!(
            store.set("openai", "  ").is_err(),
            "a blank key is not a key"
        );
        assert_eq!(store.get("openai"), None);
        let _ = std::fs::remove_file(&path);
    }

    // ── custom provider (OpenAI-compatible) ─────────────────────────────────

    #[test]
    fn custom_is_a_listed_provider() {
        assert!(
            PROVIDERS.contains(&"custom"),
            "the Settings UI offers custom: {PROVIDERS:?}"
        );
    }

    #[test]
    fn openai_compatible_canonicalizes_to_custom() {
        // The upstream vendor name and the Settings UI name are one provider.
        assert_eq!(canonical_provider("openai-compatible"), "custom");
        assert_eq!(canonical_provider("custom"), "custom");
        assert_eq!(canonical_provider("Custom"), "custom");
        assert_eq!(canonical_provider("OpenAI-Compatible"), "custom");
        // Other providers are untouched.
        assert_eq!(canonical_provider("openai"), "openai");
        assert_eq!(canonical_provider("ollama"), "ollama");
    }

    #[test]
    fn base_url_round_trips_through_toml() {
        let path = temp_path("base-url");
        let _ = std::fs::remove_file(&path);
        let mut config = Config::default();
        config.provider.name = "custom".to_string();
        config.provider.model = "llama-3.2".to_string();
        config.provider.base_url = "http://127.0.0.1:8080/v1".to_string();
        config.save(&path).unwrap();
        let back = Config::load(&path).unwrap();
        assert_eq!(back.provider.name, "custom");
        assert_eq!(back.provider.model, "llama-3.2");
        assert_eq!(back.provider.base_url, "http://127.0.0.1:8080/v1");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_missing_base_url_defaults_to_empty() {
        // An old config.toml (no base_url) still loads: the field is empty.
        let text = "[provider]\nname = \"custom\"\nmodel = \"llama-3.2\"\n";
        let config: Config = toml::from_str(text).unwrap();
        assert_eq!(config.provider.base_url, "");
        assert_eq!(config.provider.name, "custom");
    }

    #[test]
    fn custom_key_is_optional_in_the_keystore() {
        let path = temp_path("custom-key-state");
        let _ = std::fs::remove_file(&path);
        let store = KeyStore::load(path.clone());
        // No key: a local OpenAI-compatible server often runs without one.
        assert_eq!(store.state("custom"), "not-needed");
        store.set("custom", "sk-custom").unwrap();
        assert_eq!(store.get("custom").as_deref(), Some("sk-custom"));
        assert_eq!(store.state("custom"), "saved");
        let _ = std::fs::remove_file(&path);
    }

    // ── thinking off + request timeout (the Settings window's knobs) ───────

    #[test]
    fn thinking_is_off_by_default_and_round_trips() {
        // A fresh install acts right away: no long reasoning before the
        // first command (Qwen3.5-class models burn minutes on it).
        assert!(Config::default().provider.disable_thinking);
        let path = temp_path("disable-thinking");
        let _ = std::fs::remove_file(&path);
        let mut config = Config::default();
        config.provider.disable_thinking = false;
        config.save(&path).unwrap();
        let back = Config::load(&path).unwrap();
        assert!(!back.provider.disable_thinking);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_config_without_the_knobs_gets_the_new_defaults() {
        // An old config.toml (written before the toggle existed) still
        // loads: thinking off, 300 s request timeout.
        let text = "[provider]\nname = \"custom\"\nmodel = \"llama-3.2\"\n";
        let config: Config = toml::from_str(text).unwrap();
        assert!(config.provider.disable_thinking);
        assert_eq!(config.timeouts.request_timeout_s, 300);
    }

    #[test]
    fn the_request_timeout_defaults_to_300_and_round_trips_zero() {
        assert_eq!(Config::default().timeouts.request_timeout_s, 300);
        let path = temp_path("request-timeout");
        let _ = std::fs::remove_file(&path);
        let mut config = Config::default();
        config.timeouts.request_timeout_s = 0; // 0 = no hard limit
        config.save(&path).unwrap();
        let back = Config::load(&path).unwrap();
        assert_eq!(back.timeouts.request_timeout_s, 0);
        let _ = std::fs::remove_file(&path);
    }

    // ── confirmations (the Settings window's checkbox) ─────────────────────

    #[test]
    fn confirmations_default_to_on_and_round_trip() {
        // A fresh install asks before send/close: the safe default.
        assert!(Config::default().safety.confirmations);
        let path = temp_path("confirmations");
        let _ = std::fs::remove_file(&path);
        let mut config = Config::default();
        config.safety.confirmations = false;
        config.save(&path).unwrap();
        let back = Config::load(&path).unwrap();
        assert!(!back.safety.confirmations);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_config_without_the_safety_section_gets_confirmations_on() {
        // An old config.toml (written before the toggle existed) still
        // loads: confirmations on — whether the section is missing entirely
        // or present without the key.
        let config: Config = toml::from_str("[provider]\nname = \"custom\"\n").unwrap();
        assert!(config.safety.confirmations);
        let config: Config = toml::from_str("[safety]\n").unwrap();
        assert!(config.safety.confirmations);
    }
}
