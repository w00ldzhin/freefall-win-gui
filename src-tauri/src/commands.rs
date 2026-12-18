//! Tauri commands: the frontend ↔ Rust bridge.
//!
//! MVP surface (docs/WINDOWS_GUI_SPEC.md section 7.2): config, brain control,
//! task submission, confirmations, doctor. The session itself (session.rs)
//! is wired in sprint-1; until then task commands report that plainly.

use crate::brain::{new_owner_token, owner_proof, BrainStatus, BrainSupervisor, OwnerRole};
use crate::config::Config;
use crate::executor::Mode;
use crate::protocol::{Envelope, SessionCreate};
use crate::session::{spawn_event_router, RouterContext, RouterTarget, Session, SessionHandle};
use crate::AppState;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{Emitter, State};
use tokio::sync::oneshot;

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
/// pointer), drive when the user granted consent (real mouse and keyboard).
/// A bound session captures `app` (only the target's windows, composited on
/// black); an unbound one captures the full screen. Platform windows. The
/// owner handshake fields are filled by the caller when it started the brain.
fn build_session_create(mode: &Mode, config: &Config, target_app: Option<&str>) -> SessionCreate {
    let bound = target_app.is_some();
    let mut modes = vec!["dry-run".to_string(), "guide".to_string()];
    if bound {
        modes.push("background".to_string());
    }
    if config.drive_consent {
        modes.push("drive".to_string());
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
            match mode {
                Mode::Guide => "none",
                Mode::Background => "uia",
                Mode::Drive => "hid-events",
                Mode::DryRun => "dry-run",
            }
            .to_string(),
        ),
        target_app: target_app.map(str::to_string),
        // live/voice.out/draw land in later sprints; ax.query/ax.elements
        // are served from sprint 2.1 (the router answers them regardless —
        // the capabilities gate only the brain's requests).
        capabilities: vec![],
        drive_consent: Some(config.drive_consent),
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

/// Minimize the Command Box window (the × button). A system tray lands in a
/// later sprint; until then this minimizes to the taskbar.
#[tauri::command]
pub fn minimize_window(app: tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager;
    if let Some(win) = app.get_webview_window("main") {
        win.minimize().map_err(|e| e.to_string())?;
    }
    Ok(())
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
        // Drive moves the real mouse and keyboard: it needs the user's
        // consent (spec 3.7), granted through the Command Box dialog.
        Some("drive") => {
            let consent = state.config.lock().map_err(|e| e.to_string())?.drive_consent;
            if !consent {
                return Err("drive needs consent: confirm it in the dialog".to_string());
            }
            Mode::Drive
        }
        Some(other) => return Err(format!("unknown mode {other}")),
    };

    let arc = state.inner().clone();
    let handle = ensure_session(&app, &arc, &mode, router_target).await?;

    handle.send_envelope(&Envelope::client(
        "input.text.append",
        serde_json::json!({ "text": text }),
    ))?;
    Ok(())
}

/// Reuse the live session or raise a new one: connect, start the capture
/// pipeline, spawn the event router, and remember the handle. The guard
/// never crosses an await: the handle is cloned out first.
async fn ensure_session(
    app: &tauri::AppHandle,
    arc: &Arc<AppState>,
    mode: &Mode,
    target: Option<RouterTarget>,
) -> Result<SessionHandle, String> {
    let existing = arc.session.lock().map_err(|e| e.to_string())?.clone();
    if let Some(live) = existing {
        if live.mode == *mode {
            return Ok(live.handle);
        }
        // The mode changed: the brain plans against session.create's mode,
        // so the old session must go. Closing it ends its router, which drops
        // the capture pipeline and the input monitor.
        log::info!(
            "mode {} -> {}: starting a new session",
            live.mode.as_str(),
            mode.as_str()
        );
        live.handle.close();
    }
    let config = arc.config.lock().map_err(|e| e.to_string())?.clone();
    let url = brain_url(&config);
    let mut create = build_session_create(mode, &config, target.as_ref().map(|t| t.name.as_str()));
    // Owner handshake (spec 3.3): prove the token this client gave the brain
    // it started, and expect the brain's proof back in session.created. A
    // brain someone else runs gets no proof (the router serves it unverified).
    let expected_brain_proof = if let Some(token) = arc.brain.owner_token() {
        let nonce = new_owner_token();
        create.owner_nonce = Some(nonce.clone());
        create.owner_proof = Some(owner_proof(&token, OwnerRole::App, &nonce));
        Some(owner_proof(&token, OwnerRole::Brain, &nonce))
    } else {
        None
    };
    let (frame_tx, frame_rx) =
        tokio::sync::mpsc::unbounded_channel::<(u32, u32, u32, Option<[f64; 4]>)>();
    let session = Session::connect(&url, &create).await?;
    session
        .start_capture(CAPTURE_INTERVAL, frame_tx, target.as_ref().map(|t| t.binding))
        .await?;
    let handle = session.handle();
    // The input monitor (Esc×2 / takeover); without it the Stop button still
    // sends the same nack.
    let (monitor, user_events) = match crate::hooks::Monitor::start() {
        Ok((monitor, rx)) => (Some(monitor), Some(rx)),
        Err(e) => {
            log::warn!("input monitor: {e} (Esc×2 falls back to the Stop button)");
            (None, None)
        }
    };
    spawn_event_router(
        app.clone(),
        session,
        *mode,
        target,
        frame_rx,
        RouterContext {
            expected_brain_proof,
            brain: arc.brain.clone(),
            monitor,
            user_events,
            drive_consent: config.drive_consent,
            ui_stop: arc.ui_stop.clone(),
        },
    );
    *arc.session.lock().map_err(|e| e.to_string())? = Some(crate::session::LiveSession {
        handle: handle.clone(),
        mode: *mode,
    });
    Ok(handle)
}

/// The confirm-pill answer: `confirm.reply` into the live session. The
/// brain also denies on its own timeout; this is the explicit client answer
/// (protocol: a timeout is a denial).
#[tauri::command]
pub fn confirm(state: State<'_, Arc<AppState>>, confirm_id: String, approved: bool) -> Result<(), String> {
    let handle = {
        state
            .session
            .lock()
            .map_err(|e| e.to_string())?
            .as_ref()
            .map(|live| live.handle.clone())
    };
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
    let mode = Mode::parse(&mode).ok_or_else(|| format!("unknown mode {mode}"))?;
    // Drive needs the user's consent (spec 3.7): the Command Box consent
    // dialog grants it through set_drive_consent.
    if mode == Mode::Drive {
        let consent = state.config.lock().map_err(|e| e.to_string())?.drive_consent;
        if !consent {
            return Err("drive needs consent: confirm it in the dialog".to_string());
        }
    }
    let mut config = state.config.lock().map_err(|e| e.to_string())?;
    config.mode = mode.as_str().to_string();
    Ok(())
}

/// The Drive consent dialog's answer (spec 3.7): the user confirms that
/// Freefall may move the real mouse and keyboard. Granted once, it stays
/// granted (config.toml); drive mode unlocks with it.
#[tauri::command]
pub fn set_drive_consent(state: State<'_, Arc<AppState>>, granted: bool) -> Result<(), String> {
    let mut config = state.config.lock().map_err(|e| e.to_string())?;
    config.drive_consent = granted;
    let path = Config::config_path().ok_or("config path unknown")?;
    config.save(&path)?;
    Ok(())
}

/// The Stop button: the Esc×2 equivalent — tell the brain the input was
/// released with the escape scope; the brain stops the run and settles on a
/// resting label (which also drops our pending queue, sprint 1.2 rule). The
/// router also lets go of any held drive input (ui_stop).
#[tauri::command]
pub fn stop_task(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.ui_stop.store(true, Ordering::Relaxed);
    let handle = {
        state
            .session
            .lock()
            .map_err(|e| e.to_string())?
            .as_ref()
            .map(|live| live.handle.clone())
    };
    match handle {
        Some(handle) => handle.send_envelope(&Envelope::client(
            "computer.input.nack",
            serde_json::json!({ "scope": "escape", "cmd_ids": [], "released": [] }),
        )),
        None => Err("no active session".to_string()),
    }
}

// ── push-to-talk (Sprint 3, spec 3.11) ──────────────────────────────────────

/// The push-to-talk recording: one at a time, driven by the talk shortcut
/// (hold = record, release = send) and the Command Box mic button.
#[derive(Default)]
pub struct PttState {
    /// Bumped on every start claim. A start's error path only releases the
    /// slot while its own claim is still the latest, so a stale failure can
    /// never clear a newer recording's state.
    generation: u64,
    /// A recording is live, or a start/release is still in flight.
    busy: bool,
    /// The release is in progress (mic closing, frames flushing): a new
    /// press is ignored until it ends, so two recordings never interleave
    /// on the socket.
    stopping: bool,
    /// A release landed while a start was still in flight (session
    /// connecting, mic opening). The start completes that stop as soon as
    /// the mic exists, so a quick tap never leaves a recording nobody will
    /// stop. (If the mic thread ends on its own because the session closed,
    /// the next release clears `busy` — the state heals itself.)
    stop_requested: bool,
    shutdown: Option<Arc<AtomicBool>>,
    /// Resolves after the mic thread queued its last frame (including the
    /// flushed tail), so `input.audio.end` goes out last.
    done: Option<oneshot::Receiver<()>>,
}

/// Push-to-talk start: raise the session when there is none, open the
/// microphone on its own thread, and stream kind=2 frames (PCM16 24 kHz
/// mono, the audio's own `seq`) until [`ptt_stop`]. Idempotent: a second
/// press while recording (or starting) is a no-op.
#[tauri::command]
pub async fn ptt_start(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let arc = state.inner().clone();
    ptt_start_impl(app, arc).await
}

/// The same flow for the global talk shortcut (the handler in lib.rs).
pub async fn ptt_start_impl(app: tauri::AppHandle, arc: Arc<AppState>) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        ptt_start_windows(app, arc).await
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, arc);
        Err("microphone capture is Windows-only for now (sprint 3)".to_string())
    }
}

#[cfg(target_os = "windows")]
async fn ptt_start_windows(app: tauri::AppHandle, arc: Arc<AppState>) -> Result<(), String> {
    // Claim the slot before any await: a concurrent start (button + shortcut,
    // a fast double press) is a no-op, never a second mic thread.
    let generation = {
        let mut ptt = arc.ptt.lock().map_err(|e| e.to_string())?;
        if ptt.busy {
            return Ok(());
        }
        ptt.busy = true;
        ptt.stopping = false;
        ptt.stop_requested = false;
        ptt.generation = ptt.generation.wrapping_add(1);
        ptt.generation
    };
    match start_recording(app.clone(), arc.clone()).await {
        Ok(()) => Ok(()),
        Err(e) => {
            let mut ptt = arc.ptt.lock().map_err(|e| e.to_string())?;
            if ptt.generation != generation {
                // A newer claim owns the slot now: this failure is stale,
                // leave the newer recording's state alone.
                return Err(e);
            }
            // The recording never got going: release the slot (a release
            // that landed meanwhile found nothing to stop — no frame was
            // ever sent). A thread still stuck opening the device gets the
            // shutdown signal too, best effort.
            if let Some(shutdown) = ptt.shutdown.take() {
                shutdown.store(true, Ordering::Relaxed);
            }
            ptt.done = None; // drop the receiver; the thread's send is a no-op
            ptt.busy = false;
            ptt.stopping = false;
            ptt.stop_requested = false;
            Err(e)
        }
    }
}

/// The recording flow: session, mic thread, and the hand-off. A release
/// that lands while this is in flight is completed here (via
/// `stop_requested`), so the mic never outlives the user's hold.
#[cfg(target_os = "windows")]
async fn start_recording(app: tauri::AppHandle, arc: Arc<AppState>) -> Result<(), String> {
    let config = { arc.config.lock().map_err(|e| e.to_string())?.clone() };
    let mode = Mode::parse(&config.mode).unwrap_or_default();
    // Voice rides an ordinary session: raise one when there is none.
    let handle = ensure_session(&app, &arc, &mode, None).await?;

    let (start_tx, start_rx) = oneshot::channel::<Result<(), String>>();
    let (done_tx, done_rx) = oneshot::channel::<()>();
    let shutdown = Arc::new(AtomicBool::new(false));
    let task_shutdown = shutdown.clone();
    let mic_handle = handle.clone();
    let mic_app = app.clone();
    let join = std::thread::Builder::new()
        .name("freefall-mic".to_string())
        .spawn(move || {
            let result =
                crate::audio::run_mic_thread(mic_handle, mic_app, task_shutdown, start_tx, done_tx);
            if let Err(e) = result {
                log::warn!("mic thread stopped: {e}");
            }
        })
        .map_err(|e| format!("spawn mic thread: {e}"))?;
    // Publish the stop handles before waiting on the stream: a release that
    // lands while the mic opens takes them and stops the recording like any
    // other release.
    {
        let mut ptt = arc.ptt.lock().map_err(|e| e.to_string())?;
        ptt.shutdown = Some(shutdown);
        ptt.done = Some(done_rx);
    }

    // The indicator lights only once the stream is really up — or the caller
    // learns plainly that the mic failed to open (no device, busy device).
    let started = tokio::time::timeout(Duration::from_secs(5), start_rx)
        .await
        .map_err(|_| "mic: startup timed out".to_string())?
        .map_err(|_| "mic: startup failed".to_string())?;

    // What the slot looks like now, decided under the lock and then acted on
    // without holding it (the guard must not cross the await below).
    enum Outcome {
        /// The release completed while the mic was opening (it took the stop
        /// handles, flushed, ended): nothing left to do.
        Done,
        /// A release owns the stop in progress: it flushes the tail, sends
        /// input.audio.end and clears the slot.
        StopOwned,
        /// A release landed before the stop handles existed: this start
        /// completes that stop.
        StopRequested(Arc<AtomicBool>, oneshot::Receiver<()>),
        /// The recording is live.
        Live,
    }
    let outcome = {
        let mut ptt = arc.ptt.lock().map_err(|e| e.to_string())?;
        if !ptt.busy {
            Outcome::Done
        } else if ptt.stopping {
            Outcome::StopOwned
        } else if ptt.stop_requested {
            ptt.stop_requested = false;
            ptt.stopping = true;
            Outcome::StopRequested(
                ptt.shutdown.take().expect("stop handles published above"),
                ptt.done.take().expect("stop handles published above"),
            )
        } else {
            Outcome::Live
        }
    };
    match outcome {
        Outcome::Done | Outcome::StopOwned => {
            drop(join); // detach: the release waits for the thread
            return Ok(());
        }
        Outcome::StopRequested(shutdown, done) => {
            drop(join);
            finish_stop(app, arc, Some(shutdown), Some(done)).await;
            return Ok(());
        }
        Outcome::Live => {}
    }
    started?;
    drop(join); // detach: the thread ends on the shutdown signal
    let _ = app.emit("agent:ptt", serde_json::json!({ "active": true, "level": 0.0 }));
    Ok(())
}

/// Push-to-talk stop: close the microphone, wait for every frame (and the
/// flushed tail) to reach the socket, then send `input.audio.end` (`{}`) —
/// the brain transcribes what was held (STT) and turns it into a task.
/// Idempotent: stopping when not recording (or while the release is already
/// flushing) is a no-op, so the button and the shortcut can both fire.
#[tauri::command]
pub async fn ptt_stop(state: State<'_, Arc<AppState>>, app: tauri::AppHandle) -> Result<(), String> {
    let arc = state.inner().clone();
    ptt_stop_impl(app, arc).await
}

/// The same flow for the global talk shortcut (the handler in lib.rs).
pub async fn ptt_stop_impl(app: tauri::AppHandle, arc: Arc<AppState>) -> Result<(), String> {
    let (shutdown, done) = {
        let mut ptt = arc.ptt.lock().map_err(|e| e.to_string())?;
        if !ptt.busy || ptt.stopping {
            return Ok(());
        }
        if ptt.shutdown.is_none() {
            // A start is still in flight (session connecting, mic opening):
            // it completes this stop as soon as the mic exists, so a quick
            // tap never leaves a recording nobody will stop. (`stopping`
            // stays false: the start — not a release in flight — owns the
            // cleanup, and the start's outcome check relies on this.)
            ptt.stop_requested = true;
            return Ok(());
        }
        ptt.stopping = true;
        (ptt.shutdown.take(), ptt.done.take())
    };
    finish_stop(app, arc, shutdown, done).await;
    Ok(())
}

/// The release half: signal the mic, wait for its last frame (including the
/// flushed tail) to reach the socket, then send `input.audio.end` after it —
/// the brain transcribes what was held — and reset the indicator and slot.
async fn finish_stop(
    app: tauri::AppHandle,
    arc: Arc<AppState>,
    shutdown: Option<Arc<AtomicBool>>,
    done: Option<oneshot::Receiver<()>>,
) {
    if let Some(shutdown) = shutdown {
        shutdown.store(true, Ordering::Relaxed);
    }
    // Every kind=2 frame (including the flushed tail) is queued onto the
    // session socket before input.audio.end: the same channel is FIFO and
    // the mic thread resolves `done` after its last frame. A stuck device
    // must not hang the release, so the wait is bounded.
    if let Some(done) = done {
        let _ = tokio::time::timeout(Duration::from_secs(5), done).await;
    }
    let handle = {
        arc.session
            .lock()
            .map(|s| s.as_ref().map(|live| live.handle.clone()))
            .ok()
            .flatten()
    };
    if let Some(handle) = handle {
        if handle
            .send_envelope(&Envelope::client("input.audio.end", serde_json::json!({})))
            .is_err()
        {
            log::info!("input.audio.end send failed: session closed");
        }
    }
    let _ = app.emit("agent:ptt", serde_json::json!({ "active": false }));
    let mut ptt = arc.ptt.lock().expect("ptt state poisoned");
    ptt.busy = false;
    ptt.stopping = false;
    ptt.stop_requested = false;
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
