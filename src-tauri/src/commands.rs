//! Tauri commands: the frontend ↔ Rust bridge.
//!
//! MVP surface (docs/WINDOWS_GUI_SPEC.md section 7.2): config, brain control,
//! task submission, confirmations, doctor. The session itself (session.rs)
//! is wired in sprint-1; until then task commands report that plainly.

use crate::brain::{BrainStatus, BrainSupervisor};
use crate::config::Config;
use crate::AppState;
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tauri::State;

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

#[tauri::command]
pub async fn send_task(
    state: State<'_, Arc<AppState>>,
    text: String,
    mode: Option<String>,
) -> Result<(), String> {
    // TODO(sprint-1): enqueue input.text.append into the active session; with
    // no session, start the brain + session first (session.rs::connect_and_create).
    let _ = (state, text, mode);
    Err("session is not wired yet (sprint-1)".to_string())
}

#[tauri::command]
pub fn confirm(state: State<'_, Arc<AppState>>, confirm_id: String, approved: bool) -> Result<(), String> {
    // TODO(sprint-2): confirm.reply into the active session.
    let _ = state;
    log::debug!("confirm {confirm_id} approved={approved}");
    Ok(())
}

#[tauri::command]
pub fn set_mode(state: State<'_, Arc<AppState>>, mode: String) -> Result<(), String> {
    if !matches!(mode.as_str(), "dry-run" | "background" | "drive" | "guide") {
        return Err(format!("unknown mode {mode}"));
    }
    let mut config = state.config.lock().map_err(|e| e.to_string())?;
    config.mode = mode;
    Ok(())
}

#[tauri::command]
pub fn stop_task(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    // TODO(sprint-1): computer.input.nack {scope: "escape"} + cancel the run.
    let _ = state;
    Ok(())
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
