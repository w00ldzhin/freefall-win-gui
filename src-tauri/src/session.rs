//! WebSocket session with the brain: session.create → event loop.
//!
//! Reference implementations:
//! - macOS: `app/Sources/FreefallClient/BrainConnection.swift` (one WebSocket
//!   to /v1/session; text frames JSON envelopes, binary frames media;
//!   maximumMessageSize 16 MiB; callbacks on the main queue).
//! - Rust CLI: `clients/core/src/session.rs` + `transport.rs`.
//!
//! TODO(sprint-1):
//! - forward events to the frontend via app.emit(...) and typed payloads;
//! - verify the owner_proof from session.created before the first command;
//! - send computer.command.results / computer.input.nack / confirm.reply;
//! - capture pipeline: media.frame.meta + binary kind=1 frames (reusing the
//!   Windows.Graphics.Capture code from clients/windows/src/frame.rs).

use crate::protocol::{Envelope, MediaHeader, SessionCreate};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Connect and send session.create — the first frame of every session
/// (the server gives it a 10 s timeout, then closes with
/// 1008 "invalid session.create or missing consent").
pub async fn connect_and_create(url: &str, create: &SessionCreate) -> Result<WsStream, String> {
    let (mut ws, _response) = connect_async(url)
        .await
        .map_err(|e| format!("ws connect {url}: {e}"))?;
    let envelope = Envelope {
        kind: "session.create".to_string(),
        id: None,
        session: None,
        ts: None,
        data: serde_json::to_value(create).map_err(|e| e.to_string())?,
    };
    let text = serde_json::to_string(&envelope).map_err(|e| e.to_string())?;
    ws.send(Message::Text(text.into()))
        .await
        .map_err(|e| format!("session.create send: {e}"))?;
    Ok(ws)
}

/// Event loop: text frames → Envelope → on_event; binary frames →
/// (media kind, raw bytes) → on_media. Ends on close or error.
pub async fn run<F, G>(mut ws: WsStream, mut on_event: F, mut on_media: G)
where
    F: FnMut(Envelope),
    G: FnMut(MediaHeader, Vec<u8>),
{
    while let Some(msg) = ws.next().await {
        match msg {
            Ok(Message::Text(text)) => {
                if let Ok(envelope) = serde_json::from_str::<Envelope>(text.as_str()) {
                    on_event(envelope);
                } else {
                    log::warn!("dropping a frame that is not a valid envelope");
                }
            }
            Ok(Message::Binary(bytes)) => {
                let raw: Vec<u8> = bytes.into();
                if let Some(header) = MediaHeader::parse(&raw) {
                    on_media(header, raw);
                } else {
                    log::warn!("dropping a binary frame shorter than the 13-byte header");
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
}
