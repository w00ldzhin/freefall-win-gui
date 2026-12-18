//! Brain supervisor: port selection, probe, launch, health-check, owner token.
//!
//! Reference implementations:
//! - macOS: `app/Sources/FreefallClient/BrainProcess.swift` (ensure/probe/
//!   fallback ports 8766..8775/owner token/log rotation/health poll 0.2 s).
//! - Windows CLI: `clients/windows/src/brain.rs` (bundled python, START_WAIT
//!   60 s, FREEFALL_EXIT_WITH_APP, 200 log lines kept for errors).
//! - Brain side: `src/freefall/cli.py::cmd_serve`, `src/freefall/server/__init__.py`.
//!
//! TODO(sprint-4): owner-proof verification — the client must check
//! HMAC-SHA256(token, "freefall owner brain\n" + nonce) from session.created
//! before acting on anything the brain sends ("brain not verified" rule).

use crate::config::Config;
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
        python: &Path,
        host: &str,
        port: u16,
        provider_spec: &str,
        serve_args: &[String],
        keys: &[(String, String)],
    ) -> Result<Child, String> {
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
            provider_spec,
        ]);
        cmd.args(serve_args);
        cmd.env("FREEFALL_EXIT_WITH_APP", "1");
        // TODO(sprint-4): the owner handshake — set FREEFALL_OWNER_TOKEN here
        // and verify the brain's owner_proof in session.created. Until the
        // client sends a proof, a token-bound brain would refuse this session
        // ("this brain serves only the app that started it"), so the token
        // stays with the supervisor (state.owner_token) and is not passed:
        // the brain serves local clients on loopback, as when started by hand.
        for (key, value) in keys {
            cmd.env(key, value);
        }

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
    pub async fn ensure_running(&self, config: &Config) -> Result<BrainStatus, String> {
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
        let keys = provider_keys(config);
        let spec = provider_spec(config);
        let child = Self::spawn(&python, &host, port, &spec, &config.brain.serve_args, &keys)?;

        if !wait_listening(&host, port, START_WAIT).await {
            // TODO: tail the brain log (last 200 lines) and turn it into a
            // human explanation with keys redacted (BrainLaunch.explain).
            return Err(format!(
                "the brain did not start listening on {host}:{port} within {START_WAIT:?}; \
                 see {}",
                log_path().display()
            ));
        }

        let mut state = self.state.lock().expect("brain state poisoned");
        state.child = Some(child);
        state.port = Some(port);
        state.owner_token = Some(token);
        // TODO(sprint-4): set verified after the session.created owner_proof check.
        state.verified = false;
        Ok(BrainStatus {
            running: true,
            port: Some(port),
            verified: false,
            provider: None,
            note: None,
        })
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
        // An unknown name: treat it as the vendor itself (lowercased).
        other => other.to_ascii_lowercase(),
    };
    format!("{vendor}:{}", config.provider.model)
}

/// Provider keys: read from the environment by the configured variable name
/// (key_env). Only the brain this client starts ever gets them.
fn provider_keys(config: &Config) -> Vec<(String, String)> {
    let mut keys = Vec::new();
    if let Some(var) = &config.provider.key_env {
        if let Ok(value) = std::env::var(var) {
            keys.push((var.clone(), value));
        }
    }
    keys
}

/// A fresh owner token: 32 random bytes, hex (64 chars). The brain reads
/// FREEFALL_OWNER_TOKEN once and removes it from its environment
/// (server/__init__.py::take_owner_token, >= 32 chars required).
pub fn new_owner_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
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
    fn owner_token_is_64_hex_chars() {
        let token = new_owner_token();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        // Fresh per call.
        assert_ne!(token, new_owner_token());
    }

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
}
