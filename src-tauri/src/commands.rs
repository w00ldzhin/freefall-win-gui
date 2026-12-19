//! Tauri commands: the frontend ↔ Rust bridge.
//!
//! MVP surface (docs/WINDOWS_GUI_SPEC.md section 7.2): config, brain control,
//! task submission, confirmations, doctor. The session itself (session.rs)
//! is wired in sprint-1; until then task commands report that plainly.

use crate::brain::{
    self, new_owner_token, owner_proof, BrainStatus, BrainSupervisor, OwnerRole,
};
use crate::config::{self, Config};
use crate::executor::Mode;
use crate::history::HistoryEntry;
use crate::protocol::{Envelope, SessionCreate};
use crate::session::{spawn_event_router, RouterContext, RouterTarget, Session, SessionHandle};
use crate::AppState;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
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

/// Save a settings patch (the Settings window sends only what changed):
/// merge into the live config, persist config.toml. Any save ends the first
/// run (the onboarding wizard does not open again).
#[tauri::command]
pub fn save_config(state: State<'_, Arc<AppState>>, patch: ConfigPatch) -> Result<(), String> {
    let updated = {
        let current = state.config.lock().map_err(|e| e.to_string())?;
        apply_patch(&current, &patch)
    };
    let path = Config::config_path().ok_or("config path unknown")?;
    updated.save(&path)?;
    *state.config.lock().map_err(|e| e.to_string())? = updated;
    log::info!("config saved");
    Ok(())
}

#[tauri::command]
pub fn brain_status(state: State<'_, Arc<AppState>>) -> BrainStatus {
    state.brain.status()
}

/// Push the brain status to the UI: the Command Box footer follows every
/// state change (auto-start at launch, the tray's restart, a manual
/// start/stop) instead of reading it once at init.
fn emit_brain_status(app: &tauri::AppHandle, status: &BrainStatus) {
    let _ = app.emit("agent:brain", status);
}

#[tauri::command]
pub async fn start_brain(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
) -> Result<BrainStatus, String> {
    let config = { state.config.lock().map_err(|e| e.to_string())?.clone() };
    let brain = state.brain.clone();
    let status = brain.ensure_running(&config, &state.keys).await?;
    emit_brain_status(&app, &status);
    Ok(status)
}

#[tauri::command]
pub async fn stop_brain(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let brain = state.brain.clone();
    let blocking = brain.clone();
    // The first ? unwraps the join error, the second the stop's own result.
    tauri::async_runtime::spawn_blocking(move || blocking.stop())
        .await
        .map_err(|e| e.to_string())??;
    let status = brain.status();
    emit_brain_status(&app, &status);
    Ok(())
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
        // The Settings window's Confirmations toggle: routine tasks can skip
        // the countdown pill.
        confirmations: Some(config.safety.confirmations),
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

/// Minimize the Command Box window (the × button): the tray icon keeps the
/// app running (sprint 4 menu: Open / Settings / History / Restart / Quit).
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
    // History replay (spec 4.6): the request rides `input.text.append`
    // with `replay: true` — the brain never remembers a replayed task.
    replay: Option<bool>,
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

    let mut payload = serde_json::json!({ "text": text });
    if replay.unwrap_or(false) {
        payload["replay"] = serde_json::json!(true);
    }
    handle.send_envelope(&Envelope::client("input.text.append", payload))?;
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
            history: arc.history.clone(),
        },
    );
    *arc.session.lock().map_err(|e| e.to_string())? = Some(crate::session::LiveSession {
        handle: handle.clone(),
        mode: *mode,
    });
    Ok(handle)
}

// ── confirm pill focus (the Start Menu search stays open) ───────────────────

/// How long Windows gets to actually move the keyboard after
/// SetForegroundWindow before the confirm reply goes out: too soon and the
/// brain's Enter still lands in Freefall's own window.
const FOREGROUND_SETTLE: Duration = Duration::from_millis(45);

/// The window that owned the keyboard when the latest confirm.request
/// arrived (0: nothing remembered). A click on the Confirm Pill moves focus
/// to Freefall; the brain's next keystroke would then land in its own window
/// instead of the user's (the Start Menu search the task opened).
/// [`remember_foreground_window`] captures it, [`confirm`] hands the keyboard
/// back before the reply goes out.
static CONFIRM_TARGET: AtomicIsize = AtomicIsize::new(0);

/// Remember the window that owns the keyboard right now — called when the
/// confirm request appears, before any focus change. Returns the captured
/// handle (0: none), so the UI can log what it caught.
#[tauri::command]
pub fn remember_foreground_window() -> isize {
    let hwnd = crate::winapi::foreground_window();
    // A fresh request resets any stale target: 0 means "nothing to restore".
    CONFIRM_TARGET.store(hwnd, Ordering::Relaxed);
    log::debug!("confirm target: foreground window {hwnd}");
    hwnd
}

/// Hand the keyboard back to the remembered window, then wait a beat for
/// Windows to move it, so the brain's next keystroke lands there. A target
/// that closed (or was never captured) skips the restore: the reply still
/// goes out, focus stays wherever it is.
async fn restore_confirm_target() {
    let hwnd = CONFIRM_TARGET.swap(0, Ordering::Relaxed);
    if hwnd == 0 || !crate::winapi::is_window(hwnd) {
        return;
    }
    let restored = crate::winapi::set_foreground(hwnd);
    log::info!("confirm target: focus restored to window {hwnd} ({restored})");
    tokio::time::sleep(FOREGROUND_SETTLE).await;
}

/// The confirm-pill answer: `confirm.reply` into the live session. The
/// brain also denies on its own timeout; this is the explicit client answer
/// (protocol: a timeout is a denial). An approval first hands the keyboard
/// back to the window that owned it when the request arrived — the brain's
/// next keystroke must land in the user's window (the Start Menu search),
/// not in Freefall's.
#[tauri::command]
pub async fn confirm(
    state: State<'_, Arc<AppState>>,
    confirm_id: String,
    approved: bool,
) -> Result<(), String> {
    if approved {
        restore_confirm_target().await;
    }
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

// ── config patch (sprint 4: the Settings window saves a partial config) ────

#[derive(Debug, Default, Deserialize)]
pub struct ConfigPatch {
    pub provider: Option<ProviderPatch>,
    pub shortcuts: Option<ShortcutsPatch>,
    pub brain: Option<BrainPatch>,
    pub timeouts: Option<TimeoutsPatch>,
    pub safety: Option<SafetyPatch>,
    pub mode: Option<String>,
    pub drive_consent: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ProviderPatch {
    pub name: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub disable_thinking: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ShortcutsPatch {
    pub command_box: Option<String>,
    pub talk: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BrainPatch {
    /// None: leave as is; Some(None): clear the configured path;
    /// Some(Some(path)): set it.
    pub python: Option<Option<String>>,
    pub port: Option<u16>,
    pub auto_start: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct TimeoutsPatch {
    pub brain_start_secs: Option<u64>,
    pub request_timeout_s: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct SafetyPatch {
    pub confirmations: Option<bool>,
}

/// Merge the patch into the current config: fields the patch does not name
/// stay as they are.
pub fn apply_patch(base: &Config, patch: &ConfigPatch) -> Config {
    let mut config = base.clone();
    if let Some(provider) = &patch.provider {
        if let Some(name) = &provider.name {
            config.provider.name = name.trim().to_string();
        }
        if let Some(model) = &provider.model {
            config.provider.model = model.trim().to_string();
        }
        if let Some(base_url) = &provider.base_url {
            config.provider.base_url = base_url.trim().to_string();
        }
        if let Some(disable_thinking) = provider.disable_thinking {
            config.provider.disable_thinking = disable_thinking;
        }
    }
    if let Some(shortcuts) = &patch.shortcuts {
        if let Some(command_box) = &shortcuts.command_box {
            config.shortcuts.command_box = command_box.trim().to_string();
        }
        if let Some(talk) = &shortcuts.talk {
            config.shortcuts.talk = talk.trim().to_string();
        }
    }
    if let Some(brain) = &patch.brain {
        // None: leave as is; Some(None): clear; Some(Some(path)): set.
        if let Some(python) = &brain.python {
            config.brain.python = python
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        if let Some(port) = brain.port {
            config.brain.port = port;
        }
        if let Some(auto_start) = brain.auto_start {
            config.brain.auto_start = auto_start;
        }
    }
    if let Some(timeouts) = &patch.timeouts {
        if let Some(brain_start_secs) = timeouts.brain_start_secs {
            config.timeouts.brain_start_secs = brain_start_secs;
        }
        if let Some(request_timeout_s) = timeouts.request_timeout_s {
            config.timeouts.request_timeout_s = request_timeout_s;
        }
    }
    if let Some(safety) = &patch.safety {
        if let Some(confirmations) = safety.confirmations {
            config.safety.confirmations = confirmations;
        }
    }
    if let Some(mode) = &patch.mode {
        // An unknown mode never lands in the config (the Command Box and
        // set_mode gate the same way).
        if Mode::parse(mode).is_some() {
            config.mode = mode.clone();
        }
    }
    if let Some(drive_consent) = patch.drive_consent {
        config.drive_consent = drive_consent;
    }
    config
}

// ── doctor (sprint 4, spec 4.7) ─────────────────────────────────────────────

/// One doctor item: the UI colours the status dot by `status`.
#[derive(Debug, Clone, Serialize)]
pub struct DoctorCheck {
    /// python | microphone | capture | provider | brain.
    pub id: String,
    pub title: String,
    /// ok | warn | error.
    pub status: String,
    pub detail: String,
    /// What to do about it (the `fixes` list of cli.py::cmd_doctor).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// The doctor report: one check per component, never a key, a request text
/// or anything seen on screen (DiagnosticReport.swift).
#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub checks: Vec<DoctorCheck>,
    pub provider: String,
    pub model: String,
    /// Something listens on the brain port.
    pub brain_listening: bool,
    pub brain_url: String,
}

/// Everything the doctor checks derive from — collected by `run_doctor`
/// (TCP port, cpal microphone, WGC probe, keystore, local-server scan), so
/// the check logic itself stays pure and testable.
pub struct DoctorFacts {
    pub provider: String,
    pub model: String,
    /// The resolved Python for freefall-brain; None: none found.
    pub python: Option<PathBuf>,
    pub brain_listening: bool,
    pub brain_auto_start: bool,
    /// The default microphone (Ok: device name).
    pub microphone: Result<String, String>,
    /// Screen capture availability (Ok: description).
    pub capture: Result<String, String>,
    /// saved | missing | not-needed (KeyStore::state).
    pub key_state: String,
    /// (name, "up (N models)" | "answered (no models)" | "down") for the
    /// local OpenAI-compatible servers (cli.py::_local_servers).
    pub local_servers: Vec<(String, String)>,
    /// The provider's base_url (custom OpenAI-compatible server).
    pub base_url: String,
    /// The custom server probe (GET <base_url>/models), collected by
    /// run_doctor: Some(Ok(model_count)) when it answered, Some(Err(why))
    /// when it did not, None when the provider is not custom (or the URL is
    /// too broken to probe — build_doctor_checks flags that itself).
    pub custom_server: Option<Result<usize, String>>,
}

/// One healthy check.
fn ok_check(id: &str, title: &str, detail: String) -> DoctorCheck {
    DoctorCheck {
        id: id.to_string(),
        title: title.to_string(),
        status: "ok".to_string(),
        detail,
        fix: None,
    }
}

/// A usable http(s) URL (the custom provider's base_url).
fn is_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// The custom OpenAI-compatible provider check: the base_url must be set and
/// well-formed, and the server (GET <base_url>/models, probed by run_doctor)
/// must answer. The key is optional — a local server runs without one.
fn custom_provider_check(facts: &DoctorFacts) -> (String, String, Option<String>) {
    let base_url = facts.base_url.trim();
    if base_url.is_empty() {
        return (
            "error".to_string(),
            "Base URL не задан — custom-провайдер не знает, к какому серверу обращаться".to_string(),
            Some(
                "Укажите base_url OpenAI-совместимого сервера в Настройках (например \
                 http://127.0.0.1:8080/v1 для llama.cpp)."
                    .into(),
            ),
        );
    }
    if !is_http_url(base_url) {
        return (
            "error".to_string(),
            format!("Base URL некорректен: {base_url}"),
            Some(
                "Ожидается http:// или https:// URL (например \
                 https://integrate.api.nvidia.com/v1)."
                    .into(),
            ),
        );
    }
    match &facts.custom_server {
        Some(Ok(models)) => (
            "ok".to_string(),
            format!("Сервер {base_url} отвечает ({models} моделей)"),
            None,
        ),
        Some(Err(why)) => (
            "error".to_string(),
            format!("Сервер {base_url} не отвечает: {why}"),
            Some(
                "Проверьте, что сервер запущен и адрес верный; при необходимости укажите \
                 API-ключ в Настройках."
                    .into(),
            ),
        ),
        None => (
            "warn".to_string(),
            format!("Сервер {base_url} не проверен"),
            Some("Запустите «Диагностика → Запустить проверку», чтобы проверить сервер.".into()),
        ),
    }
}

/// The check list derived from the facts (cli.py::cmd_doctor: per-component
/// status + a fixes list). Pure logic — the I/O lives in `run_doctor`.
pub fn build_doctor_checks(facts: &DoctorFacts) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();

    // 1. freefall-brain: the Python that runs it.
    match &facts.python {
        Some(path) => checks.push(ok_check(
            "python",
            "freefall-brain",
            format!("Python: {}", path.display()),
        )),
        None => checks.push(DoctorCheck {
            id: "python".into(),
            title: "freefall-brain".into(),
            status: "error".into(),
            detail: "python.exe не найден — brain не сможет запуститься".into(),
            fix: Some(
                "Укажите путь к python.exe в Настройках → freefall-brain (в MSI-установке это \
                 brain\\python\\python.exe, либо venv репозитория freefall)."
                    .into(),
            ),
        }),
    }

    // 2. Microphone (push-to-talk). Absence is not fatal: text works —
    // the check downgrades to a warning.
    match &facts.microphone {
        Ok(name) => checks.push(ok_check("microphone", "Микрофон", format!("Устройство: {name}"))),
        Err(why) => checks.push(DoctorCheck {
            id: "microphone".into(),
            title: "Микрофон".into(),
            status: "warn".into(),
            detail: format!("Недоступен ({why}) — голосовой ввод не работает, текстовый работает."),
            fix: Some(
                "Подключите микрофон и проверьте устройство ввода в параметрах звука Windows."
                    .into(),
            ),
        }),
    }

    // 3. Screen capture (the model's eyes).
    match &facts.capture {
        Ok(desc) => checks.push(ok_check("capture", "Захват экрана", desc.clone())),
        Err(why) => checks.push(DoctorCheck {
            id: "capture".into(),
            title: "Захват экрана".into(),
            status: "error".into(),
            detail: format!("Недоступен: {why} — модель не увидит экран."),
            fix: Some(
                "Нужны Windows 10 1903+ и десктоп-сессия с видеодрайвером (удалённая сессия, \
                 session 0 или блокировка политикой выключают WGC)."
                    .into(),
            ),
        }),
    }

    // 4. Provider: the key for a cloud provider, the server for a local one,
    // the base URL + a live probe for a custom OpenAI-compatible server.
    let provider = config::canonical_provider(&facts.provider);
    let (status, detail, fix) = if provider == "ollama" {
        match facts
            .local_servers
            .iter()
            .find(|(name, _)| config::canonical_provider(name) == "ollama")
        {
            Some((_, server_status)) if server_status.starts_with("up") => (
                "ok".to_string(),
                format!("Ollama: {server_status}"),
                None,
            ),
            _ => (
                "error".to_string(),
                "Ollama не запущен на http://127.0.0.1:11434".to_string(),
                Some(
                    "Запустите Ollama (ollama serve) и скачайте модель (ollama pull …), либо \
                     выберите облачного провайдера в Настройках."
                        .into(),
                ),
            ),
        }
    } else if provider == "custom" {
        custom_provider_check(facts)
    } else {
        match facts.key_state.as_str() {
            "not-needed" => (
                "ok".to_string(),
                format!("Провайдер {} — ключ не нужен", facts.provider),
                None,
            ),
            "saved" => (
                "ok".to_string(),
                format!(
                    "Провайдер {} · модель {} · ключ сохранён",
                    facts.provider, facts.model
                ),
                None,
            ),
            _ => (
                "error".to_string(),
                format!(
                    "Провайдер {} · модель {} · ключ отсутствует",
                    facts.provider, facts.model
                ),
                Some(
                    "Введите API-ключ в Настройках → API-ключ (он хранится локально и уходит \
                     только в окружение процесса brain)."
                        .into(),
                ),
            ),
        }
    };
    checks.push(DoctorCheck {
        id: "provider".into(),
        title: "Провайдер".into(),
        status,
        detail,
        fix,
    });

    // 5. The brain port.
    if facts.brain_listening {
        checks.push(ok_check(
            "brain",
            "Brain",
            "слушает на своём порту".into(),
        ));
    } else if facts.brain_auto_start {
        checks.push(DoctorCheck {
            id: "brain".into(),
            title: "Brain".into(),
            status: "warn".into(),
            detail: "не запущен — поднимется автоматически при первой задаче".into(),
            fix: Some(
                "Или запустите его сразу: меню трея → Перезапустить Brain, либо Настройки → \
                 Brain → Запустить."
                    .into(),
            ),
        });
    } else {
        checks.push(DoctorCheck {
            id: "brain".into(),
            title: "Brain".into(),
            status: "error".into(),
            detail: "не запущен, автостарт выключен".into(),
            fix: Some(
                "Включите автостарт в Настройках → Brain или запустите brain вручную \
                 (freefall serve)."
                    .into(),
            ),
        });
    }

    checks
}

/// `python` from PATH (the where.exe probe; None when it is not there).
fn python_on_path() -> Option<PathBuf> {
    let output = std::process::Command::new("where.exe")
        .arg("python")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
}

/// Diagnostics, mirroring `freefall doctor` (src/freefall/cli.py): the brain
/// Python, the microphone, the screen capture, the provider (or the local
/// server) and the brain port. Never holds a key, a request text or anything
/// seen on screen.
#[tauri::command]
pub async fn run_doctor(state: State<'_, Arc<AppState>>) -> Result<DoctorReport, String> {
    let config = state.config.lock().map(|c| c.clone()).unwrap_or_default();

    let brain_listening = !BrainSupervisor::port_is_free(&config.brain.host, config.brain.port);
    let brain_url = format!(
        "ws://{}:{}/v1/session",
        config.brain.host, config.brain.port
    );

    // The brain's Python: configured path, dev tree, or PATH.
    let python = brain::find_brain_python(&config).or_else(python_on_path);

    // Quick synchronous probes (the doctor runs on demand, not per frame).
    let microphone = crate::audio::default_input_device_name();
    let capture = crate::capture::screen_capture_probe();

    // saved | missing | not-needed — never the key itself.
    let key_state = state.keys.state(&config.provider.name).to_string();

    // Local OpenAI-compatible servers (cli.py::_local_servers).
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
        local_servers.push((name.to_string(), status));
    }

    // The custom OpenAI-compatible server: GET <base_url>/models (Bearer when
    // a key is stored). An empty or malformed URL is left to build_doctor_checks
    // to flag — probing it would only produce a confusing error.
    let base_url = config.provider.base_url.trim().to_string();
    let custom_server = if config::canonical_provider(&config.provider.name) == "custom"
        && is_http_url(&base_url)
    {
        let mut request = client.get(format!("{}/models", base_url.trim_end_matches('/')));
        if let Some(key) = state.keys.get("custom") {
            request = request.bearer_auth(key);
        }
        Some(
            match request.send().await {
                Ok(response) if response.status().is_success() => {
                    // OpenAI returns {"data": [...]}; some servers {"models": [...]}.
                    let count = response
                        .json::<serde_json::Value>()
                        .await
                        .ok()
                        .and_then(|value| {
                            value
                                .get("data")
                                .and_then(|d| d.as_array())
                                .or_else(|| value.get("models").and_then(|m| m.as_array()))
                                .map(|array| array.len())
                        })
                        .unwrap_or(0);
                    Ok(count)
                }
                Ok(response) => Err(format!("HTTP {}", response.status())),
                Err(e) => Err(e.to_string()),
            },
        )
    } else {
        None
    };

    let checks = build_doctor_checks(&DoctorFacts {
        provider: config.provider.name.clone(),
        model: config.provider.model.clone(),
        python,
        brain_listening,
        brain_auto_start: config.brain.auto_start,
        microphone,
        capture,
        key_state,
        local_servers,
        base_url,
        custom_server,
    });

    Ok(DoctorReport {
        checks,
        provider: config.provider.name,
        model: config.provider.model,
        brain_listening,
        brain_url,
    })
}

// ── remote models (custom OpenAI-compatible provider) ───────────────────────

/// One model from the server's `/models` listing, as the Settings UI shows
/// it: the id a chat-completions call uses, and whether the model sees
/// screenshots (`supportsVision` on the JS side).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteModelInfo {
    pub id: String,
    pub supports_vision: bool,
}

/// The `/models` endpoint of a base_url, with the slash joined correctly:
/// "http://host/v1/" and "http://host/v1" both end at "http://host/v1/models".
/// An empty or non-http(s) URL is refused — the Settings UI says why.
pub fn models_endpoint(base_url: &str) -> Result<String, String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return Err("base_url не задан".to_string());
    }
    if !is_http_url(trimmed) {
        return Err(format!("base_url некорректен: {trimmed}"));
    }
    Ok(format!("{}/models", trimmed.trim_end_matches('/')))
}

/// Does this metadata value mention image input? Providers write modality
/// lists as arrays (`["text", "image"]`) or as strings (`"text+image"`).
fn metadata_mentions_image(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(items) => items.iter().any(metadata_mentions_image),
        serde_json::Value::String(text) => text.to_ascii_lowercase().contains("image"),
        _ => false,
    }
}

/// Vision from the provider's metadata, when it returns any:
/// `capabilities.vision`, `modalities`, `architecture.modality` (+ the
/// `input_modalities` variant). A model the metadata never marks as
/// image-capable stays false here — the name heuristic decides after.
fn metadata_says_vision(model: &serde_json::Value) -> bool {
    if model.pointer("/capabilities/vision").and_then(serde_json::Value::as_bool) == Some(true) {
        return true;
    }
    [
        "/modalities",
        "/architecture/modality",
        "/architecture/input_modalities",
    ]
    .iter()
    .filter_map(|path| model.pointer(path))
    .any(metadata_mentions_image)
}

/// Vision by the model's name (the provider returned no metadata): the names
/// known to take screenshots — the vl families (qwen2-vl, qwen2.5-vl,
/// qwen3-vl, nemotron-3.5-super-vl), the GPT/Gemini/Claude lines, and the
/// open-source VL models (pixtral, llava, minicpm-v). Case-insensitive.
fn looks_vision_by_name(name: &str) -> bool {
    const MARKERS: [&str; 17] = [
        "vl",
        "vision",
        "multimodal",
        "gpt-4o",
        "gpt-4.1",
        "gpt-5",
        "gemini",
        "claude-3",
        "claude-4",
        "qwen2-vl",
        "qwen2.5-vl",
        "qwen3-vl",
        "qwen3.5",
        "nemotron-3.5-super-vl",
        "pixtral",
        "llava",
        "minicpm-v",
    ];
    let name = name.to_ascii_lowercase();
    MARKERS.iter().any(|marker| name.contains(marker))
}

/// Parse the server's `/models` answer — OpenAI's `{"data": [...]}` or the
/// `{"models": [...]}` some servers use — into the list the Settings UI
/// shows: vision models first, alphabetical within each group. Entries
/// without an id (and duplicates) are dropped.
pub fn parse_remote_models(body: &serde_json::Value) -> Vec<RemoteModelInfo> {
    let entries = body
        .get("data")
        .and_then(serde_json::Value::as_array)
        .or_else(|| body.get("models").and_then(serde_json::Value::as_array));
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries.into_iter().flatten() {
        // OpenAI names the model `id`; ollama uses `name`.
        let id = entry
            .get("id")
            .or_else(|| entry.get("name"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .unwrap_or_default()
            .to_string();
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        models.push(RemoteModelInfo {
            supports_vision: metadata_says_vision(entry) || looks_vision_by_name(&id),
            id,
        });
    }
    // Vision models first (the Settings UI offers them for selection),
    // alphabetical within each group.
    models.sort_by(|a, b| {
        b.supports_vision
            .cmp(&a.supports_vision)
            .then_with(|| a.id.to_lowercase().cmp(&b.id.to_lowercase()))
    });
    models
}

/// Load the model list from an OpenAI-compatible server: GET
/// `<base_url>/models` with `Authorization: Bearer <key>` (the passed key
/// wins; otherwise the stored "custom" key from KeyStore), 8 s timeout.
/// The key is optional — a local server runs without one.
#[tauri::command]
pub async fn fetch_remote_models(
    state: State<'_, Arc<AppState>>,
    base_url: String,
    api_key: Option<String>,
) -> Result<Vec<RemoteModelInfo>, String> {
    let endpoint = models_endpoint(&base_url)?;
    // The passed key wins (the Settings UI may hold a freshly typed one that
    // is not saved yet); otherwise the stored "custom" key.
    let key = api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .or_else(|| state.keys.get("custom"));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| format!("http-клиент: {e}"))?;
    let mut request = client.get(&endpoint);
    if let Some(key) = key {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("сервер {endpoint} не отвечает: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("сервер ответил HTTP {}", response.status()));
    }
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| format!("ответ сервера не разобран как JSON: {e}"))?;
    let models = parse_remote_models(&body);
    log::info!("remote models: {} from {endpoint}", models.len());
    Ok(models)
}

// ── sprint 4: settings, keys, history, windows ──────────────────────────────

/// First run (spec 4.4): no config.toml on disk yet — the onboarding wizard
/// runs. Any settings save ends it.
#[tauri::command]
pub fn first_run() -> bool {
    match Config::config_path() {
        Some(path) => config::is_first_run(&path),
        // No APPDATA/HOME at all: treat it as first run, the wizard degrades
        // to the plain settings tab.
        None => true,
    }
}

/// Store an API key (secrets.json, apart from config.toml). The value never
/// reaches the logs — only the provider name does.
#[tauri::command]
pub fn set_api_key(state: State<'_, Arc<AppState>>, provider: String, key: String) -> Result<(), String> {
    // Canonicalized so the upstream alias "openai-compatible" stores under
    // "custom" like the Settings UI does.
    let provider = config::canonical_provider(provider.trim());
    if !config::PROVIDERS.contains(&provider.as_str()) {
        return Err(format!("unknown provider {provider}"));
    }
    state.keys.set(&provider, &key)?;
    log::info!("api key: {provider} saved");
    Ok(())
}

/// Remove a stored API key.
#[tauri::command]
pub fn clear_api_key(state: State<'_, Arc<AppState>>, provider: String) -> Result<(), String> {
    state.keys.delete(provider.trim())
}

/// The key state the Settings UI shows: saved | missing | not-needed.
#[tauri::command]
pub fn api_key_state(state: State<'_, Arc<AppState>>, provider: String) -> String {
    state.keys.state(provider.trim()).to_string()
}

/// Auto-search the brain's Python: the configured path, the dev tree
/// (upstream-freefall with a venv), the standard install paths.
#[tauri::command]
pub fn find_brain_python(state: State<'_, Arc<AppState>>) -> Option<String> {
    let config = state.config.lock().map(|c| c.clone()).unwrap_or_default();
    brain::find_brain_python(&config).map(|path| path.to_string_lossy().to_string())
}

/// The task history (newest first) for the History tab.
#[tauri::command]
pub fn history_list(state: State<'_, Arc<AppState>>) -> Vec<HistoryEntry> {
    state.history.list()
}

/// Drop the whole task history.
#[tauri::command]
pub fn history_clear(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.history.clear();
    Ok(())
}

/// Show a window (the tray menu, the Command Box gear): the settings window
/// also receives the tab to switch to (`settings` / `history` / `doctor`).
#[tauri::command]
pub fn show_window(
    app: tauri::AppHandle,
    label: String,
    tab: Option<String>,
) -> Result<(), String> {
    use tauri::Manager;
    let win = app
        .get_webview_window(&label)
        .ok_or_else(|| format!("no window {label}"))?;
    if let Some(tab) = tab {
        let _ = win.emit("settings:tab", serde_json::json!({ "tab": tab }));
    }
    win.show().map_err(|e| e.to_string())?;
    win.set_focus().map_err(|e| e.to_string())?;
    Ok(())
}

/// Hide a window (the wizard's "Close"): the settings window hides instead of
/// closing, so reopening is instant.
#[tauri::command]
pub fn hide_window(app: tauri::AppHandle, label: String) -> Result<(), String> {
    use tauri::Manager;
    let win = app
        .get_webview_window(&label)
        .ok_or_else(|| format!("no window {label}"))?;
    win.hide().map_err(|e| e.to_string())
}

/// Resize the main window to its content (Command Box auto-fit): the frontend
/// measures `.command-box` and asks for the new logical size, so no empty
/// rectangle is left below the panel when a section shows or hides.
#[tauri::command]
pub fn set_window_size(app: tauri::AppHandle, width: f64, height: f64) -> Result<(), String> {
    use tauri::{LogicalSize, Manager};
    let win = app
        .get_webview_window("main")
        .ok_or_else(|| "no window main".to_string())?;
    win.set_size(LogicalSize::new(width, height))
        .map_err(|e| e.to_string())
}

// ── tests (sprint 4: config patch + doctor checks) ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ── config patch ────────────────────────────────────────────────────────

    #[test]
    fn patch_changes_provider_model_and_shortcuts() {
        let base = Config::default();
        let patch: ConfigPatch = serde_json::from_value(serde_json::json!({
            "provider": { "name": "openai", "model": "gpt-5.2" },
            "shortcuts": { "command_box": "Ctrl+Alt+F", "talk": "Ctrl+Space" },
        }))
        .unwrap();
        let config = apply_patch(&base, &patch);
        assert_eq!(config.provider.name, "openai");
        assert_eq!(config.provider.model, "gpt-5.2");
        assert_eq!(config.shortcuts.command_box, "Ctrl+Alt+F");
        assert_eq!(config.shortcuts.talk, "Ctrl+Space");
    }

    #[test]
    fn patch_keeps_what_it_does_not_name() {
        let base = Config::default();
        let patch: ConfigPatch = serde_json::from_value(serde_json::json!({ "mode": "guide" }))
            .unwrap();
        let config = apply_patch(&base, &patch);
        assert_eq!(config.mode, "guide");
        assert_eq!(config.provider.name, base.provider.name);
        assert_eq!(config.brain.port, base.brain.port);
        assert_eq!(config.drive_consent, base.drive_consent);
    }

    #[test]
    fn patch_sets_brain_python_timeout_and_consent() {
        let base = Config::default();
        let patch: ConfigPatch = serde_json::from_value(serde_json::json!({
            "brain": { "python": "C:\\brain\\python.exe" },
            "timeouts": { "brain_start_secs": 30 },
            "drive_consent": true,
        }))
        .unwrap();
        let config = apply_patch(&base, &patch);
        assert_eq!(config.brain.python.as_deref(), Some("C:\\brain\\python.exe"));
        assert_eq!(config.timeouts.brain_start_secs, 30);
        assert!(config.drive_consent);
    }

    // ── doctor checks ───────────────────────────────────────────────────────

    fn ok_facts() -> DoctorFacts {
        DoctorFacts {
            provider: "fake".into(),
            model: "demo".into(),
            python: Some(PathBuf::from("C:\\brain\\python.exe")),
            brain_listening: true,
            brain_auto_start: true,
            microphone: Ok("Realtek Audio".into()),
            capture: Ok("1920x1080".into()),
            key_state: "not-needed".into(),
            local_servers: Vec::new(),
            base_url: String::new(),
            custom_server: None,
        }
    }

    fn check<'a>(checks: &'a [DoctorCheck], id: &str) -> &'a DoctorCheck {
        checks
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("no check {id}"))
    }

    #[test]
    fn checks_cover_every_component_with_valid_statuses() {
        let checks = build_doctor_checks(&ok_facts());
        for id in ["python", "microphone", "capture", "provider", "brain"] {
            let c = check(&checks, id);
            assert!(
                ["ok", "warn", "error"].contains(&c.status.as_str()),
                "{}: {}",
                c.id,
                c.status
            );
            assert!(!c.title.is_empty());
            assert!(!c.detail.is_empty());
        }
        // Everything is healthy in ok_facts.
        for c in &checks {
            assert_eq!(c.status, "ok", "{}", c.id);
        }
    }

    #[test]
    fn a_missing_provider_key_is_an_error_with_a_fix() {
        let mut facts = ok_facts();
        facts.provider = "openai".into();
        facts.model = "gpt-5.2".into();
        facts.key_state = "missing".into();
        let checks = build_doctor_checks(&facts);
        let provider = check(&checks, "provider");
        assert_eq!(provider.status, "error");
        assert!(provider.fix.is_some(), "the report says what to do");
    }

    #[test]
    fn a_saved_key_and_a_running_ollama_are_ok() {
        let mut facts = ok_facts();
        facts.provider = "openai".into();
        facts.key_state = "saved".into();
        let checks = build_doctor_checks(&facts);
        assert_eq!(check(&checks, "provider").status, "ok");

        let mut facts = ok_facts();
        facts.provider = "ollama".into();
        facts.key_state = "not-needed".into();
        facts.local_servers = vec![("ollama".to_string(), "up (2 models)".to_string())];
        let checks = build_doctor_checks(&facts);
        let provider = check(&checks, "provider");
        assert_eq!(provider.status, "ok");
        assert!(provider.detail.contains("2 models"), "{}", provider.detail);
    }

    #[test]
    fn a_down_ollama_is_an_error() {
        let mut facts = ok_facts();
        facts.provider = "ollama".into();
        facts.key_state = "not-needed".into();
        facts.local_servers = vec![("ollama".to_string(), "down".to_string())];
        let checks = build_doctor_checks(&facts);
        let provider = check(&checks, "provider");
        assert_eq!(provider.status, "error");
        assert!(provider.fix.is_some());
    }

    #[test]
    fn a_missing_microphone_warns_but_text_still_works() {
        let mut facts = ok_facts();
        facts.microphone = Err("no default input device".into());
        let checks = build_doctor_checks(&facts);
        let mic = check(&checks, "microphone");
        assert_eq!(mic.status, "warn");
        assert!(mic.fix.is_some());
    }

    #[test]
    fn a_broken_screen_capture_is_an_error() {
        let mut facts = ok_facts();
        facts.capture = Err("WGC unsupported".into());
        let checks = build_doctor_checks(&facts);
        let cap = check(&checks, "capture");
        assert_eq!(cap.status, "error");
        assert!(cap.fix.is_some());
    }

    #[test]
    fn a_stopped_brain_warns_with_auto_start_and_fails_without_it() {
        let mut facts = ok_facts();
        facts.brain_listening = false;
        facts.brain_auto_start = true;
        let checks = build_doctor_checks(&facts);
        assert_eq!(check(&checks, "brain").status, "warn");
        facts.brain_auto_start = false;
        let checks = build_doctor_checks(&facts);
        let brain = check(&checks, "brain");
        assert_eq!(brain.status, "error");
        assert!(brain.fix.is_some());
    }

    #[test]
    fn the_report_serializes_to_the_ui_contract() {
        let report = DoctorReport {
            checks: vec![DoctorCheck {
                id: "microphone".into(),
                title: "Микрофон".into(),
                status: "ok".into(),
                detail: "Realtek".into(),
                fix: None,
            }],
            provider: "fake".into(),
            model: "demo".into(),
            brain_listening: false,
            brain_url: "ws://127.0.0.1:8765/v1/session".into(),
        };
        let value = serde_json::to_value(&report).unwrap();
        assert_eq!(value["checks"][0]["id"], "microphone");
        assert_eq!(value["checks"][0]["status"], "ok");
        assert!(value["checks"][0].get("fix").is_none(), "fix is omitted when None");
        assert_eq!(value["provider"], "fake");
        assert_eq!(value["brain_url"], "ws://127.0.0.1:8765/v1/session");
    }

    // ── custom provider (OpenAI-compatible) ─────────────────────────────────

    #[test]
    fn patch_sets_provider_base_url() {
        let base = Config::default();
        let patch: ConfigPatch = serde_json::from_value(serde_json::json!({
            "provider": {
                "name": "custom",
                "model": "llama-3.2",
                "base_url": "http://127.0.0.1:8080/v1",
            }
        }))
        .unwrap();
        let config = apply_patch(&base, &patch);
        assert_eq!(config.provider.name, "custom");
        assert_eq!(config.provider.model, "llama-3.2");
        assert_eq!(config.provider.base_url, "http://127.0.0.1:8080/v1");
    }

    #[test]
    fn custom_doctor_requires_a_base_url() {
        let mut facts = ok_facts();
        facts.provider = "custom".into();
        facts.model = "llama-3.2".into();
        facts.base_url = "".into();
        facts.custom_server = None;
        let checks = build_doctor_checks(&facts);
        let provider = check(&checks, "provider");
        assert_eq!(provider.status, "error", "no base_url: {}", provider.detail);
        assert!(provider.fix.is_some());
    }

    #[test]
    fn custom_doctor_rejects_a_malformed_base_url() {
        let mut facts = ok_facts();
        facts.provider = "custom".into();
        facts.base_url = "not-a-url".into();
        facts.custom_server = None;
        let checks = build_doctor_checks(&facts);
        assert_eq!(check(&checks, "provider").status, "error");
    }

    #[test]
    fn custom_doctor_ok_when_the_server_answers() {
        let mut facts = ok_facts();
        facts.provider = "custom".into();
        facts.base_url = "http://127.0.0.1:8080/v1".into();
        facts.custom_server = Some(Ok(3));
        let checks = build_doctor_checks(&facts);
        let provider = check(&checks, "provider");
        assert_eq!(provider.status, "ok", "{}", provider.detail);
        assert!(provider.detail.contains("3"), "{}", provider.detail);
    }

    #[test]
    fn custom_doctor_error_when_the_server_is_down() {
        let mut facts = ok_facts();
        facts.provider = "custom".into();
        facts.base_url = "http://127.0.0.1:8080/v1".into();
        facts.custom_server = Some(Err("connection refused".into()));
        let checks = build_doctor_checks(&facts);
        let provider = check(&checks, "provider");
        assert_eq!(provider.status, "error");
        assert!(provider.fix.is_some());
    }

    #[test]
    fn the_openai_compatible_alias_is_a_custom_provider() {
        // A config written with the upstream vendor name still gets the
        // custom doctor treatment.
        let mut facts = ok_facts();
        facts.provider = "openai-compatible".into();
        facts.base_url = "".into();
        facts.custom_server = None;
        let checks = build_doctor_checks(&facts);
        assert_eq!(check(&checks, "provider").status, "error");
    }

    // ── remote models (custom OpenAI-compatible /models) ───────────────────

    #[test]
    fn the_models_endpoint_joins_the_models_path() {
        // Trailing slashes collapse; surrounding whitespace is trimmed.
        assert_eq!(
            models_endpoint("http://127.0.0.1:8080/v1").unwrap(),
            "http://127.0.0.1:8080/v1/models"
        );
        assert_eq!(
            models_endpoint("http://127.0.0.1:8080/v1/").unwrap(),
            "http://127.0.0.1:8080/v1/models"
        );
        assert_eq!(
            models_endpoint("https://integrate.api.nvidia.com/v1///").unwrap(),
            "https://integrate.api.nvidia.com/v1/models"
        );
        assert_eq!(
            models_endpoint("  http://127.0.0.1:1234/v1  ").unwrap(),
            "http://127.0.0.1:1234/v1/models"
        );
    }

    #[test]
    fn the_models_endpoint_refuses_a_broken_base_url() {
        assert!(models_endpoint("").is_err(), "empty base_url");
        assert!(models_endpoint("   ").is_err(), "blank base_url");
        assert!(models_endpoint("not-a-url").is_err());
        assert!(models_endpoint("ftp://127.0.0.1:8080/v1").is_err());
    }

    #[test]
    fn metadata_marks_vision_when_the_provider_says_so() {
        // capabilities.vision (bool).
        let m = serde_json::json!({
            "id": "acme/hf-7b",
            "capabilities": { "vision": true },
        });
        assert!(metadata_says_vision(&m));
        // architecture.modality: OpenAI-style "text+image" strings.
        let m = serde_json::json!({
            "id": "acme/hf-7b",
            "architecture": { "modality": "text+image-to-text" },
        });
        assert!(metadata_says_vision(&m));
        // modalities: arrays (and comma strings) naming image input.
        let m = serde_json::json!({
            "id": "acme/hf-7b",
            "modalities": ["text", "image"],
        });
        assert!(metadata_says_vision(&m));
        let m = serde_json::json!({
            "id": "acme/hf-7b",
            "modalities": "text,image",
        });
        assert!(metadata_says_vision(&m));
        // Negative: metadata that never mentions image.
        let m = serde_json::json!({
            "id": "acme/hf-7b",
            "architecture": { "modality": "text" },
            "modalities": ["text"],
            "capabilities": { "vision": false },
        });
        assert!(!metadata_says_vision(&m));
        // No metadata at all.
        assert!(!metadata_says_vision(&serde_json::json!({ "id": "acme/hf-7b" })));
    }

    #[test]
    fn vision_is_recognized_by_the_model_name() {
        for name in [
            "qwen2-vl",
            "qwen2.5-vl-7b-instruct",
            "qwen3-vl-plus",
            "nemotron-3.5-super-vl",
            "llava-v1.6-mistral",
            "minicpm-v",
            "pixtral-large",
            "gemini-2.5-pro",
            "claude-3-5-sonnet",
            "claude-4-opus",
            "gpt-4o",
            "gpt-4o-mini",
            "gpt-4.1-mini",
            "gpt-5.2",
            "qwen3.5-32b",
            "meta-llama/Llama-3.2-11B-Vision",
            "Qwen2.5-VL-7B", // case-insensitive
        ] {
            assert!(looks_vision_by_name(name), "{name} should be vision");
        }
        for name in [
            "llama-3.1-8b-instruct",
            "deepseek-chat",
            "text-embedding-3-small",
            "whisper-1",
            "bge-m3",
            "mistral-7b-instruct",
        ] {
            assert!(!looks_vision_by_name(name), "{name} is not vision");
        }
    }

    #[test]
    fn parsing_reads_the_openai_data_array_and_sorts_vision_first() {
        // OpenAI-style {"data": [...]}; NVIDIA NIM answers the same shape.
        let body = serde_json::json!({
            "object": "list",
            "data": [
                { "id": "whisper-1", "object": "model", "owned_by": "openai" },
                { "id": "gpt-4o-mini", "object": "model", "owned_by": "openai" },
                { "id": "text-embedding-3-small", "object": "model", "owned_by": "openai" },
                { "id": "gpt-4o", "object": "model", "owned_by": "openai" },
            ],
        });
        let models = parse_remote_models(&body);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        // Vision models first (alphabetical), then the rest (alphabetical).
        assert_eq!(
            ids,
            ["gpt-4o", "gpt-4o-mini", "text-embedding-3-small", "whisper-1"]
        );
        let vision: Vec<bool> = models.iter().map(|m| m.supports_vision).collect();
        assert_eq!(vision, [true, true, false, false]);
    }

    #[test]
    fn parsing_also_reads_the_models_array_fallback() {
        // Some servers answer {"models": [...]} instead of {"data": [...]},
        // and ollama names the model `name`, not `id`.
        let body = serde_json::json!({
            "models": [
                { "name": "llama3.1:8b" },
                { "name": "qwen2.5-vl:7b" },
            ],
        });
        let models = parse_remote_models(&body);
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["qwen2.5-vl:7b", "llama3.1:8b"]);
        assert!(models[0].supports_vision);
        assert!(!models[1].supports_vision);
    }

    #[test]
    fn parsing_skips_idless_and_duplicate_entries() {
        let body = serde_json::json!({
            "data": [
                { "id": "gpt-4o" },
                { "id": "gpt-4o" },
                { "object": "model" },
                { "id": "  " },
            ],
        });
        let models = parse_remote_models(&body);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-4o");
        assert!(models[0].supports_vision);
    }

    #[test]
    fn parsing_an_empty_or_broken_body_yields_no_models() {
        assert!(parse_remote_models(&serde_json::json!({})).is_empty());
        assert!(
            parse_remote_models(&serde_json::json!({ "data": "not-an-array" })).is_empty()
        );
        assert!(parse_remote_models(&serde_json::json!(null)).is_empty());
    }

    #[test]
    fn a_remote_model_serializes_to_the_ui_contract() {
        let value = serde_json::to_value(RemoteModelInfo {
            id: "gpt-4o".into(),
            supports_vision: true,
        })
        .unwrap();
        assert_eq!(value["id"], "gpt-4o");
        assert_eq!(value["supportsVision"], true);
    }

    // ── thinking off + request timeout (the Settings window's knobs) ───────

    #[test]
    fn patch_sets_disable_thinking_and_request_timeout() {
        // Explicit base values, independent of the defaults: the patch must
        // flip both whether they default on or off.
        let mut base = Config::default();
        base.provider.disable_thinking = true;
        base.timeouts.request_timeout_s = 300;
        let patch: ConfigPatch = serde_json::from_value(serde_json::json!({
            "provider": { "disable_thinking": false },
            "timeouts": { "request_timeout_s": 0 },
        }))
        .unwrap();
        let config = apply_patch(&base, &patch);
        assert!(!config.provider.disable_thinking);
        assert_eq!(config.timeouts.request_timeout_s, 0);
    }

    // ── confirmations in session.create (the Settings window's checkbox) ────

    #[test]
    fn session_create_carries_the_confirmations_setting() {
        let mut config = Config::default();
        let create = build_session_create(&Mode::DryRun, &config, None);
        assert_eq!(create.confirmations, Some(true), "the default asks");
        config.safety.confirmations = false;
        let create = build_session_create(&Mode::DryRun, &config, None);
        assert_eq!(
            create.confirmations,
            Some(false),
            "the routine-task opt-out rides the session"
        );
    }

    #[test]
    fn patch_sets_safety_confirmations() {
        let mut base = Config::default();
        base.safety.confirmations = true; // explicit: the patch must flip it
        let patch: ConfigPatch = serde_json::from_value(serde_json::json!({
            "safety": { "confirmations": false },
        }))
        .unwrap();
        let config = apply_patch(&base, &patch);
        assert!(!config.safety.confirmations);
        // A patch that does not name safety leaves it alone.
        let patch: ConfigPatch =
            serde_json::from_value(serde_json::json!({ "mode": "guide" })).unwrap();
        let config = apply_patch(&base, &patch);
        assert!(config.safety.confirmations);
    }
}
