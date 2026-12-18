//! WebSocket session with the brain: session.create → event loop →
//! screen capture pipeline (Sprint 1.1) → command execution (Sprint 1.2).
//!
//! Reference implementations:
//! - macOS: `app/Sources/FreefallClient/BrainConnection.swift` (one WebSocket
//!   to /v1/session; text frames JSON envelopes, binary frames media;
//!   maximumMessageSize 16 MiB; callbacks on the main queue).
//! - Rust CLI: `clients/core/src/session.rs` + `transport.rs`.
//!
//! The socket is split into a receive task (brain → client events) and a
//! send task (client → brain messages), so the capture pipeline can stream
//! frames and the event router can execute command batches while the UI
//! reads events.
//!
//! Sprint 4 adds the owner handshake (session.created `owner_proof` checked
//! before anything the brain sends is acted on), drive mode (real mouse and
//! keyboard through `drive.rs`), and the user-input hooks (`hooks.rs`: Esc×2
//! stops everything, a takeover NACKs the run).
//!
//! TODO: typed handling of confirm.request in the UI (sprint 2 pill).

use crate::brain::BrainSupervisor;
use crate::drive::{plan_line, DriveBackend, Mapping};
use crate::executor::{
    check_enabled, check_mode, element_action, is_resting_label, parse, plan_background,
    resolve_element, BackgroundStep, CommandQueue, Executor, Line, Mode, TableStore,
};
use crate::history::HistoryTracker;
use crate::hooks::{Decision, InputArbiter, UserEvent};
use crate::protocol::{
    AxElement, AxQuery, CommandResult, Commands, Envelope, InputNack, LabelUpdated, MediaHeader,
    SessionCreate, SessionCreated, TaskUpdated, WireCommand,
};
use crate::winlist::TargetBinding;
use futures_util::{SinkExt, StreamExt};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tauri::{AppHandle, Emitter};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The bound target app for a session: its instance and the name reported
/// as `client.state.frontmost_app` when it is frontmost (another app's name
/// never leaves the client).
#[derive(Debug, Clone)]
pub struct RouterTarget {
    pub binding: TargetBinding,
    pub name: String,
}

/// Cloneable handle for sending envelopes to a live session (the send task
/// writes them onto the socket).
#[derive(Clone)]
pub struct SessionHandle {
    out: mpsc::UnboundedSender<Message>,
}

impl SessionHandle {
    /// Queue one raw message for the socket.
    pub fn send_message(&self, message: Message) -> Result<(), String> {
        self.out
            .send(message)
            .map_err(|_| "session closed".to_string())
    }

    /// Serialize and queue one envelope (client → brain).
    pub fn send_envelope(&self, envelope: &Envelope) -> Result<(), String> {
        let text = serde_json::to_string(envelope).map_err(|e| e.to_string())?;
        self.send_message(Message::Text(text.into()))
    }

    /// Ask the socket to close: the router's next event ends, it drops the
    /// session (stopping the capture pipeline and the input monitor).
    pub fn close(&self) {
        let _ = self.send_message(Message::Close(None));
    }
}

/// The live session plus the mode it was created with. The brain plans
/// against `session.create`'s mode, so a mode change needs a new session:
/// the state remembers which mode a handle belongs to.
#[derive(Clone)]
pub struct LiveSession {
    pub handle: SessionHandle,
    pub mode: Mode,
}

/// A live session: events from the brain, a send handle, and the screen
/// capture pipeline.
pub struct Session {
    handle: SessionHandle,
    /// brain → client envelopes (text frames).
    events: mpsc::UnboundedReceiver<Envelope>,
    capture: Mutex<Option<CaptureTask>>,
}

/// The running capture pipeline: the shutdown flag and the thread handle.
pub struct CaptureTask {
    shutdown: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CaptureTask {
    fn drop(&mut self) {
        // The thread checks the flag on its next tick; never block the drop.
        // Dropping the JoinHandle detaches the thread (std has no detach()).
        self.shutdown.store(true, Ordering::Relaxed);
        self.join = None;
    }
}

impl Session {
    /// Connect and send session.create — the first frame of every session
    /// (the server gives it a 10 s timeout, then closes with
    /// 1008 "invalid session.create or missing consent"). Splits the socket:
    /// the receive task feeds `events`, the send task drains `out`.
    pub async fn connect(url: &str, create: &SessionCreate) -> Result<Session, String> {
        let (ws, _response) = connect_async(url)
            .await
            .map_err(|e| format!("ws connect {url}: {e}"))?;
        let (mut sink, mut stream) = ws.split();

        let envelope = Envelope {
            kind: "session.create".to_string(),
            id: None,
            session: None,
            ts: None,
            data: serde_json::to_value(create).map_err(|e| e.to_string())?,
        };
        let text = serde_json::to_string(&envelope).map_err(|e| e.to_string())?;
        sink.send(Message::Text(text.into()))
            .await
            .map_err(|e| format!("session.create send: {e}"))?;

        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();

        // Receive task: text frames → events; binary frames are brain media
        // (kind=3 voice_out): TODO(sprint-3) audio playback.
        tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                match msg {
                    Ok(Message::Text(text)) => {
                        if let Ok(envelope) = serde_json::from_str::<Envelope>(text.as_str()) {
                            let _ = events_tx.send(envelope);
                        } else {
                            log::warn!("dropping a frame that is not a valid envelope");
                        }
                    }
                    Ok(Message::Binary(bytes)) => {
                        let raw: Vec<u8> = bytes.into();
                        match MediaHeader::parse(&raw) {
                            Some(header) => {
                                log::debug!("brain media: kind={} seq={}", header.kind, header.seq);
                            }
                            None => {
                                log::warn!("dropping a binary frame shorter than the 13-byte header")
                            }
                        }
                    }
                    Ok(Message::Close(frame)) => {
                        log::info!("ws closed: {frame:?}");
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        log::warn!("ws error: {err}");
                        break;
                    }
                }
            }
        });

        // Send task: drains `out` onto the socket; ends when the channel or
        // the socket dies.
        tokio::spawn(async move {
            while let Some(message) = out_rx.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
        });

        Ok(Session {
            handle: SessionHandle { out: out_tx },
            events: events_rx,
            capture: Mutex::new(None),
        })
    }

    /// A cloneable send handle for this session.
    pub fn handle(&self) -> SessionHandle {
        self.handle.clone()
    }

    /// The next event from the brain (None when the session closed).
    pub async fn next_event(&mut self) -> Option<Envelope> {
        self.events.recv().await
    }

    /// Send one envelope (client → brain).
    pub fn send_envelope(&self, envelope: &Envelope) -> Result<(), String> {
        self.handle.send_envelope(envelope)
    }

    /// Start the screen capture pipeline: a dedicated std::thread (WGC/D3D11
    /// objects are not Send; upstream runs capture on its own thread too)
    /// ticks the capturer; every frame that passes the FrameGate flows onto
    /// the socket as `media.frame.meta` text followed by the binary kind=1
    /// frame, and its `(seq, width, height, region?)` is notified on `frames`
    /// (the router binds element tables to that frame). `private` binds the
    /// capture to one app instance (only its windows, composited on black,
    /// fail-closed). Calling this twice is a no-op. Must be called from a
    /// Tokio runtime context.
    pub async fn start_capture(
        &self,
        interval: std::time::Duration,
        frames: mpsc::UnboundedSender<(u32, u32, u32, Option<[f64; 4]>)>,
        private: Option<TargetBinding>,
    ) -> Result<(), String> {
        let mut guard = self.capture.lock().map_err(|e| e.to_string())?;
        if guard.is_some() {
            return Ok(());
        }
        #[cfg(target_os = "windows")]
        {
            use crate::capture::SentFrame;

            let (frame_tx, mut frame_rx) = mpsc::unbounded_channel::<SentFrame>();
            let handle = self.handle.clone();
            // Forwarding task: meta text first, then the binary frame, then
            // the frame notification for the router.
            tokio::spawn(async move {
                while let Some(frame) = frame_rx.recv().await {
                    let meta_text = match serde_json::to_string(&frame.meta) {
                        Ok(text) => text,
                        Err(e) => {
                            log::warn!("meta serialize: {e}");
                            continue;
                        }
                    };
                    if handle.send_message(Message::Text(meta_text.into())).is_err() {
                        break;
                    }
                    if handle.send_message(Message::Binary(frame.binary.into())).is_err() {
                        break;
                    }
                    let (seq, w, h) = (
                        frame.meta.data["seq"].as_u64().unwrap_or(0) as u32,
                        frame.meta.data["width"].as_u64().unwrap_or(0) as u32,
                        frame.meta.data["height"].as_u64().unwrap_or(0) as u32,
                    );
                    // Private mode: the global rect the frame shows.
                    let region: Option<[f64; 4]> = frame
                        .meta
                        .data
                        .get("region")
                        .and_then(|r| serde_json::from_value::<[f64; 4]>(r.clone()).ok());
                    let _ = frames.send((seq, w, h, region));
                }
            });

            let shutdown = Arc::new(AtomicBool::new(false));
            let task_shutdown = shutdown.clone();
            let join = std::thread::Builder::new()
                .name("freefall-capture".to_string())
                .spawn(move || {
                    if let Err(e) =
                        crate::capture::run_capture_thread(frame_tx, interval, task_shutdown, private)
                    {
                        log::warn!("capture thread stopped: {e}");
                    }
                })
                .map_err(|e| format!("spawn capture thread: {e}"))?;
            *guard = Some(CaptureTask {
                shutdown,
                join: Some(join),
            });
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (interval, frames, private);
            return Err("screen capture is Windows-only for now (sprint 1.1)".to_string());
        }
        Ok(())
    }

    /// Stop the capture pipeline (the thread ends on its next tick).
    pub fn stop_capture(&self) {
        let mut guard = self.capture.lock().expect("capture state poisoned");
        *guard = None; // Drop stops the thread
    }
}

// ── owner handshake (Sprint 4, spec 3.3) ────────────────────────────────────

/// What a `session.created` `owner_proof` means for this client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerCheck {
    /// The brain proved it is the one this app started: act on it.
    Verified,
    /// The proof is missing or wrong: another program answered on the
    /// brain's port. Block everything and mark the session unverified
    /// ("brain not verified" before the first frame).
    Mismatch,
    /// This launch started no brain (no owner token): there is nothing to
    /// prove against. Serve the session but keep it marked unverified.
    UnverifiedExternal,
}

/// Decide what a `session.created` `owner_proof` means. `expected` is
/// hex HMAC-SHA256(token, "freefall owner brain\n" + nonce) for the nonce
/// this client sent in `session.create` — present only when this client
/// started the brain. Comparison is constant-time ([`crate::brain::proofs_match`]).
pub fn owner_check(expected: Option<&str>, presented: Option<&str>) -> OwnerCheck {
    match (expected, presented) {
        (Some(expected), Some(presented)) => {
            if crate::brain::proofs_match(presented, expected) {
                OwnerCheck::Verified
            } else {
                OwnerCheck::Mismatch
            }
        }
        // A brain this client started with a token must answer with a proof.
        (Some(_), None) => OwnerCheck::Mismatch,
        // This launch started no brain: nothing to prove against.
        (None, _) => OwnerCheck::UnverifiedExternal,
    }
}

/// Execute a batch in Background mode: element lines act through UIA
/// patterns (never the pointer), no-input lines ack as noop, everything
/// else is refused honestly (raw coordinate input needs the message-posting
/// backend, which this client does not have yet).
async fn run_background(
    cmds: &[WireCommand],
    store: &TableStore,
    target: Option<&RouterTarget>,
    last_frame: Option<(u32, u32, u32, Option<[f64; 4]>)>,
    now: f64,
) -> Vec<CommandResult> {
    let mut results = Vec::with_capacity(cmds.len());
    for cmd in cmds {
        let step = match plan_background(cmd, store, target.is_some()) {
            Ok(step) => step,
            Err(e) => {
                log::warn!("plan_background: {e}");
                continue;
            }
        };
        match step {
            BackgroundStep::Noop(via) => results.push(CommandResult {
                cmd_id: cmd.cmd_id.clone(),
                ok: true,
                at: now,
                error: None,
                observed: Some(serde_json::json!({ "via": via })),
            }),
            BackgroundStep::Refuse(reason) => results.push(CommandResult {
                cmd_id: cmd.cmd_id.clone(),
                ok: false,
                at: now,
                error: Some(reason),
                observed: None,
            }),
            BackgroundStep::Act { element, action } => {
                // The frame the element rects were read into (upstream:
                // frames.back()): without it the rects mean nothing.
                let Some((_, w, h, region)) = last_frame else {
                    results.push(CommandResult {
                        cmd_id: cmd.cmd_id.clone(),
                        ok: false,
                        at: now,
                        error: Some("no_frame_mapping".to_string()),
                        observed: None,
                    });
                    continue;
                };
                let frame = [w, h];
                let region = region.unwrap_or_else(crate::winlist::win32::primary_bounds);
                let binding = match target {
                    Some(t) => t.binding,
                    None => {
                        results.push(CommandResult {
                            cmd_id: cmd.cmd_id.clone(),
                            ok: false,
                            at: now,
                            error: Some("no_target_app".to_string()),
                            observed: None,
                        });
                        continue;
                    }
                };
                let read_back = serde_json::json!({
                    "role": element.role,
                    "title": element.title,
                    "label": element.label,
                });
                // UIA on the blocking pool: a stable thread with its own
                // COM apartment. The pointer never moves.
                let outcome = tauri::async_runtime::spawn_blocking(move || {
                    let _com = crate::winapi::ComGuard::new()?;
                    crate::uia::win32::act_element(binding, &element, action, region, frame)
                })
                .await;
                results.push(match outcome {
                    Ok(Ok(via)) => CommandResult {
                        cmd_id: cmd.cmd_id.clone(),
                        ok: true,
                        at: now,
                        error: None,
                        observed: Some(serde_json::json!({ "via": via, "element": read_back })),
                    },
                    Ok(Err(e)) => CommandResult {
                        cmd_id: cmd.cmd_id.clone(),
                        ok: false,
                        at: now,
                        error: Some(e),
                        observed: None,
                    },
                    Err(e) => CommandResult {
                        cmd_id: cmd.cmd_id.clone(),
                        ok: false,
                        at: now,
                        error: Some(e.to_string()),
                        observed: None,
                    },
                });
            }
        }
    }
    results
}

/// Overlay click markers: a point for coordinate commands, a rect for
/// element commands (from the stored table). Only for commands that acted.
fn emit_overlay_clicks(app: &AppHandle, cmds: &[WireCommand], results: &[CommandResult], store: &TableStore) {
    for cmd in cmds {
        let acted = results
            .iter()
            .find(|r| r.cmd_id == cmd.cmd_id)
            .map(|r| r.ok)
            .unwrap_or(false);
        if !acted {
            continue;
        }
        if let Some(t) = &cmd.target {
            let _ = app.emit(
                "agent:click",
                serde_json::json!({ "cmd_id": cmd.cmd_id, "x": t.x, "y": t.y, "w": null, "h": null }),
            );
        }
        if let Some(r) = &cmd.element {
            if let Ok(el) = resolve_element(store, cmd, r.n) {
                let _ = app.emit(
                    "agent:click",
                    serde_json::json!({
                        "cmd_id": cmd.cmd_id,
                        "x": el.x, "y": el.y, "w": el.w, "h": el.h,
                    }),
                );
            }
        }
    }
}

/// Everything the router needs beyond the socket (Sprint 4): the owner
/// handshake (the expected brain proof, or None when this launch started no
/// brain), the input monitor (Esc×2 / takeover), and the drive consent flag.
pub struct RouterContext {
    /// hex HMAC-SHA256(token, "freefall owner brain\n" + nonce) for the
    /// nonce this client sent — present only when it started the brain.
    pub expected_brain_proof: Option<String>,
    /// Marked verified once the brain's proof matches (spec 3.3).
    pub brain: Arc<BrainSupervisor>,
    /// The low-level input monitor, kept alive by the router (dropping it
    /// takes the hooks off). None when the hooks could not be installed.
    pub monitor: Option<crate::hooks::Monitor>,
    /// The monitor's event stream.
    pub user_events: Option<mpsc::UnboundedReceiver<UserEvent>>,
    /// Drive consent from the config (spec 3.7: drive needs consent).
    pub drive_consent: bool,
    /// The Stop button's request (UI fallback for Esc×2): the router lets go
    /// of held input and drops the queue. The command itself sends the nack.
    pub ui_stop: Arc<AtomicBool>,
    /// The task history (sprint 4): the router files finished tasks into it
    /// (task.updated active → begin, computer.commands → note_commands,
    /// done/stopped → finish) and closes an unfinished task when the session
    /// ends.
    pub history: Arc<HistoryTracker>,
}

/// How many frames the drive commands can map against. The model grounds a
/// turn on the newest frame and answers tens of seconds later; at the capture
/// rate (4 frames/s) a thinking window holds hundreds of frames, and the ring
/// must still carry the grounded one when the command lands. Upstream keeps 16
/// and sends a frame every tick; this client gates on change, so the ring is
/// sized for the whole planning latency (~8.5 min of continuous change) —
/// dropping the grounded frame early is what made the first `click` of a live
/// session fail with `no_frame_mapping`.
const FRAME_HISTORY: usize = 2048;

/// The newest frames with their screen mapping, oldest first.
pub(crate) struct FrameRing {
    entries: VecDeque<(u32, Mapping)>,
}

impl FrameRing {
    pub(crate) fn new() -> Self {
        Self {
            entries: VecDeque::new(),
        }
    }

    pub(crate) fn push(&mut self, seq: u32, mapping: Mapping) {
        self.entries.push_back((seq, mapping));
        while self.entries.len() > FRAME_HISTORY {
            self.entries.pop_front();
        }
    }

    pub(crate) fn get(&self, seq: u32) -> Option<Mapping> {
        self.entries
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, m)| *m)
    }
}

/// The frame a command was grounded on, or why it cannot be mapped.
pub(crate) fn resolve_frame_mapping(
    seq: Option<u32>,
    ring: &FrameRing,
) -> Result<Mapping, &'static str> {
    let Some(seq) = seq else {
        return Err("no_frame_mapping");
    };
    ring.get(seq).ok_or("no_frame_mapping")
}

/// The geometry estimate before the first frame: the primary monitor. The
/// element paths act in the frame the UIA tables were read into; until the
/// first real capture (~250 ms) this stands in, so `last_frame` is never None.
fn initial_frame() -> Option<(u32, u32, u32, Option<[f64; 4]>)> {
    let b = crate::winlist::win32::primary_bounds();
    Some((0, b[2].max(0.0) as u32, b[3].max(0.0) as u32, None))
}

/// Route brain events until the session closes (Sprint 1.2 + 2.1 + 2.2 + 4):
///
/// - `computer.commands` → pending queue → dry-run executor, Background UIA
///   act, or Drive SendInput → `computer.command.results` back to the brain,
///   planned steps + results + overlay click markers to the UI;
/// - `computer.label.updated` with a resting label (`Listening`/`Paused`) →
///   drop the pending queue (protocol: a client drops its pending commands
///   and releases held input on it);
/// - `computer.safety.started`/`finished` → the overlay's aiming indicator;
/// - `ax.query` → the element table of the bound target (or the frontmost
///   app without one) → `ax.result`;
/// - every captured frame of a bound target → an `ax.elements` table
///   (throttled to one per second, `unchanged` when identical) bound to that
///   frame's `seq`, plus `client.state` with `frontmost_app` (the target's
///   name only when it is frontmost) and the pointer;
/// - `task.updated`, `say`, `error`, `confirm.request`, `session.created` →
///   straight to the UI;
/// - the user's input (Sprint 4): Esc twice stops everything and NACKs the
///   queue with scope `escape`; other user input while the agent works NACKs
///   it with scope `user-input`. Both let go of held keys/buttons first.
///
/// Owner handshake (spec 3.3): when this client started the brain, nothing
/// but `session.created` is acted on until the brain's `owner_proof` matches
/// — a wrong or missing proof closes the session ("brain not verified").
///
/// The router owns the Session: when the session closes it drops, which
/// stops the capture pipeline through `CaptureTask::drop`.
#[allow(clippy::too_many_arguments)]
pub fn spawn_event_router(
    app: AppHandle,
    mut session: Session,
    mode: Mode,
    target: Option<RouterTarget>,
    mut frames: mpsc::UnboundedReceiver<(u32, u32, u32, Option<[f64; 4]>)>,
    ctx: RouterContext,
) {
    let RouterContext {
        expected_brain_proof,
        brain,
        monitor,
        user_events,
        drive_consent,
        ui_stop,
        history,
    } = ctx;
    let executor = Executor;
    let mut queue = CommandQueue::new();
    let clock = Instant::now();
    // The element paths act in the frame the UIA tables were read into: the
    // primary monitor stands in until the first real capture (~250 ms), so
    // `last_frame` is never None.
    let mut last_frame: Option<(u32, u32, u32, Option<[f64; 4]>)> = initial_frame();
    let mut last_table_built: Option<std::time::Instant> = None;
    let mut table_serial: u32 = 0;
    let mut table_store = TableStore::new();
    // The last table sent, for the unchanged flag (upstream send_table).
    let mut last_table: Option<(Vec<AxElement>, [u32; 2], String)> = None;
    // The capture pipeline ended (fail-closed private mode, or the session
    // closed): keep routing events, stop frame tracking.
    let mut frames_active = true;
    // Sprint 4: the input arbiter (Esc×2 / takeover), the recent frame
    // mappings drive commands plan against, and the SendInput backend.
    let mut arbiter = InputArbiter::new();
    let mut user_events = user_events;
    let mut frames_ring = FrameRing::new();
    let mut drive = if mode == Mode::Drive {
        Some(DriveBackend::new())
    } else {
        None
    };
    // Owner gate: an external brain (no token of ours) is served at once
    // (macOS mayTalk); a brain this client started must prove itself first.
    let mut gate_open = expected_brain_proof.is_none();
    let mut owner_done = false;
    // Keep the monitor alive for the whole session (dropping it unhooks).
    let _monitor = monitor;
    tokio::spawn(async move {
        loop {
            // The user's emergency stop (Esc×2) and takeover: drain the
            // input monitor, let go of held input, NACK the queue. Takeover
            // applies while the agent works (dry-run and drive); Esc×2 in
            // every mode (the arbiter handles both).
            let busy = matches!(mode, Mode::DryRun | Mode::Drive)
                && (!queue.is_empty()
                    || drive.as_ref().is_some_and(|d| !d.held().is_empty()));
            if let Some(decision) = drain_user_decision(&mut arbiter, &mut user_events, busy) {
                handle_user_decision(&app, &session, decision, &mut queue, &mut drive, clock).await;
            }

            // The Stop button (UI fallback for Esc×2): let go of held input
            // and drop the queue. The command already sent the nack, so no
            // second one here.
            if ui_stop.swap(false, Ordering::Relaxed) {
                let released = release_held(&mut drive).await;
                let dropped = queue.drain();
                log::info!(
                    "Stop button: released {released:?}, dropped {} command(s)",
                    dropped.len()
                );
            }

            // Drive mode: process the pending queue incrementally (wait
            // gates, a user check before every command, SendInput per line).
            if mode == Mode::Drive && !queue.is_empty() {
                run_drive_queue(
                    &app,
                    &session,
                    target.as_ref(),
                    drive_consent,
                    &mut queue,
                    &mut drive,
                    &mut arbiter,
                    &mut user_events,
                    &frames_ring,
                    &table_store,
                    last_frame,
                    clock,
                )
                .await;
            }

            tokio::select! {
                event = session.next_event() => {
                    let Some(event) = event else { break };
                    // Owner gate: before the brain is verified only
                    // session.created counts (no command, AX query or
                    // confirmation from it runs).
                    if !gate_open && event.kind != "session.created" {
                        log::warn!("dropping {} before the brain is verified", event.kind);
                        continue;
                    }
                    match event.kind.as_str() {
                        "computer.commands" => {
                            let batch: Commands = match serde_json::from_value(event.data) {
                                Ok(batch) => batch,
                                Err(e) => {
                                    log::warn!("computer.commands: {e}");
                                    continue;
                                }
                            };
                            // History (sprint 4): the batch's lines are the
                            // task's steps.
                            let step_count = batch.cmds.len() as u32;
                            queue.push_batch(batch.cmds);
                            history.note_commands(step_count);
                            if mode == Mode::Drive {
                                // Drive: the queue is processed
                                // incrementally at the top of the loop (wait
                                // gates, a user check before every command,
                                // SendInput per line).
                                continue;
                            }
                            let cmds = queue.drain();
                            let now = clock.elapsed().as_secs_f64();
                            let results = if mode == Mode::Background {
                                run_background(&cmds, &table_store, target.as_ref(), last_frame, now)
                                    .await
                            } else {
                                // dry-run and guide: plan, post nothing.
                                executor.execute_batch(&cmds, mode, now, false, false)
                            };
                            let payload = serde_json::json!({ "results": results });
                            if session.handle().send_envelope(&Envelope::client(
                                "computer.command.results",
                                payload,
                            )).is_err()
                            {
                                log::info!("results send failed: session closed");
                                break;
                            }
                            // UI: the planned steps, their results, and the
                            // overlay click markers.
                            let _ = app.emit("agent:planned", &cmds);
                            let _ = app.emit("agent:results", &results);
                            emit_overlay_clicks(&app, &cmds, &results, &table_store);
                        }
                        "computer.label.updated" => {
                            let label: LabelUpdated = match serde_json::from_value(event.data) {
                                Ok(label) => label,
                                Err(e) => {
                                    log::warn!("computer.label.updated: {e}");
                                    continue;
                                }
                            };
                            if is_resting_label(&label.label) {
                                let dropped = queue.clear();
                                if dropped > 0 {
                                    log::info!(
                                        "resting label {}: dropped {dropped} pending commands",
                                        label.label
                                    );
                                }
                            }
                            let _ = app.emit("agent:label", &label);
                        }
                        "computer.safety.started" | "computer.safety.finished" => {
                            // The overlay flies to the target while the gate
                            // decides; a withdrawn line takes it back.
                            let phase = if event.kind == "computer.safety.started" {
                                "started"
                            } else {
                                "finished"
                            };
                            let mut payload = event.data;
                            if let Some(obj) = payload.as_object_mut() {
                                obj.insert("phase".to_string(), serde_json::json!(phase));
                            }
                            let _ = app.emit("agent:safety", payload);
                        }
                        "ax.query" => {
                            let query: AxQuery = match serde_json::from_value(event.data) {
                                Ok(query) => query,
                                Err(e) => {
                                    log::warn!("ax.query: {e}");
                                    continue;
                                }
                            };
                            // The bound target's elements, or the frontmost
                            // app's without a target (protocol 3.13). UIA
                            // reads on the blocking pool: a stable thread
                            // with its own COM apartment.
                            let bound = target.as_ref().map(|t| t.binding);
                            let app_name = target.as_ref().map(|t| t.name.clone());
                            let frame_dims = last_frame.map(|(_, w, h, _)| [w, h]);
                            let collected = tauri::async_runtime::spawn_blocking(move || {
                                let _com = crate::winapi::ComGuard::new()?;
                                crate::uia::win32::collect_for_query(bound, frame_dims)
                            })
                            .await;
                            match collected {
                                Ok(Ok((elements, frame))) => {
                                    let env = crate::uia::ax_result_envelope(
                                        &query.query_id,
                                        app_name.as_deref(),
                                        &elements,
                                        frame,
                                    );
                                    if session.handle().send_envelope(&env).is_err() {
                                        log::info!("ax.result send failed: session closed");
                                        break;
                                    }
                                }
                                Ok(Err(e)) => log::warn!("ax.query {}: {e}", query.query_id),
                                Err(e) => log::warn!("ax.query task: {e}"),
                            }
                        }
                        "task.updated" => {
                            // History (sprint 4): active begins the record,
                            // done/stopped files it. An unparseable update
                            // still reaches the UI.
                            if let Ok(updated) =
                                serde_json::from_value::<TaskUpdated>(event.data.clone())
                            {
                                match updated.state.as_str() {
                                    "active" => history.begin(
                                        &updated.title,
                                        mode.as_str(),
                                        target.as_ref().map(|t| t.name.as_str()),
                                    ),
                                    "done" | "stopped" => history.finish(&updated.state),
                                    _ => {}
                                }
                            }
                            let _ = app.emit("agent:task", event.data);
                        }
                        "say" => {
                            let _ = app.emit("agent:say", event.data);
                        }
                        "error" => {
                            let _ = app.emit("agent:error", &event.data);
                            // speech_fallback: the brain could not transcribe
                            // (no STT provider configured). Show the user a
                            // plain hint instead of a bare error (spec 3.11.5;
                            // on-device transcription is a later sprint).
                            if event
                                .data
                                .get("speech_fallback")
                                .and_then(|v| v.as_bool())
                                    == Some(true)
                            {
                                let message = event
                                    .data
                                    .get("message")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let _ = app.emit(
                                    "agent:speech_fallback",
                                    serde_json::json!({
                                        "code": event.data.get("code").and_then(|v| v.as_str()).unwrap_or("audio"),
                                        "message": message,
                                        "hint": format!(
                                            "Голос недоступен: {message} У brain не настроен STT-провайдер — \
                                            настройте его в Settings или напишите запрос текстом."
                                        ),
                                    }),
                                );
                            }
                        }
                        "confirm.request" => {
                            // The UI pill (confirm-pill) shows the countdown
                            // and answers confirm.reply (auto-deny on timeout).
                            let _ = app.emit("agent:confirm", event.data);
                        }
                        "session.created" => {
                            if owner_done {
                                continue; // one per session (macOS ClientSession.created)
                            }
                            let created: SessionCreated =
                                match serde_json::from_value(event.data.clone()) {
                                    Ok(created) => created,
                                    Err(e) => {
                                        log::warn!("session.created: {e}");
                                        continue;
                                    }
                                };
                            match owner_check(
                                expected_brain_proof.as_deref(),
                                created.owner_proof.as_deref(),
                            ) {
                                OwnerCheck::Verified => {
                                    // The brain proved it is the one this app
                                    // started: act on it from now on.
                                    owner_done = true;
                                    gate_open = true;
                                    brain.set_verified(true);
                                    log::info!("brain owner handshake verified");
                                    let _ = app.emit("agent:state", &event.data);
                                }
                                OwnerCheck::Mismatch => {
                                    // Another program answered on the brain's
                                    // port: nothing was sent to it, close.
                                    log::error!("brain not verified: owner proof mismatch");
                                    let _ = app.emit(
                                        "agent:error",
                                        serde_json::json!({
                                            "code": "owner_unverified",
                                            "message": "Another program answered on the brain's port and could not prove it is the brain Freefall started; nothing was sent to it.",
                                        }),
                                    );
                                    break;
                                }
                                OwnerCheck::UnverifiedExternal => {
                                    // This launch started no brain: serve it,
                                    // marked unverified (spec 3.3.5).
                                    owner_done = true;
                                    gate_open = true;
                                    let _ = app.emit("agent:state", &event.data);
                                }
                            }
                        }
                        other => {
                            log::debug!("event {other} passed through to the UI");
                            let _ = app.emit("agent:event", &event);
                        }
                    }
                }
                notified = frames.recv(), if frames_active => {
                    let Some((seq, w, h, region)) = notified else {
                        // The capture pipeline ended (fail-closed private
                        // mode, or the session closed): keep routing events.
                        frames_active = false;
                        log::warn!("capture pipeline ended");
                        continue;
                    };
                    last_frame = Some((seq, w, h, region));
                    // Sprint 4: record the frame mapping drive commands plan
                    // against (a small ring — the brain plans against a
                    // recent frame, and a command may arrive a tick later).
                    let mapping = Mapping {
                        region: region.unwrap_or_else(crate::winlist::win32::primary_bounds),
                        frame: [w, h],
                    };
                    frames_ring.push(seq, mapping);
                    // Drive mode without a bound target: still report what
                    // the agent holds (client.state.held), throttled to one
                    // per second like the element table below.
                    if mode == Mode::Drive && target.is_none() {
                        if last_table_built
                            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(1))
                        {
                            last_table_built = Some(std::time::Instant::now());
                            let (cx, cy) = crate::winlist::win32::cursor_pos();
                            let held = drive.as_ref().map(|d| d.held()).unwrap_or_default();
                            let state = serde_json::json!({
                                "held": held,
                                "frontmost_app": serde_json::Value::Null,
                                "pointer": { "x": cx, "y": cy },
                            });
                            let _ = session.handle().send_envelope(&Envelope::client(
                                "client.state",
                                state,
                            ));
                        }
                        continue;
                    }
                    // A bound target: a fresh element table for the frame,
                    // throttled to one per second.
                    let Some(router_target) = &target else { continue };
                    if last_table_built
                        .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(1))
                    {
                        continue;
                    }
                    last_table_built = Some(std::time::Instant::now());
                    let (binding, name) = (router_target.binding, router_target.name.clone());
                    let frame = [w, h];
                    // Private frames carry their region; full screen uses the
                    // primary monitor (what the capture sends).
                    let region = region.unwrap_or_else(crate::winlist::win32::primary_bounds);
                    let collected = tauri::async_runtime::spawn_blocking(move || {
                        let _com = crate::winapi::ComGuard::new()?;
                        let (elements, truncated) =
                            crate::uia::win32::collect_table(binding, region, frame)?;
                        let frontmost = crate::winlist::win32::foreground_pid() == Some(binding.pid)
                            && crate::winlist::win32::start_time(binding.pid) == Some(binding.start_time);
                        let (cx, cy) = crate::winlist::win32::cursor_pos();
                        Ok::<_, String>((elements, truncated, frontmost, cx, cy))
                    })
                    .await;
                    match collected {
                        Ok(Ok((elements, truncated, frontmost, cx, cy))) => {
                            // unchanged (upstream send_table): identical
                            // elements and frame size reuse the last table id.
                            let unchanged = last_table
                                .as_ref()
                                .is_some_and(|(els, f, _)| *els == elements && *f == frame);
                            let env = if unchanged {
                                let id = last_table
                                    .as_ref()
                                    .map(|(_, _, id)| id.clone())
                                    .unwrap_or_default();
                                crate::uia::ax_elements_unchanged_envelope(&id, seq, frame)
                            } else {
                                table_serial += 1;
                                let id = format!("t{table_serial}");
                                table_store.record(id.clone(), seq, elements.clone());
                                last_table = Some((elements.clone(), frame, id.clone()));
                                crate::uia::ax_elements_envelope(&id, seq, frame, elements, truncated)
                            };
                            if session.handle().send_envelope(&env).is_err() {
                                log::info!("ax.elements send failed: session closed");
                                break;
                            }
                            // client.state: the target's name only when it
                            // is frontmost; another app's name never leaves.
                            // held: what the agent holds in drive mode.
                            let state = serde_json::json!({
                                "held": drive.as_ref().map(|d| d.held()).unwrap_or_default(),
                                "frontmost_app": crate::uia::frontmost_app_name(
                                    frontmost.then_some(binding),
                                    binding,
                                    &name,
                                ),
                                "pointer": { "x": cx, "y": cy },
                            });
                            let _ = session.handle().send_envelope(&Envelope::client(
                                "client.state",
                                state,
                            ));
                        }
                        Ok(Err(e)) => log::warn!("ax table: {e}"),
                        Err(e) => log::warn!("ax table task: {e}"),
                    }
                }
            }
        }
        // The session ended: a task still in flight never reached done/
        // stopped, so file it as stopped (the history never keeps a phantom
        // "running").
        history.finish("stopped");
        log::info!("event router ended: session closed");
    });
}

// ── user input: Esc×2 and takeover (Sprint 4) ───────────────────────────────

/// Drain the user's input events into the arbiter; return the strongest
/// decision (KillAll over Interrupt; None when there is nothing to act on).
fn drain_user_decision(
    arbiter: &mut InputArbiter,
    user_events: &mut Option<mpsc::UnboundedReceiver<UserEvent>>,
    agent_busy: bool,
) -> Option<Decision> {
    let mut strongest: Option<Decision> = None;
    if let Some(rx) = user_events.as_mut() {
        while let Ok(e) = rx.try_recv() {
            match arbiter.observe(e, agent_busy) {
                Decision::KillAll => strongest = Some(Decision::KillAll),
                Decision::Interrupt if strongest.is_none() => strongest = Some(Decision::Interrupt),
                _ => {}
            }
        }
    }
    strongest
}

/// A user decision (Esc×2 or takeover): let go of everything the agent holds
/// (a held button goes back to where it went down), NACK the pending commands
/// with the matching scope, and report the interruption to the UI.
async fn handle_user_decision(
    app: &AppHandle,
    session: &Session,
    decision: Decision,
    queue: &mut CommandQueue,
    drive: &mut Option<DriveBackend>,
    clock: Instant,
) {
    let released = release_held(drive).await;
    // Drop the queue: those commands report as interrupted.
    let cmd_ids: Vec<String> = queue.drain().into_iter().map(|c| c.cmd_id).collect();
    let at = clock.elapsed().as_secs_f64();
    let results: Vec<CommandResult> = cmd_ids
        .iter()
        .map(|id| CommandResult {
            cmd_id: id.clone(),
            ok: false,
            at,
            error: Some("bad_command: interrupted by the user".into()),
            observed: None,
        })
        .collect();
    let scope = if decision == Decision::KillAll {
        "escape"
    } else {
        "user-input"
    };
    let nack = InputNack {
        scope: scope.to_string(),
        cmd_ids: cmd_ids.clone(),
        released: released.clone(),
    };
    if session
        .handle()
        .send_envelope(&Envelope::client(
            "computer.input.nack",
            serde_json::to_value(&nack).unwrap_or_default(),
        ))
        .is_err()
    {
        log::info!("nack send failed: session closed");
    }
    if !results.is_empty() {
        let _ = session.handle().send_envelope(&Envelope::client(
            "computer.command.results",
            serde_json::json!({ "results": results }),
        ));
    }
    let _ = app.emit(
        "agent:nack",
        serde_json::json!({ "scope": scope, "released": released }),
    );
    log::info!("user {scope}: dropped {} command(s)", cmd_ids.len());
}

/// Let go of every key and button the agent holds (a stop does: a held
/// button moves back to where it went down first). A failure is logged,
/// never fatal.
async fn release_held(drive: &mut Option<DriveBackend>) -> Vec<String> {
    let Some(mut backend) = drive.take() else {
        return Vec::new();
    };
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        let r = backend.let_go();
        (r, backend)
    })
    .await;
    match outcome {
        Ok((Ok(names), b)) => {
            *drive = Some(b);
            names
        }
        Ok((Err(e), b)) => {
            *drive = Some(b);
            log::warn!("release failed: {e}");
            Vec::new()
        }
        Err(e) => {
            log::warn!("release task: {e}");
            Vec::new()
        }
    }
}

// ── drive-mode command execution (Sprint 4) ─────────────────────────────────

/// Run the pending drive-mode queue through SendInput. Processes commands one
/// at a time: a user check before each (a takeover or Esc×2 stops the run),
/// a `wait` sleeps in small increments (staying responsive to the emergency
/// stop), and every result goes back to the brain as it completes.
#[allow(clippy::too_many_arguments)]
async fn run_drive_queue(
    app: &AppHandle,
    session: &Session,
    target: Option<&RouterTarget>,
    drive_consent: bool,
    queue: &mut CommandQueue,
    drive: &mut Option<DriveBackend>,
    arbiter: &mut InputArbiter,
    user_events: &mut Option<mpsc::UnboundedReceiver<UserEvent>>,
    frames_ring: &FrameRing,
    table_store: &TableStore,
    last_frame: Option<(u32, u32, u32, Option<[f64; 4]>)>,
    clock: Instant,
) {
    loop {
        // The user moves first: a takeover or Esc×2 since the last command
        // NACKs the rest, which then never run.
        let busy = !queue.is_empty() || drive.as_ref().is_some_and(|d| !d.held().is_empty());
        if let Some(decision) = drain_user_decision(arbiter, user_events, busy) {
            handle_user_decision(app, session, decision, queue, drive, clock).await;
            return;
        }
        let Some(head) = queue.peek() else { return };
        let now = clock.elapsed().as_secs_f64();
        // A `wait` is real time, but the emergency stop must not wait for it:
        // sleep in small increments, polling the user's input.
        if let Ok(Line::Wait { ms }) = parse(&head.line) {
            let mut left = ms;
            while left > 0 {
                let busy =
                    !queue.is_empty() || drive.as_ref().is_some_and(|d| !d.held().is_empty());
                if let Some(decision) = drain_user_decision(arbiter, user_events, busy) {
                    handle_user_decision(app, session, decision, queue, drive, clock).await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(left.min(50))).await;
                left = left.saturating_sub(50);
            }
            let cmd = queue.pop().expect("peeked above");
            let result = CommandResult {
                cmd_id: cmd.cmd_id.clone(),
                ok: true,
                at: now,
                error: None,
                observed: Some(serde_json::json!({ "via": "noop" })),
            };
            send_drive_result(app, session, &cmd, &result, table_store).await;
            continue;
        }
        let cmd = queue.pop().expect("peeked above");
        let result = execute_drive_command(
            &cmd,
            drive_consent,
            target,
            drive,
            frames_ring,
            table_store,
            last_frame,
            now,
        )
        .await;
        send_drive_result(app, session, &cmd, &result, table_store).await;
    }
}

/// Send one drive command's result and report it to the UI (planned step,
/// result, overlay click marker).
async fn send_drive_result(
    app: &AppHandle,
    session: &Session,
    cmd: &WireCommand,
    result: &CommandResult,
    table_store: &TableStore,
) {
    if session
        .handle()
        .send_envelope(&Envelope::client(
            "computer.command.results",
            serde_json::json!({ "results": [result] }),
        ))
        .is_err()
    {
        log::info!("results send failed: session closed");
    }
    let _ = app.emit("agent:planned", &[cmd]);
    let _ = app.emit("agent:results", &[result]);
    emit_overlay_clicks(app, std::slice::from_ref(cmd), std::slice::from_ref(result), table_store);
}

/// Execute one drive-mode command: mode gate first, then element lines
/// through UIA, `release all` and coordinate/keyboard lines through
/// SendInput. Returns the result (ok / error / observed).
#[allow(clippy::too_many_arguments)]
async fn execute_drive_command(
    cmd: &WireCommand,
    drive_consent: bool,
    target: Option<&RouterTarget>,
    drive: &mut Option<DriveBackend>,
    frames_ring: &FrameRing,
    table_store: &TableStore,
    last_frame: Option<(u32, u32, u32, Option<[f64; 4]>)>,
    now: f64,
) -> CommandResult {
    let result = |ok: bool, error: Option<&str>, observed: Option<serde_json::Value>| CommandResult {
        cmd_id: cmd.cmd_id.clone(),
        ok,
        at: now,
        error: error.map(str::to_string),
        observed,
    };
    let line = match parse(&cmd.line) {
        Ok(line) => line,
        Err(_) => return result(false, Some("bad_command"), None),
    };
    // No-input lines ack as noop before the gate (upstream order).
    if !line.posts_input() {
        return result(true, None, Some(serde_json::json!({ "via": "noop" })));
    }
    let cmd_mode = cmd.mode.as_deref().and_then(Mode::parse);
    if let Err(reason) = check_mode(Mode::Drive, cmd_mode, drive_consent, target.is_some()) {
        return result(false, Some(&reason), None);
    }
    // Element lines act through UIA patterns (as in background mode).
    if line.is_element() {
        return run_drive_element(cmd, &line, target, table_store, last_frame, now).await;
    }
    // `release all`: let go of everything, ending a drag where the pointer is.
    if let Line::Release { key } = &line {
        if key == "all" {
            let released = release_all_held(drive).await;
            return result(
                true,
                None,
                Some(serde_json::json!({ "via": "hid-events", "released": released })),
            );
        }
    }
    // Opening apps and copying regions is not posted in drive mode yet.
    if matches!(line, Line::Open { .. } | Line::Copy { .. }) {
        return result(
            false,
            Some("bad_command: this client cannot open apps or copy regions in drive mode yet"),
            None,
        );
    }
    // Coordinate/keyboard lines: plan against the frame, post through SendInput.
    let mapping = match resolve_frame_mapping(cmd.frame_seq.or(cmd.seq), frames_ring) {
        Ok(m) => m,
        Err(e) => return result(false, Some(e), None),
    };
    let events = match plan_line(&line, &mapping) {
        Ok(events) => events,
        Err(e) => return result(false, Some(&e), None),
    };
    let mut backend = drive.take().unwrap_or_default();
    let target_binding = target.map(|t| t.binding);
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        let via = backend.post(&events, target_binding);
        (via, backend)
    })
    .await;
    match outcome {
        Ok((Ok(via), b)) => {
            *drive = Some(b);
            result(true, None, Some(serde_json::json!({ "via": via })))
        }
        Ok((Err(e), b)) => {
            *drive = Some(b);
            result(false, Some(&e), None)
        }
        Err(e) => {
            log::error!("drive task failed: {e}");
            result(false, Some("input: drive task failed"), None)
        }
    }
}

/// `release all` through the backend: let go of everything (a drag ends where
/// the pointer is). Returns the names released.
async fn release_all_held(drive: &mut Option<DriveBackend>) -> Vec<String> {
    let Some(mut backend) = drive.take() else {
        return Vec::new();
    };
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        let r = backend.release_all();
        (r, backend)
    })
    .await;
    match outcome {
        Ok((Ok(names), b)) => {
            *drive = Some(b);
            names
        }
        Ok((Err(e), b)) => {
            *drive = Some(b);
            log::warn!("release failed: {e}");
            Vec::new()
        }
        Err(e) => {
            log::warn!("release task: {e}");
            Vec::new()
        }
    }
}

/// One element line (`#N`) in drive mode: act through UIA patterns, exactly
/// as background mode does (the pointer never moves).
async fn run_drive_element(
    cmd: &WireCommand,
    line: &Line,
    target: Option<&RouterTarget>,
    table_store: &TableStore,
    last_frame: Option<(u32, u32, u32, Option<[f64; 4]>)>,
    now: f64,
) -> CommandResult {
    let result = |ok: bool, error: Option<&str>, observed: Option<serde_json::Value>| CommandResult {
        cmd_id: cmd.cmd_id.clone(),
        ok,
        at: now,
        error: error.map(str::to_string),
        observed,
    };
    let n = match line {
        Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
        _ => return result(false, Some("bad_command: not an element line"), None),
    };
    let element = match resolve_element(table_store, cmd, n) {
        Ok(element) => element,
        Err(reason) => return result(false, Some(&reason), None),
    };
    let action = match element_action(line) {
        Some(action) => action,
        None => return result(false, Some("bad_command: not an element line"), None),
    };
    if let Err(reason) = check_enabled(&element, &action) {
        return result(false, Some(&reason), None);
    }
    // The frame the element rects were read into: without it the rects mean
    // nothing.
    let Some((_, w, h, region)) = last_frame else {
        return result(false, Some("no_frame_mapping"), None);
    };
    let Some(binding) = target.map(|t| t.binding) else {
        return result(false, Some("no_target_app"), None);
    };
    let frame = [w, h];
    let region = region.unwrap_or_else(crate::winlist::win32::primary_bounds);
    let read_back = serde_json::json!({
        "role": element.role,
        "title": element.title,
        "label": element.label,
    });
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        let _com = crate::winapi::ComGuard::new()?;
        crate::uia::win32::act_element(binding, &element, action, region, frame)
    })
    .await;
    match outcome {
        Ok(Ok(via)) => result(
            true,
            None,
            Some(serde_json::json!({ "via": via, "element": read_back })),
        ),
        Ok(Err(e)) => result(false, Some(&e), None),
        Err(e) => result(false, Some(&e.to_string()), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::{owner_proof, OwnerRole};

    #[test]
    fn a_frame_grounded_before_a_long_thinking_window_still_maps() {
        // The model grounds a turn on the newest frame and answers tens of
        // seconds later; at 4 frames/s that window holds hundreds of frames.
        // The grounded frame must survive the whole window, or the first
        // click of a live session fails with no_frame_mapping.
        let mut ring = FrameRing::new();
        let total = FRAME_HISTORY as u32 + 600;
        for s in 0..total {
            ring.push(
                s,
                Mapping {
                    region: [0.0, 0.0, 1920.0, 1080.0],
                    frame: [1920, 1080],
                },
            );
        }
        let grounded = total - 600;
        assert!(
            resolve_frame_mapping(Some(grounded), &ring).is_ok(),
            "the grounded frame survived the thinking window"
        );
        assert!(
            resolve_frame_mapping(Some(0), &ring).is_err(),
            "frames older than the whole ring stay an honest error"
        );
        assert!(
            resolve_frame_mapping(None, &ring).is_err(),
            "a command without a frame seq has nothing to map against"
        );
    }

    #[test]
    fn the_first_frame_estimate_is_usable_before_any_capture() {
        let (seq, w, h, region) = initial_frame().expect("an estimate even before the first frame");
        assert_eq!(seq, 0);
        assert!(w > 0 && h > 0, "the primary monitor has a size: {w}x{h}");
        assert!(region.is_none(), "full-screen geometry needs no region override");
    }

    #[test]
    fn owner_check_verifies_a_matching_brain_proof() {
        let token = "t".repeat(32);
        let nonce = "n".repeat(32);
        let expected = owner_proof(&token, OwnerRole::Brain, &nonce);
        assert_eq!(
            owner_check(Some(&expected), Some(&expected)),
            OwnerCheck::Verified,
            "the brain proved it is the one this app started"
        );
    }

    #[test]
    fn owner_check_refuses_a_wrong_missing_or_replayed_proof() {
        let token = "t".repeat(32);
        let nonce = "n".repeat(32);
        let expected = owner_proof(&token, OwnerRole::Brain, &nonce);
        // A wrong proof: another program answered on the port.
        let other = owner_proof(&token, OwnerRole::Brain, &"m".repeat(32));
        assert_eq!(owner_check(Some(&expected), Some(&other)), OwnerCheck::Mismatch);
        // No proof at all from a brain this client started with a token.
        assert_eq!(owner_check(Some(&expected), None), OwnerCheck::Mismatch);
        // The app's own proof replayed as the brain's: the role labels differ.
        let app_proof = owner_proof(&token, OwnerRole::App, &nonce);
        assert_eq!(
            owner_check(Some(&expected), Some(&app_proof)),
            OwnerCheck::Mismatch
        );
    }

    #[test]
    fn owner_check_serves_an_external_brain_unverified() {
        // This launch started no brain: nothing to prove against.
        assert_eq!(owner_check(None, None), OwnerCheck::UnverifiedExternal);
        // Even a proof that matches nothing is not a mismatch: we never asked.
        assert_eq!(owner_check(None, Some("whatever")), OwnerCheck::UnverifiedExternal);
    }
}
