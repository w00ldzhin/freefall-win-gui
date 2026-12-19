//! Brain supervisor: port selection, probe, launch, health-check, owner token.
//!
//! Reference implementations:
//! - macOS: `app/Sources/FreefallClient/BrainProcess.swift` (ensure/probe/
//!   fallback ports 8766..8775/owner token/log rotation/health poll 0.2 s).
//! - Windows CLI: `clients/windows/src/brain.rs` (bundled python, START_WAIT
//!   60 s, FREEFALL_EXIT_WITH_APP, 200 log lines kept for errors).
//! - Brain side: `src/freefall/cli.py::cmd_serve`, `src/freefall/server/__init__.py`.
//!
//! Owner handshake (Sprint 4, spec 3.3): the child brain gets a fresh random
//! `FREEFALL_OWNER_TOKEN` in its environment. The client proves the token in
//! `session.create` (owner_proof is HMAC-SHA256 of the token over the app role
//! label and a fresh nonce), and the session router checks the brain's answer
//! in `session.created` (the brain role label, constant-time comparison)
//! before acting on anything it sends. The token itself never crosses the
//! socket, and the two role labels keep one side's proof from being replayed
//! as the other's.

use crate::config::{Config, KeyStore};
use rand::RngCore;
use serde::Serialize;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Fallback ports tried when the wanted port is held by a foreign program
/// (macOS BrainProcess.fallbackPorts = 10: 8766..8775 for the default 8765).
pub const FALLBACK_PORTS: u16 = 10;
/// How long a brain may take to listen (Windows CLI START_WAIT = 60 s; its
/// first start can be slow while Windows scans the files).
pub const START_WAIT: Duration = Duration::from_secs(60);
/// Health-check poll interval (macOS polls every 0.2 s).
const POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Serialize)]
pub struct BrainStatus {
    pub running: bool,
    pub port: Option<u16>,
    /// true only after the owner handshake verifies the brain (sprint-4).
    pub verified: bool,
    pub provider: Option<String>,
    pub note: Option<String>,
}

struct SupState {
    child: Option<Child>,
    port: Option<u16>,
    owner_token: Option<String>,
    verified: bool,
}

pub struct BrainSupervisor {
    state: Mutex<SupState>,
}

impl Default for BrainSupervisor {
    fn default() -> Self {
        Self::new()
    }
}

impl BrainSupervisor {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SupState {
                child: None,
                port: None,
                owner_token: None,
                verified: false,
            }),
        }
    }

    pub fn status(&self) -> BrainStatus {
        let state = self.state.lock().expect("brain state poisoned");
        BrainStatus {
            running: state.child.is_some() || state.port.is_some(),
            port: state.port,
            verified: state.verified,
            provider: None,
            note: None,
        }
    }

    /// True when the port is free (TCP bind test; the same idea as the macOS
    /// `listening()` connect test, inverted).
    pub fn port_is_free(host: &str, port: u16) -> bool {
        TcpListener::bind((host, port)).is_ok()
    }

    /// The first free port after `port` (up to `count` of them).
    /// checked_add: a port above 65535 overflows to None instead of wrapping.
    pub fn next_free_port(host: &str, port: u16, count: u16) -> Option<u16> {
        (1..=count).find_map(|step| {
            port.checked_add(step)
                .filter(|candidate| Self::port_is_free(host, *candidate))
        })
    }

    /// Is the program at host:port a Freefall brain? A Freefall brain upgrades
    /// a WebSocket on any path and closes one on a path other than
    /// /v1/session with 1008 "expected /v1/session" (server/__init__.py
    /// `websocket`), before any session exists. Never through a proxy.
    pub async fn probe(host: &str, port: u16) -> bool {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;
        use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

        let url = format!("ws://{host}:{port}/v1/freefall-probe");
        // timeout(...) resolves to Result<Result<(stream, _), Error>, Elapsed>:
        // both layers must be Ok before there is a stream.
        let Ok(Ok((mut ws, _))) = tokio::time::timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(url.as_str()),
        )
        .await
        else {
            return false;
        };
        let is_brain = tokio::time::timeout(
            Duration::from_secs(2),
            async {
                while let Some(msg) = ws.next().await {
                    match msg {
                        Ok(Message::Close(Some(frame))) => {
                            // 1008 = CloseCode::Policy (tungstenite 0.26 parses
                            // the wire code into the enum).
                            return frame.code == CloseCode::Policy
                                && frame.reason.as_str() == "expected /v1/session";
                        }
                        Ok(Message::Close(None)) => return false,
                        Err(_) => return false,
                        Ok(_) => continue,
                    }
                }
                false
            },
        )
        .await
        .unwrap_or(false);
        let _ = ws.close(None).await;
        is_brain
    }

    /// Start the brain as a child process. The owner token and provider keys
    /// go in as environment variables for the child only (never arguments,
    /// files, logs or the WebSocket). The brain exits when its stdin closes
    /// (FREEFALL_EXIT_WITH_APP=1), so a crash never leaves a brain with stale
    /// keys behind. Output goes to the rotating log file.
    fn spawn(
        config: &Config,
        python: &Path,
        host: &str,
        port: u16,
        owner_token: &str,
        keys: &[(String, String)],
    ) -> Result<Child, String> {
        let spec = provider_spec(config);
        let mut cmd = Command::new(python);
        // -I: isolated, so user site-packages, PYTHONPATH and PYTHONUSERBASE
        // cannot load code into the brain (as freefall-brain.cmd).
        cmd.args([
            "-I",
            "-B",
            "-m",
            "freefall.cli",
            "serve",
            "--host",
            host,
            "--port",
            &port.to_string(),
            "--provider",
            spec.as_str(),
        ]);
        cmd.args(&config.brain.serve_args);
        apply_child_env(&mut cmd, config, owner_token, keys);

        let log = log_path();
        if let Some(parent) = log.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create log dir: {e}"))?;
        }
        let stdout = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|e| format!("open brain log {}: {e}", log.display()))?;
        let stderr = stdout
            .try_clone()
            .map_err(|e| format!("clone brain log: {e}"))?;
        cmd.stdout(Stdio::from(stdout));
        cmd.stderr(Stdio::from(stderr));
        // stdin stays piped and owned by the Child: dropping the child closes
        // it and the brain exits.
        cmd.stdin(Stdio::piped());

        cmd.spawn()
            .map_err(|e| format!("could not start the brain ({python:?}): {e}"))
    }

    /// Ensure a brain is running:
    /// - our own child already runs: report it;
    /// - the port is held by a Freefall brain (probe): use it as is, never
    ///   give it our keys;
    /// - the port is held by a foreign program: start ours on the next free
    ///   port (up to FALLBACK_PORTS further);
    /// - nothing listens: start ours on the wanted port and health-check it.
    pub async fn ensure_running(
        &self,
        config: &Config,
        keystore: &KeyStore,
    ) -> Result<BrainStatus, String> {
        let host = config.brain.host.clone();
        let wanted = config.brain.port;

        {
            let state = self.state.lock().expect("brain state poisoned");
            if state.child.is_some() {
                if let Some(port) = state.port {
                    return Ok(BrainStatus {
                        running: true,
                        port: Some(port),
                        verified: state.verified,
                        provider: None,
                        note: None,
                    });
                }
            }
        }

        let mut port = wanted;
        if !Self::port_is_free(&host, wanted) {
            if Self::probe(&host, wanted).await {
                // A Freefall brain someone else runs: never given our keys.
                let mut state = self.state.lock().expect("brain state poisoned");
                state.child = None;
                state.port = Some(wanted);
                state.owner_token = None;
                state.verified = false;
                return Ok(BrainStatus {
                    running: true,
                    port: Some(wanted),
                    verified: false,
                    provider: None,
                    note: Some("using an already running Freefall brain".to_string()),
                });
            }
            port = Self::next_free_port(&host, wanted, FALLBACK_PORTS).ok_or_else(|| {
                format!("ports {wanted}..={} are all taken", wanted + FALLBACK_PORTS)
            })?;
        }

        let python = resolve_python(config)?;
        let token = new_owner_token();
        let keys = provider_keys(config, keystore);
        let spec = provider_spec(config);
        // Log which key variables go into the child — never their values.
        if !keys.is_empty() {
            let names: Vec<&str> = keys.iter().map(|(name, _)| name.as_str()).collect();
            log::info!("brain: provider {spec}, keys in env: [{}]", names.join(", "));
        }
        let child = Self::spawn(config, &python, &host, port, &token, &keys)?;

        let start_wait = Duration::from_secs(config.timeouts.brain_start_secs.max(1));
        if !wait_listening(&host, port, start_wait).await {
            // TODO: tail the brain log (last 200 lines) and turn it into a
            // human explanation with keys redacted (BrainLaunch.explain).
            return Err(format!(
                "the brain did not start listening on {host}:{port} within {start_wait:?}; \
                 see {}",
                log_path().display()
            ));
        }

        let mut state = self.state.lock().expect("brain state poisoned");
        state.child = Some(child);
        state.port = Some(port);
        state.owner_token = Some(token);
        // verified flips once the session.created owner_proof checks out
        // (set_verified from the session router).
        state.verified = false;
        Ok(BrainStatus {
            running: true,
            port: Some(port),
            verified: false,
            provider: None,
            note: None,
        })
    }

    /// The owner token this client gave the brain it started — for the
    /// session.create proof. None when this launch started no brain (a Freefall
    /// brain someone else runs): there is nothing to prove against.
    pub fn owner_token(&self) -> Option<String> {
        self.state
            .lock()
            .expect("brain state poisoned")
            .owner_token
            .clone()
    }

    /// Mark the brain verified after the session.created owner_proof matched
    /// (spec 3.3: the client acts on nothing until then).
    pub fn set_verified(&self, verified: bool) {
        self.state.lock().expect("brain state poisoned").verified = verified;
    }

    /// Stop the brain we started: closing stdin makes it exit
    /// (FREEFALL_EXIT_WITH_APP=1). No-op for a brain someone else runs.
    pub fn stop(&self) -> Result<(), String> {
        let mut state = self.state.lock().expect("brain state poisoned");
        if let Some(mut child) = state.child.take() {
            drop(child.stdin.take());
            let _ = child.wait();
        }
        state.port = None;
        state.owner_token = None;
        state.verified = false;
        Ok(())
    }
}

/// Loopback always bypasses a system proxy: a proxy (xray, WARP, a corporate
/// client) cannot reach this computer's localhost, and a model call to
/// llama.cpp/Ollama/LM Studio through it hangs until the task times out. The
/// launcher chain may not carry NO_PROXY, so the brain always gets it.
const NO_PROXY_VALUE: &str = "127.0.0.1,localhost,::1";

/// The variable that turns the model's thinking/reasoning off (the upstream
/// providers read it: chat_template_kwargs.enable_thinking / reasoning
/// effort). Set only when config.provider.disable_thinking.
pub const DISABLE_THINKING_ENV: &str = "FREEFALL_DISABLE_THINKING";
/// One LLM request's hard limit, in seconds (the upstream providers' httpx
/// read timeout); 0 = no hard limit.
pub const REQUEST_TIMEOUT_ENV: &str = "FREEFALL_REQUEST_TIMEOUT";

/// The child's environment: exit-with-app, the owner token, the provider
/// keys, and the loopback proxy bypass. The keys go in as environment
/// variables for the child only — never arguments, files, logs or the
/// WebSocket. The owner handshake (spec 3.3): the brain reads
/// FREEFALL_OWNER_TOKEN once and removes it from its environment
/// (server/__init__.py::take_owner_token). A brain given a token serves only
/// the app holding it; this client proves the token in session.create and
/// checks the brain's answer in session.created.
fn child_env(
    config: &Config,
    owner_token: &str,
    keys: &[(String, String)],
) -> Vec<(String, String)> {
    let mut env = vec![
        ("FREEFALL_EXIT_WITH_APP".to_string(), "1".to_string()),
        (TOKEN_ENV.to_string(), owner_token.to_string()),
        ("NO_PROXY".to_string(), NO_PROXY_VALUE.to_string()),
        ("no_proxy".to_string(), NO_PROXY_VALUE.to_string()),
    ];
    // Thinking off rides only when the config asks for it; the request
    // timeout rides always (0 = no hard limit — the providers' timeout=None).
    if config.provider.disable_thinking {
        env.push((DISABLE_THINKING_ENV.to_string(), "1".to_string()));
    }
    env.push((
        REQUEST_TIMEOUT_ENV.to_string(),
        config.timeouts.request_timeout_s.to_string(),
    ));
    for (key, value) in keys {
        env.push((key.clone(), value.clone()));
    }
    env
}

fn apply_child_env(
    cmd: &mut Command,
    config: &Config,
    owner_token: &str,
    keys: &[(String, String)],
) {
    for (key, value) in child_env(config, owner_token, keys) {
        cmd.env(key, value);
    }
}

/// The provider keys for the child's environment: the stored key first
/// ([`KeyStore`], secrets.json), the process environment as the fallback
/// (the `key_env` variable of the provider). `env_get` is injectable so the
/// tests never touch the real process environment. A provider that needs no
/// key (ollama, fake) never gets one — even a stored value stays out.
pub fn collect_provider_keys(
    provider: &str,
    keystore: &KeyStore,
    env_get: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let Some(var) = crate::config::key_env_for(provider) else {
        return Vec::new();
    };
    if let Some(key) = keystore.get(provider) {
        let key = key.trim();
        if !key.is_empty() {
            return vec![(var.to_string(), key.to_string())];
        }
    }
    env_get(var)
        .map(|value| vec![(var.to_string(), value)])
        .unwrap_or_default()
}

/// The environment a custom OpenAI-compatible server needs: the base URL
/// (OPENAI_BASE_URL, mirrored to FREEFALL_OPENAI_BASE_URL — the variable the
/// upstream brain actually reads for the `openai` vendor, config.py
/// `base_url_unchecked`) and the API key (OPENAI_API_KEY, or a placeholder
/// for a keyless local server). Values never reach the logs.
///
/// The path triggers on the custom provider or any explicit base URL. A
/// keyless custom server gets `sk-no-key-required`: the brain's openai
/// provider needs a non-empty key (openai_responses.py refuses without one),
/// and a local server ignores the bearer. A named provider (openai, ...)
/// keeps its own key through collect_provider_keys — no placeholder here.
pub fn custom_provider_env(config: &Config, keystore: &KeyStore) -> Vec<(String, String)> {
    let is_custom = crate::config::canonical_provider(&config.provider.name) == "custom";
    let base_url = config.provider.base_url.trim();
    if !is_custom && base_url.is_empty() {
        return Vec::new();
    }
    let mut env = Vec::new();
    if !base_url.is_empty() {
        env.push(("OPENAI_BASE_URL".to_string(), base_url.to_string()));
        env.push((
            "FREEFALL_OPENAI_BASE_URL".to_string(),
            base_url.to_string(),
        ));
    }
    if is_custom {
        let key = keystore
            .get("custom")
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| "sk-no-key-required".to_string());
        env.push(("OPENAI_API_KEY".to_string(), key));
    }
    env
}

/// The brain's Python: the configured path, a dev-tree candidate near the
/// executable (an `upstream-freefall` checkout with a venv), or None — the
/// spawn then falls back to `python` from PATH.
pub fn find_brain_python(config: &Config) -> Option<PathBuf> {
    if let Some(path) = &config.brain.python {
        let path = Path::new(path);
        if path.is_file() {
            return Some(path.to_path_buf());
        }
    }
    let exe = std::env::current_exe().ok()?;
    find_python_near(&exe)
}

/// The first existing Python candidate near `base` — the dev tree (an
/// `upstream-freefall` checkout with a venv), walking up to six levels.
/// Used by the Settings UI's auto-search; None when nothing is there.
pub fn find_python_near(base: &Path) -> Option<PathBuf> {
    const CANDIDATES: [&str; 3] = [
        "upstream-freefall/.venv/Scripts/python.exe",
        "upstream-freefall/venv/Scripts/python.exe",
        ".venv/Scripts/python.exe",
    ];
    let mut dir = Some(base);
    for _ in 0..6 {
        let current = dir?;
        for candidate in CANDIDATES {
            let path = current.join(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
        dir = current.parent();
    }
    None
}

/// Poll a TCP connect every POLL_INTERVAL until the deadline.
async fn wait_listening(host: &str, port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if matches!(
            tokio::time::timeout(
                Duration::from_millis(300),
                tokio::net::TcpStream::connect((host, port))
            )
            .await,
            Ok(Ok(_))
        ) {
            return true;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    false
}

/// The brain launch / connect failure in plain words (the Command Box error
/// plate): the raw errors are English and technical — the user must see right
/// away what is not configured (Python, API key, port). Unknown errors pass
/// through unchanged.
pub fn explain_brain_error(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.contains("brain python not found") {
        return "Не найден Python для freefall-brain. Укажите путь к python.exe в Настройках → Brain (например brain\\python\\python.exe MSI-установки или venv репозитория freefall).".to_string();
    }
    if lower.contains("did not start listening") {
        return "Brain не поднялся за отведённое время — вероятно, не задан API-ключ или ошибка провайдера. Откройте «Диагностику» и проверьте лог brain.".to_string();
    }
    if lower.contains("could not start the brain") {
        return format!("Не удалось запустить процесс brain: {raw}");
    }
    if lower.contains("are all taken") {
        return "Порты 8765–8775 заняты другими программами. Освободите порт или перезапустите brain из меню трея.".to_string();
    }
    if lower.contains("ws connect") {
        return "Не удаётся подключиться к brain — вероятно, он не запущен. Запустите его из меню трея («Перезапустить Brain») или откройте «Диагностику».".to_string();
    }
    raw.to_string()
}

/// The brain's Python: the configured path, or `python` from PATH. In the MSI
/// install the GUI config points at `<install>\brain\python\python.exe`
/// (clients/windows/src/brain.rs::bundled_python).
fn resolve_python(config: &Config) -> Result<PathBuf, String> {
    if let Some(path) = &config.brain.python {
        let path = Path::new(path);
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(format!("brain python not found: {path:?}"));
    }
    Ok(Path::new("python").to_path_buf())
}

/// The brain's `--provider` spec: "vendor:model" (the shape the macOS app
/// sends). Demo → `fake:demo`: the scripted demo model — no key, dry-run
/// only, which is what a fresh install starts on.
fn provider_spec(config: &Config) -> String {
    let vendor: String = match config.provider.name.as_str() {
        "OpenRouter" => "openrouter".into(),
        "OpenAI" => "openai".into(),
        "Anthropic" => "anthropic".into(),
        "Gemini" => "gemini".into(),
        "DeepSeek" => "deepseek".into(),
        "Local" => "ollama".into(),
        "ChatGPT" => "chatgpt".into(),
        "Demo" => "fake".into(),
        // A custom OpenAI-compatible server rides the brain's `openai`
        // vendor: --provider openai:<model>, with the base URL and the key
        // in the child's environment (custom_provider_env). The upstream
        // vendor alias "openai-compatible" resolves the same.
        "custom" | "openai-compatible" => "openai".into(),
        // An unknown name: treat it as the vendor itself (lowercased).
        other => other.to_ascii_lowercase(),
    };
    format!("{vendor}:{}", config.provider.model)
}

/// Provider keys for the child's environment: the stored key first, the
/// process environment as the fallback. A custom OpenAI-compatible server
/// adds its base URL and key (custom_provider_env). Only the brain this
/// client starts ever gets them; logs see variable names, never values.
fn provider_keys(config: &Config, keystore: &KeyStore) -> Vec<(String, String)> {
    let mut env = collect_provider_keys(&config.provider.name, keystore, |var| std::env::var(var).ok());
    env.extend(custom_provider_env(config, keystore));
    env
}

/// A fresh owner token: 32 random bytes, hex (64 chars). The brain reads
/// FREEFALL_OWNER_TOKEN once and removes it from its environment
/// (server/__init__.py::take_owner_token, >= 32 chars required).
pub fn new_owner_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ── owner handshake (HMAC-SHA256, spec 3.3) ─────────────────────────────────

/// The variable the brain reads its token from (and the launcher sets for
/// the child only — never an argument, file, log or the WebSocket).
pub const TOKEN_ENV: &str = "FREEFALL_OWNER_TOKEN";

/// Which side of the handshake a proof comes from. The two role labels keep
/// one side's proof from being replayed as the other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerRole {
    /// The client proves the token in `session.create`.
    App,
    /// The brain proves the token back in `session.created`.
    Brain,
}

impl OwnerRole {
    fn label(self) -> &'static [u8] {
        match self {
            OwnerRole::App => b"freefall owner app\n",
            OwnerRole::Brain => b"freefall owner brain\n",
        }
    }
}

/// hex HMAC-SHA256(token, role label + nonce): the app's proof for
/// `session.create` and the brain's answer for `session.created`. The token
/// itself never crosses the socket, and a program that only holds the port
/// cannot answer.
pub fn owner_proof(token: &str, role: OwnerRole, nonce: &str) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    let mut message = role.label().to_vec();
    message.extend_from_slice(nonce.as_bytes());
    // HMAC accepts any key length (the token is 64 hex chars).
    let mut mac = <Hmac<Sha256>>::new_from_slice(token.as_bytes())
        .expect("HMAC-SHA256 accepts any key length");
    mac.update(&message);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether two proofs are equal, in time that does not depend on where they
/// differ (constant-time comparison: every byte is compared, no early exit).
pub fn proofs_match(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// %LOCALAPPDATA%\freefall-win-gui\logs\brain.log (rotated like the macOS
/// ~/Library/Logs/Freefall/brain.log -> brain.1.log; rotation TODO).
fn log_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("freefall-win-gui").join("logs").join("brain.log")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_brain_child_always_bypasses_a_system_proxy_for_loopback() {
        // A system proxy (xray, WARP, a corporate client) cannot reach this
        // computer's localhost: a model call to llama.cpp/Ollama through it
        // hangs until the task times out. The brain always gets the bypass,
        // whatever the launcher chain left out.
        let env = child_env(&Config::default(), "tok", &[("OPENAI_API_KEY".to_string(), "k".to_string())]);
        let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        assert_eq!(
            get("NO_PROXY"),
            Some("127.0.0.1,localhost,::1"),
            "loopback must bypass the system proxy"
        );
        assert_eq!(get("no_proxy"), Some("127.0.0.1,localhost,::1"));
        assert_eq!(get("FREEFALL_OWNER_TOKEN"), Some("tok"));
        assert_eq!(get("FREEFALL_EXIT_WITH_APP"), Some("1"));
        assert_eq!(get("OPENAI_API_KEY"), Some("k"));
    }

    #[test]
    fn owner_token_is_64_hex_chars() {
        let token = new_owner_token();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        // Fresh per call.
        assert_ne!(token, new_owner_token());
    }

    #[test]
    fn owner_proofs_match_the_brains_own_proofs() {
        // Computed with the brain's owner_proof (server/__init__.py):
        // hmac.new(b"t" * 32, b"freefall owner app\n" + b"n" * 32, sha256).hexdigest()
        let token = "t".repeat(32);
        let nonce = "n".repeat(32);
        let app = owner_proof(&token, OwnerRole::App, &nonce);
        let brain = owner_proof(&token, OwnerRole::Brain, &nonce);
        assert_eq!(app, PY_APP);
        assert_eq!(brain, PY_BRAIN);
        assert!(proofs_match(&app, PY_APP));
        assert!(!proofs_match(&app, &brain), "the role labels differ");
        assert!(!proofs_match(&app, "short"), "a different length never matches");
    }

    #[test]
    fn a_fresh_nonce_is_valid_for_the_brain() {
        // server/__init__.py::_valid_nonce: [A-Za-z0-9]{32,128}.
        let nonce = new_owner_token();
        assert!((32..=128).contains(&nonce.len()));
        assert!(nonce.is_ascii() && nonce.chars().all(|c| c.is_alphanumeric()));
    }

    // Computed with the brain's own owner_proof (server/__init__.py).
    const PY_APP: &str = "414478ee5e3b3849c5c20943ae231d5df63f434a806eda17eb925f534425b349";
    const PY_BRAIN: &str = "7347298f512ba4252d77c5c7b308848cf08b82624d70ba197e0e83f342a32351";

    /// The port tests must not run in parallel: `bind(0)` can hand one test
    /// the ephemeral port the other just released. CI caught exactly that
    /// race (port_is_free_detects_listeners failed while
    /// next_free_port_skips_taken_ports grabbed the released port); the
    /// assertions are unchanged, the two tests are serialized.
    static PORT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn next_free_port_skips_taken_ports() {
        let _guard = PORT_TEST_LOCK.lock().unwrap();
        // Take a port, then ask for the first free one after it.
        let taken_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let taken = taken_listener.local_addr().unwrap().port();

        let found = BrainSupervisor::next_free_port("127.0.0.1", taken, FALLBACK_PORTS)
            .expect("a free port exists");
        assert_ne!(found, taken);
        // The returned port must actually be free.
        assert!(BrainSupervisor::port_is_free("127.0.0.1", found));
        drop(taken_listener);
    }

    #[test]
    fn port_is_free_detects_listeners() {
        let _guard = PORT_TEST_LOCK.lock().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!BrainSupervisor::port_is_free("127.0.0.1", port));
        drop(listener);
        assert!(BrainSupervisor::port_is_free("127.0.0.1", port));
    }

    // ── sprint 4: child env, provider keys, brain-python search ────────────

    #[test]
    fn child_env_carries_token_and_keys_into_the_process_environment() {
        // cmd.exe dumps its environment; apply_child_env is the exact path
        // the brain spawn uses, so this proves what the child really gets.
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/c", "set"]);
        apply_child_env(
            &mut cmd,
            &Config::default(),
            "tok123",
            &[("OPENAI_API_KEY".to_string(), "sk-test-123".to_string())],
        );
        let out = cmd.output().expect("cmd.exe runs");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(text.contains("FREEFALL_OWNER_TOKEN=tok123"), "{text}");
        assert!(text.contains("OPENAI_API_KEY=sk-test-123"), "{text}");
        assert!(text.contains("FREEFALL_EXIT_WITH_APP=1"), "{text}");
    }

    fn sprint4_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("freefall-win-gui-brain-{name}-{}", std::process::id()))
    }

    #[test]
    fn provider_keys_come_from_the_keystore_first() {
        let dir = sprint4_dir("keys");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = KeyStore::load(dir.join("keys.json"));
        store.set("openai", "sk-from-keystore").unwrap();
        let keys = collect_provider_keys("openai", &store, |_| None);
        assert_eq!(
            keys,
            vec![("OPENAI_API_KEY".to_string(), "sk-from-keystore".to_string())]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_process_environment_is_the_fallback() {
        let dir = sprint4_dir("fallback");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = KeyStore::load(dir.join("keys.json"));
        let keys = collect_provider_keys("gemini", &store, |var| {
            (var == "GEMINI_API_KEY").then(|| "sk-from-env".to_string())
        });
        assert_eq!(
            keys,
            vec![("GEMINI_API_KEY".to_string(), "sk-from-env".to_string())]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_and_demo_providers_get_no_keys() {
        let dir = sprint4_dir("no-keys");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = KeyStore::load(dir.join("keys.json"));
        // Even a stored value must never leak to a provider that needs none.
        let _ = store.set("ollama", "should-not-be-used");
        assert!(collect_provider_keys("ollama", &store, |_| Some("LEAK".into())).is_empty());
        assert!(collect_provider_keys("fake", &store, |_| Some("LEAK".into())).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_python_near_finds_a_dev_tree_venv() {
        let root = sprint4_dir("findpy");
        let _ = std::fs::remove_dir_all(&root);
        let venv_python = root
            .join("upstream-freefall")
            .join(".venv")
            .join("Scripts")
            .join("python.exe");
        std::fs::create_dir_all(venv_python.parent().unwrap()).unwrap();
        std::fs::write(&venv_python, b"").unwrap();
        // A dev build runs from target/debug; the checkout sits above it.
        let deep = root
            .join("freefall-win-gui")
            .join("src-tauri")
            .join("target")
            .join("debug");
        std::fs::create_dir_all(&deep).unwrap();
        let found = find_python_near(&deep).expect("a venv in the dev tree is found");
        assert_eq!(found, venv_python);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_python_near_returns_none_without_a_dev_tree() {
        let root = sprint4_dir("findpy-none");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(find_python_near(&root).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── custom provider (OpenAI-compatible) ─────────────────────────────────

    fn custom_config(name: &str, base_url: &str) -> Config {
        let mut config = Config::default();
        config.provider.name = name.to_string();
        config.provider.model = "llama-3.2".to_string();
        config.provider.base_url = base_url.to_string();
        config
    }

    #[test]
    fn custom_provider_maps_to_the_openai_spec() {
        // The custom server rides the brain's `openai` vendor: --provider
        // openai:<model> (VENDORS["openai"] in upstream providers/__init__.py).
        assert_eq!(provider_spec(&custom_config("custom", "")), "openai:llama-3.2");
        // The upstream vendor alias resolves the same.
        assert_eq!(
            provider_spec(&custom_config("openai-compatible", "")),
            "openai:llama-3.2"
        );
    }

    #[test]
    fn custom_provider_env_uses_the_stored_key() {
        let dir = sprint4_dir("custom-key");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = KeyStore::load(dir.join("keys.json"));
        store.set("custom", "sk-real-key").unwrap();
        let config = custom_config("custom", "https://integrate.api.nvidia.com/v1");
        let env = custom_provider_env(&config, &store);
        assert!(
            env.contains(&("OPENAI_BASE_URL".to_string(), "https://integrate.api.nvidia.com/v1".to_string())),
            "{env:?}"
        );
        assert!(
            env.contains(&("OPENAI_API_KEY".to_string(), "sk-real-key".to_string())),
            "{env:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_provider_env_falls_back_to_the_placeholder_without_a_key() {
        let dir = sprint4_dir("custom-nokey");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = KeyStore::load(dir.join("keys.json"));
        // No stored key: a keyless local server still needs a non-empty key
        // so the brain's openai provider does not refuse to start.
        let config = custom_config("custom", "http://127.0.0.1:8080/v1");
        let env = custom_provider_env(&config, &store);
        assert!(
            env.contains(&("OPENAI_API_KEY".to_string(), "sk-no-key-required".to_string())),
            "{env:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_provider_env_reaches_the_child_environment() {
        // The exact path the brain spawn uses: apply_child_env into a real
        // process, then read back what the child actually got.
        let dir = sprint4_dir("custom-env");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = KeyStore::load(dir.join("keys.json"));
        let config = custom_config("custom", "http://127.0.0.1:8080/v1");
        let env = custom_provider_env(&config, &store);
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/c", "set"]);
        apply_child_env(&mut cmd, &config, "tok", &env);
        let out = cmd.output().expect("cmd.exe runs");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(text.contains("OPENAI_BASE_URL=http://127.0.0.1:8080/v1"), "{text}");
        assert!(text.contains("OPENAI_API_KEY=sk-no-key-required"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── thinking off + request timeout (the Settings window's knobs) ───────

    #[test]
    fn thinking_on_sends_the_disable_flag_and_the_request_timeout() {
        let mut config = Config::default();
        config.provider.disable_thinking = true;
        config.timeouts.request_timeout_s = 300;
        let env = child_env(&config, "tok", &[]);
        let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        assert_eq!(get("FREEFALL_DISABLE_THINKING"), Some("1"));
        assert_eq!(get("FREEFALL_REQUEST_TIMEOUT"), Some("300"));
    }

    #[test]
    fn thinking_off_omits_the_flag_but_keeps_the_timeout() {
        let mut config = Config::default();
        config.provider.disable_thinking = false;
        config.timeouts.request_timeout_s = 60;
        let env = child_env(&config, "tok", &[]);
        let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        assert_eq!(get("FREEFALL_DISABLE_THINKING"), None, "the flag rides only when on");
        assert_eq!(get("FREEFALL_REQUEST_TIMEOUT"), Some("60"));
    }

    #[test]
    fn a_zero_request_timeout_means_no_hard_limit() {
        let mut config = Config::default();
        config.timeouts.request_timeout_s = 0;
        let env = child_env(&config, "tok", &[]);
        // 0 rides through: the upstream providers read it as timeout=None.
        let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
        assert_eq!(get("FREEFALL_REQUEST_TIMEOUT"), Some("0"));
    }

    #[test]
    fn the_knobs_reach_the_child_environment() {
        // The exact path the brain spawn uses: apply_child_env into a real
        // process, then read back what the child actually got.
        let mut config = Config::default();
        config.provider.disable_thinking = true;
        config.timeouts.request_timeout_s = 0;
        let mut cmd = Command::new("cmd.exe");
        cmd.args(["/c", "set"]);
        apply_child_env(&mut cmd, &config, "tok", &[]);
        let out = cmd.output().expect("cmd.exe runs");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        assert!(text.contains("FREEFALL_DISABLE_THINKING=1"), "{text}");
        assert!(text.contains("FREEFALL_REQUEST_TIMEOUT=0"), "{text}");
    }

    // ── error plate: plain words for launch/connect failures ────────────────

    #[test]
    fn a_missing_python_is_explained_as_such() {
        let raw = r#"brain python not found: "C:\brain\python.exe""#;
        let text = explain_brain_error(raw);
        assert!(text.contains("Python"), "{text}");
        assert!(text.contains("python.exe"), "{text}");
        assert_ne!(text, raw, "the raw technical error is not user-facing");
    }

    #[test]
    fn a_silent_brain_points_to_the_key_and_diagnostics() {
        let text = explain_brain_error(
            "the brain did not start listening on 127.0.0.1:8765 within 30s; see C:\\logs\\brain.log",
        );
        assert!(
            text.contains("ключ") || text.contains("диагностик"),
            "the user learns what to check: {text}"
        );
    }

    #[test]
    fn a_dead_socket_says_the_brain_is_probably_not_running() {
        let text = explain_brain_error(
            "ws connect ws://127.0.0.1:8765/v1/session: connection refused (os error 10061)",
        );
        assert!(
            text.contains("не запущен") || text.contains("диагностик"),
            "the user learns what to do: {text}"
        );
    }

    #[test]
    fn an_unknown_error_passes_through_unchanged() {
        let raw = "something unusual happened";
        assert_eq!(explain_brain_error(raw), raw);
    }
}
