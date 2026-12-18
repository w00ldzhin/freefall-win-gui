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
//! TODO(sprint-2+):
//! - verify the owner_proof from session.created before the first command;
//! - typed handling of confirm.request in the UI (sprint 2 pill).

use crate::executor::{
    is_resting_label, plan_background, resolve_element, BackgroundStep, CommandQueue, Executor,
    Mode, TableStore,
};
use crate::protocol::{
    AxElement, AxQuery, CommandResult, Commands, Envelope, LabelUpdated, MediaHeader,
    SessionCreate, WireCommand,
};
use crate::winlist::TargetBinding;
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

/// Route brain events until the session closes (Sprint 1.2 + 2.1 + 2.2):
///
/// - `computer.commands` → pending queue → dry-run executor or Background
///   UIA act → `computer.command.results` back to the brain, planned steps
///   + results + overlay click markers to the UI;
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
///   straight to the UI.
///
/// The router owns the Session: when the session closes it drops, which
/// stops the capture pipeline through `CaptureTask::drop`.
pub fn spawn_event_router(
    app: AppHandle,
    mut session: Session,
    mode: Mode,
    target: Option<RouterTarget>,
    mut frames: mpsc::UnboundedReceiver<(u32, u32, u32, Option<[f64; 4]>)>,
) {
    let executor = Executor;
    let mut queue = CommandQueue::new();
    let clock = std::time::Instant::now();
    let mut last_frame: Option<(u32, u32, u32, Option<[f64; 4]>)> = None;
    let mut last_table_built: Option<std::time::Instant> = None;
    let mut table_serial: u32 = 0;
    let mut table_store = TableStore::new();
    // The last table sent, for the unchanged flag (upstream send_table).
    let mut last_table: Option<(Vec<AxElement>, [u32; 2], String)> = None;
    // The capture pipeline ended (fail-closed private mode, or the session
    // closed): keep routing events, stop frame tracking.
    let mut frames_active = true;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                event = session.next_event() => {
                    let Some(event) = event else { break };
                    match event.kind.as_str() {
                        "computer.commands" => {
                            let batch: Commands = match serde_json::from_value(event.data) {
                                Ok(batch) => batch,
                                Err(e) => {
                                    log::warn!("computer.commands: {e}");
                                    continue;
                                }
                            };
                            queue.push_batch(batch.cmds);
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
                            // TODO(sprint-4): verify owner_proof before acting on the brain.
                            let _ = app.emit("agent:state", event.data);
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
                            let state = serde_json::json!({
                                "held": [],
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
        log::info!("event router ended: session closed");
    });
}
