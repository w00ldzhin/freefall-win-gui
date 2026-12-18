//! Tauri commands: the frontend ↔ Rust bridge.
//!
//! MVP surface (docs/WINDOWS_GUI_SPEC.md section 7.2): config, brain control,
//! task submission, confirmations, doctor. The session itself (session.rs)
//! is wired in sprint-1; until then task commands report that plainly.

use crate::brain::{BrainStatus, BrainSupervisor};
use crate::config::Config;
use crate::executor::Mode;
use crate::protocol::{Envelope, SessionCreate};
use crate::session::{spawn_event_router, RouterTarget, Session};
use crate::AppState;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tauri::State;

/// Capture tick: at most 4 frames per second. The FrameGate drops the
/// unchanged ones, and Windows only sends changed frames anyway.
const CAPTURE_INTERVAL: Duration = Duration::from_millis(250);

#[tauri::command]
pub fn app_version(app: tauri::AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
pub fn get_config(state: State<'_, Arc<AppState>>) -> Result<Config, String> {
    let config = state.config.lock().map_err(|e| e.to_string())?;
    Ok(config.clone())
}

#[tauri::command]
pub fn save_config(state: State<'_, Arc<AppState>>, config: Config) -> Result<(), String> {
    let path = Config::config_path().ok_or("config path unknown")?;
    config.save(&path)?;
    let mut current = state.config.lock().map_err(|e| e.to_string())?;
    *current = config;
    Ok(())
}

#[tauri::command]
pub fn brain_status(state: State<'_, Arc<AppState>>) -> BrainStatus {
    state.brain.status()
}

#[tauri::command]
pub async fn start_brain(state: State<'_, Arc<AppState>>) -> Result<BrainStatus, String> {
    let config = { state.config.lock().map_err(|e| e.to_string())?.clone() };
    let brain = state.brain.clone();
    brain.ensure_running(&config).await
}

#[tauri::command]
pub async fn stop_brain(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let brain = state.brain.clone();
    tauri::async_runtime::spawn_blocking(move || brain.stop())
        .await
        .map_err(|e| e.to_string())?
}

fn brain_url(config: &Config) -> String {
    format!("ws://{}:{}/v1/session", config.brain.host, config.brain.port)
}

/// The session.create for the client: dry-run and guide always, background
/// when a target app is bound (it acts through UIA patterns, never the
/// pointer; drive stays refused until the consent UI). A bound session
/// captures `app` (only the target's windows, composited on black); an
/// unbound one captures the full screen. Platform windows. The owner
/// handshake fields stay empty until sprint 4.
fn build_session_create(mode: &Mode, _config: &Config, target_app: Option<&str>) -> SessionCreate {
    let bound = target_app.is_some();
    let mut modes = vec!["dry-run".to_string(), "guide".to_string()];
    if bound {
        modes.push("background".to_string());
    }
    SessionCreate {
        client: Some(format!(
            "freefall-win-gui/{}",
            env!("CARGO_PKG_VERSION")
        )),
        // TODO: the real display list (winapi monitors) — the brain defaults
        // to its own OS assumption until then.
        displays: None,
        modes,
        mode: mode.as_str().to_string(),
        input_backend: Some(
            if *mode == Mode::Guide {
                "none"
            } else if *mode == Mode::Background {
                "uia"
            } else {
                "dry-run"
            }
            .to_string(),
        ),
        target_app: target_app.map(str::to_string),
        // live/voice.out/draw land in later sprints; ax.query/ax.elements
        // are served from sprint 2.1 (the router answers them regardless —
        // the capabilities gate only the brain's requests).
        capabilities: vec![],
        drive_consent: None,
        capture: Some(if bound { "app" } else { "screen" }.to_string()),
        confirmations: Some(true),
        platform: Some("windows".to_string()),
        app_notes: None,
        owner_nonce: None,
        owner_proof: None,
    }
}

/// The open apps the Command Box can offer as a binding target.
#[tauri::command]
pub fn list_target_apps() -> Result<Vec<crate::winlist::AppEntry>, String> {
    list_target_apps_impl()
}

/// The overlay window's screen rect (the primary monitor): the overlay
/// canvas maps global pixels into it.
#[derive(Serialize)]
pub struct OverlayMetrics {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[tauri::command]
pub fn overlay_metrics() -> Result<OverlayMetrics, String> {
    overlay_metrics_impl()
}

#[cfg(target_os = "windows")]
fn overlay_metrics_impl() -> Result<OverlayMetrics, String> {
    let b = crate::winlist::win32::primary_bounds();
    Ok(OverlayMetrics {
        x: b[0],
        y: b[1],
        width: b[2],
        height: b[3],
    })
}

#[cfg(not(target_os = "windows"))]
fn overlay_metrics_impl() -> Result<OverlayMetrics, String> {
    Err("overlay_metrics is Windows-only for now".to_string())
}

#[cfg(target_os = "windows")]
fn list_target_apps_impl() -> Result<Vec<crate::winlist::AppEntry>, String> {
    Ok(crate::winlist::win32::list_apps())
}

#[cfg(not(target_os = "windows"))]
fn list_target_apps_impl() -> Result<Vec<crate::winlist::AppEntry>, String> {
    Err("list_target_apps is Windows-only for now".to_string())
}

/// Send a task from the Command Box: raise the session when there is none
/// (connect, bind the target app when named, start the background capture,
/// spawn the event router), then enqueue `input.text.append`.
#[tauri::command]
pub async fn send_task(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    text: String,
    mode: Option<String>,
    target_app: Option<String>,
) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("empty request".to_string());
    }

    // Bind the target app when one is named: pid + start time, refused for
    // the system hosts (Windows Terminal, ApplicationFrameHost) by
    // find_target_binding.
    let named = target_app
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    #[cfg(target_os = "windows")]
    let router_target = match &named {
        Some(name) => Some(RouterTarget {
            binding: crate::winlist::win32::find_target_binding(name)?,
            name: name.clone(),
        }),
        None => None,
    };
    #[cfg(not(target_os = "windows"))]
    let router_target: Option<RouterTarget> = match &named {
        Some(_) => return Err("target binding is Windows-only for now".to_string()),
        None => None,
    };

    let mode = match mode.as_deref() {
        None | Some("dry-run") => Mode::DryRun,
        Some("guide") => Mode::Guide,
        // Background acts on one app through UIA patterns: it needs the
        // binding. Drive stays refused until the consent UI (sprint 4).
        Some("background") => {
            if router_target.is_none() {
                return Err("background mode acts on one app: name a target app".to_string());
            }
            Mode::Background
        }
        Some("drive") => {
            return Err(
                "drive mode needs the app's consent flow, which this client does not have yet"
                    .to_string(),
            )
        }
        Some(other) => return Err(format!("unknown mode {other}")),
    };

    let arc = state.inner().clone();
    // Reuse the live session or raise a new one. The guard never crosses an
    // await: the handle is cloned out first.
    let handle = {
        let existing = arc.session.lock().map_err(|e| e.to_string())?.clone();
        match existing {
            Some(handle) => handle,
            None => {
                let config = arc.config.lock().map_err(|e| e.to_string())?.clone();
                let url = brain_url(&config);
                let create = build_session_create(&mode, &config, named.as_deref());
                let (frame_tx, frame_rx) =
                    tokio::sync::mpsc::unbounded_channel::<(u32, u32, u32, Option<[f64; 4]>)>();
                let session = Session::connect(&url, &create).await?;
                session
                    .start_capture(CAPTURE_INTERVAL, frame_tx, router_target.as_ref().map(|t| t.binding))
                    .await?;
                let handle = session.handle();
                spawn_event_router(app, session, mode, router_target, frame_rx);
                *arc.session.lock().map_err(|e| e.to_string())? = Some(handle.clone());
                handle
            }
        }
    };

    handle.send_envelope(&Envelope::client(
        "input.text.append",
        serde_json::json!({ "text": text }),
    ))?;
    Ok(())
}

/// The confirm-pill answer: `confirm.reply` into the live session. The
/// brain also denies on its own timeout; this is the explicit client answer
/// (protocol: a timeout is a denial).
#[tauri::command]
pub fn confirm(state: State<'_, Arc<AppState>>, confirm_id: String, approved: bool) -> Result<(), String> {
    let handle = { state.session.lock().map_err(|e| e.to_string())?.clone() };
    match handle {
        Some(handle) => handle.send_envelope(&Envelope::client(
            "confirm.reply",
            serde_json::json!({ "confirm_id": confirm_id, "approved": approved }),
        )),
        None => Err("no active session".to_string()),
    }
}

#[tauri::command]
pub fn set_mode(state: State<'_, Arc<AppState>>, mode: String) -> Result<(), String> {
    if Mode::parse(&mode).is_none() {
        return Err(format!("unknown mode {mode}"));
    }
    let mut config = state.config.lock().map_err(|e| e.to_string())?;
    config.mode = mode;
    Ok(())
}

/// The Stop button: the Esc×2 equivalent — tell the brain the input was
/// released with the escape scope; the brain stops the run and settles on a
/// resting label (which also drops our pending queue, sprint 1.2 rule).
#[tauri::command]
pub fn stop_task(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let handle = { state.session.lock().map_err(|e| e.to_string())?.clone() };
    match handle {
        Some(handle) => handle.send_envelope(&Envelope::client(
            "computer.input.nack",
            serde_json::json!({ "scope": "escape", "cmd_ids": [], "released": [] }),
        )),
        None => Err("no active session".to_string()),
    }
}

// ── doctor ─────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct LocalServer {
    pub name: String,
    pub url: String,
    pub status: String,
}

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    /// Something listens on the brain port.
    pub brain_listening: bool,
    pub brain_url: String,
    pub local_servers: Vec<LocalServer>,
    pub provider: String,
    pub model: String,
    /// saved | missing | not-needed (as in DiagnosticReport.swift).
    pub key_state: String,
}

/// Diagnostics, mirroring `freefall doctor` (src/freefall/cli.py): the brain
/// port, local OpenAI-compatible servers, provider and key state. Never holds
/// a key, a request text or anything seen on screen.
#[tauri::command]
pub async fn doctor(state: State<'_, Arc<AppState>>) -> Result<DoctorReport, String> {
    let config = state.config.lock().map(|c| c.clone()).unwrap_or_default();

    let brain_listening = !BrainSupervisor::port_is_free(&config.brain.host, config.brain.port);
    let brain_url = format!(
        "ws://{}:{}/v1/session",
        config.brain.host, config.brain.port
    );

    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()
        .unwrap_or_default();

    let mut local_servers = Vec::new();
    for (name, url, models_path) in [
        ("ollama", "http://127.0.0.1:11434", "/api/tags"),
        ("lmstudio", "http://127.0.0.1:1234", "/v1/models"),
        ("vllm", "http://127.0.0.1:8000", "/v1/models"),
    ] {
        let status = match client.get(format!("{url}{models_path}")).send().await {
            Ok(response) if response.status().is_success() => {
                let models = response
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|value| {
                        value
                            .get("models")
                            .and_then(|m| m.as_array())
                            .map(|array| array.len())
                    })
                    .unwrap_or(0);
                format!("up ({models} models)")
            }
            Ok(_) => "answered (no models)".to_string(),
            Err(_) => "down".to_string(),
        };
        local_servers.push(LocalServer {
            name: name.to_string(),
            url: url.to_string(),
            status,
        });
    }

    let key_state = match &config.provider.key_env {
        None => "not-needed".to_string(),
        Some(var) => match std::env::var(var) {
            Ok(_) => "saved".to_string(),
            Err(_) => "missing".to_string(),
        },
    };

    Ok(DoctorReport {
        brain_listening,
        brain_url,
        local_servers,
        provider: config.provider.name,
        model: config.provider.model,
        key_state,
    })
}
