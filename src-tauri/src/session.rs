//! WebSocket session with the brain: session.create → event loop →
//! screen capture pipeline (Sprint 1.1).
//!
//! Reference implementations:
//! - macOS: `app/Sources/FreefallClient/BrainConnection.swift` (one WebSocket
//!   to /v1/session; text frames JSON envelopes, binary frames media;
//!   maximumMessageSize 16 MiB; callbacks on the main queue).
//! - Rust CLI: `clients/core/src/session.rs` + `transport.rs`.
//!
//! The socket is split into a receive task (brain → client events) and a
//! send task (client → brain messages), so the capture pipeline can stream
//! frames while the UI reads events.
//!
//! TODO(sprint-2+):
//! - verify the owner_proof from session.created before the first command;
//! - send computer.command.results / computer.input.nack / confirm.reply
//!   from the UI; typed payload parsing for commands/confirmations.

use crate::protocol::{Envelope, MediaHeader, SessionCreate};
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A live session: events from the brain, messages to the brain, and the
/// screen capture pipeline.
pub struct Session {
    /// brain → client envelopes (text frames).
    events: mpsc::UnboundedReceiver<Envelope>,
    /// client → brain messages; the send task drains this onto the socket.
    out: mpsc::UnboundedSender<Message>,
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
            events: events_rx,
            out: out_tx,
            capture: Mutex::new(None),
        })
    }

    /// The next event from the brain (None when the session closed).
    pub async fn next_event(&mut self) -> Option<Envelope> {
        self.events.recv().await
    }

    /// Send one envelope (client → brain).
    pub async fn send_envelope(&self, envelope: &Envelope) -> Result<(), String> {
        let text = serde_json::to_string(envelope).map_err(|e| e.to_string())?;
        self.out
            .send(Message::Text(text.into()))
            .map_err(|_| "session closed".to_string())
    }

    /// Start the screen capture pipeline: a dedicated std::thread (WGC/D3D11
    /// objects are not Send; upstream runs capture on its own thread too)
    /// ticks the capturer; every frame that passes the FrameGate flows onto
    /// the socket as `media.frame.meta` text followed by the binary kind=1
    /// frame. Calling this twice is a no-op. Must be called from a Tokio
    /// runtime context (Tauri async commands / setup qualify).
    pub async fn start_capture(&self, interval: std::time::Duration) -> Result<(), String> {
        let mut guard = self.capture.lock().map_err(|e| e.to_string())?;
        if guard.is_some() {
            return Ok(());
        }
        #[cfg(target_os = "windows")]
        {
            use crate::capture::SentFrame;

            let (frame_tx, mut frame_rx) = mpsc::unbounded_channel::<SentFrame>();
            let out = self.out.clone();
            // Forwarding task: meta text first, then the binary frame.
            tokio::spawn(async move {
                while let Some(frame) = frame_rx.recv().await {
                    let meta_text = match serde_json::to_string(&frame.meta) {
                        Ok(text) => text,
                        Err(e) => {
                            log::warn!("meta serialize: {e}");
                            continue;
                        }
                    };
                    if out.send(Message::Text(meta_text.into())).is_err() {
                        break;
                    }
                    if out.send(Message::Binary(frame.binary.into())).is_err() {
                        break;
                    }
                }
            });

            let shutdown = Arc::new(AtomicBool::new(false));
            let task_shutdown = shutdown.clone();
            let join = std::thread::Builder::new()
                .name("freefall-capture".to_string())
                .spawn(move || {
                    if let Err(e) =
                        crate::capture::run_capture_thread(frame_tx, interval, task_shutdown)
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
            let _ = interval;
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
