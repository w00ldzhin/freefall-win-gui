//! Wire contract types for freefall-protocol v1.
//!
//! Source of truth: `upstream-freefall/protocol/freefall-protocol.v1.json`
//! (JSON Schema draft 2020-12) and `protocol/README.md`. The schema rejects
//! unknown fields (`additionalProperties: false`), so every payload here must
//! match the schema exactly; see `docs/WINDOWS_GUI_SPEC.md` section 3.
//!
//! TODO(port): full parity with all 34 events — currently the MVP subset
//! (session, commands, results, confirmations, labels, tasks, errors, media).

use serde::{Deserialize, Serialize};

// ── media (x-media) ────────────────────────────────────────────────────────

/// Binary frame header: `>BdI`, 13 bytes, big endian header; PCM16 samples
/// little endian. Kinds: 1 screen_frame (JPEG), 2 audio_in (PCM16 24 kHz mono),
/// 3 voice_out (PCM16 24 kHz mono).
pub const MEDIA_HEADER_LEN: usize = 13;
pub const MEDIA_SCREEN_FRAME: u8 = 1;
pub const MEDIA_AUDIO_IN: u8 = 2;
pub const MEDIA_VOICE_OUT: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MediaHeader {
    pub kind: u8,
    pub ts: f64,
    pub seq: u32,
}

impl MediaHeader {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < MEDIA_HEADER_LEN {
            return None;
        }
        let kind = bytes[0];
        let ts = f64::from_be_bytes(bytes[1..9].try_into().ok()?);
        let seq = u32::from_be_bytes(bytes[9..13].try_into().ok()?);
        Some(Self { kind, ts, seq })
    }
}

// ── envelope ───────────────────────────────────────────────────────────────

/// One JSON object per text frame: `{type, id?, session?, ts?, data}`.
/// Brain frames always carry `id`, `session` and `ts` (BrainEnvelope).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<f64>,
    pub data: serde_json::Value,
}

impl Envelope {
    /// A client event: no id/session/ts required.
    pub fn client(kind: &str, data: serde_json::Value) -> Self {
        Self {
            kind: kind.to_string(),
            id: None,
            session: None,
            ts: None,
            data,
        }
    }

    /// Brain frames always fill id, session and ts.
    pub fn is_brain_frame(&self) -> bool {
        self.id.is_some() && self.ts.is_some()
    }
}

// ── client-to-brain payloads ───────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Display {
    pub id: u32,
    pub width_pt: f64,
    pub height_pt: f64,
    pub scale: f64,
    pub origin: [f64; 2],
}

/// First event of every session. `capture: "screen"` (default) sends the full
/// display; `"app"` (Private mode) only target_app's windows. `platform`
/// tells the brain which keyboard to plan for: ctrl shortcuts on windows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCreate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub displays: Option<Vec<Display>>,
    pub modes: Vec<String>,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_app: Option<String>,
    pub capabilities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_consent: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmations: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_notes: Option<bool>,
    /// Fresh per session, `[A-Za-z0-9]{32,128}`; owner handshake (spec 3.3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_nonce: Option<String>,
    /// hex HMAC-SHA256(owner token, "freefall owner app\n" + owner_nonce).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_proof: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputTextAppend {
    pub text: String,
    /// Explicit Run button: reject if the named routine is absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routine_only: Option<bool>,
    /// true: a History replay (origin model, never remembered).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<bool>,
    /// true: transcribed on device after error speech_fallback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spoken: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResult {
    pub cmd_id: String,
    pub ok: bool,
    /// Client clock (the session ts clock) when the OS event was posted.
    pub at: f64,
    /// One of x-client-errors: stale_target, no_frame_mapping, ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// observed: {via, planned, ...}; via from x-observed-via.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResults {
    pub results: Vec<CommandResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputNack {
    /// user-input | escape | permission
    pub scope: String,
    pub cmd_ids: Vec<String>,
    pub released: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmReply {
    pub confirm_id: String,
    pub approved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pointer {
    pub x: f64,
    pub y: f64,
}

/// Sent on change. With a target app, frontmost_app is the target's name or
/// null: another app's name is never sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientState {
    /// Keys/buttons the agent holds.
    pub held: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frontmost_app: Option<String>,
    pub pointer: Pointer,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_consent: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrameMeta {
    pub seq: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_rect: Option<Vec<i32>>,
    /// When the frame's pixels were captured, same client clock as ts/at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub captured: Option<f64>,
}

// ── brain-to-client payloads ───────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCreated {
    pub session: String,
    pub brain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decider: Option<String>,
    /// speech-to-text spec; the app names its company in the disclosure
    /// unless voice_local.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt: Option<String>,
    /// The brain accepts routines.set from this client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routines: Option<bool>,
    /// speech-to-text runs on this machine; Live is refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_local: Option<bool>,
    /// hex HMAC-SHA256(owner token, "freefall owner brain\n" + nonce).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_proof: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LabelUpdated {
    /// Listening | Thinking | Working | Paused | Waiting for you | Idle.
    /// "Listening" is the resting label between tasks; the client drops
    /// pending commands on it (as on "Paused").
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Target {
    pub x: f64,
    pub y: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElementRef {
    pub table: String,
    pub n: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandImage {
    /// base64 PNG of the region of frame frame_seq (for `copy X Y W H`).
    pub png: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// One planned action; `line` is the command grammar (spec 3.8,
/// clients/core/src/lines.rs): click X Y, type "text", press #N, ...
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireCommand {
    pub cmd_id: String,
    pub line: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_seq: Option<u32>,
    /// dry-run | background | drive | guide
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element: Option<ElementRef>,
    /// Act through AX only; refuse with ax_focus_failed otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ax_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<CommandImage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Commands {
    pub cmds: Vec<WireCommand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_seq: Option<u32>,
}

/// computer.safety.started / computer.safety.finished.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyEvent {
    pub cmd_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<f64>,
    /// allow | confirm | block
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Only on started, for a line that acts at a point: the overlay can fly
    /// there while the gate decides.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<Target>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_seq: Option<u32>,
    /// Only on a second finished: the line was not sent after all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub withdrawn: Option<bool>,
}

/// A timeout is a denial; a client without UI denies every request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmRequest {
    pub confirm_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmd_id: Option<String>,
    pub summary: String,
    pub countdown_s: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskUpdated {
    /// Numeric task id (or string in tests).
    pub task_id: serde_json::Value,
    /// active | queued | done | stopped
    pub state: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<serde_json::Value>,
    /// A routine candidate for the user to review, only on successful tasks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routine: Option<serde_json::Value>,
    /// user | model
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// The six clocks of one command, in ms (See, Send, Think, Act, App, Check).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClockReport {
    pub cmd_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub obs: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inf: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disp: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fb: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorEvent {
    /// dry_run_only | missing_key | bad_event | audio | insert | ...
    pub code: String,
    pub message: String,
    /// true: transcribe the push-to-talk on device and send input.text.append
    /// with spoken: true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speech_fallback: Option<bool>,
}

// ── accessibility (Sprint 2.1: ax.query / ax.result / ax.elements) ─────────

/// One element of the target app (schema `AXElement`). Secure (password)
/// fields and everything under them are never listed; `enabled` is only
/// present when meaningful (false = disabled).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxElement {
    /// 1-based number in the table.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// For an element with no name: its nearest named ancestor (not a window).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ancestor: Option<String>,
    /// The title and text of the dialog the element sits in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialog: Option<String>,
    /// menu | popover | sheet | dialog: the open layer the element sits in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
}

/// The answer to `ax.query` (schema `AXResult`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxResult {
    pub query_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub elements: Vec<AxElement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<Vec<[i64; 4]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<[u32; 2]>,
}

/// The element table of a bound target (schema `AXElements`, ≤150 elements).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxElements {
    pub table: String,
    pub frame_seq: u32,
    pub frame: [u32; 2],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elements: Option<Vec<AxElement>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// true: identical to the previous table of this id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unchanged: Option<bool>,
}

/// The brain asks for an element table (schema `AXQuery`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxQuery {
    pub query_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

// ── tests: examples from protocol/freefall-protocol.v1.json ────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_session_create_example() {
        let json = r#"{"client": "Freefall.app/0.3", "displays": [{"id": 1, "width_pt": 1512, "height_pt": 982, "scale": 2, "origin": [0, 0]}], "modes": ["dry-run"], "mode": "dry-run", "input_backend": "dry-run", "capabilities": ["ax.query", "ax.elements", "live", "voice.out"]}"#;
        let sc: SessionCreate = serde_json::from_str(json).unwrap();
        assert_eq!(sc.mode, "dry-run");
        assert_eq!(sc.modes, vec!["dry-run".to_string()]);
        let displays = sc.displays.unwrap();
        assert_eq!(displays[0].id, 1);
        assert_eq!(displays[0].scale, 2.0);
    }

    #[test]
    fn parses_commands_example() {
        let json = r#"{"cmds": [{"cmd_id": "0001", "line": "click 640 360", "seq": 17, "frame_seq": 17, "mode": "dry-run", "target": {"x": 640, "y": 360, "display": 1}}]}"#;
        let cmds: Commands = serde_json::from_str(json).unwrap();
        assert_eq!(cmds.cmds[0].line, "click 640 360");
        let target = cmds.cmds[0].target.as_ref().unwrap();
        assert_eq!(target.x, 640.0);
        assert_eq!(target.display, Some(1));
    }

    #[test]
    fn parses_element_command_example() {
        let json = r#"{"cmd_id": "0003", "line": "press #2", "seq": 18, "frame_seq": 18, "mode": "background", "element": {"table": "t1", "n": 2}}"#;
        let cmd: WireCommand = serde_json::from_str(json).unwrap();
        let element = cmd.element.unwrap();
        assert_eq!(element.table, "t1");
        assert_eq!(element.n, 2);
    }

    #[test]
    fn parses_confirm_request_example() {
        let json = r#"{"confirm_id": "0004", "cmd_id": "0004", "summary": "press return (send)", "countdown_s": 60}"#;
        let req: ConfirmRequest = serde_json::from_str(json).unwrap();
        assert_eq!(req.confirm_id, "0004");
        assert_eq!(req.countdown_s, 60.0);
    }

    #[test]
    fn envelope_client_and_brain_frames() {
        let env = Envelope::client("input.text.append", serde_json::json!({"text": "show me a dry run"}));
        let text = serde_json::to_string(&env).unwrap();
        assert!(text.contains(r#""type":"input.text.append""#));
        assert!(!text.contains("\"id\""));
        assert!(!env.is_brain_frame());

        let brain: Envelope = serde_json::from_str(
            r#"{"type":"session.created","id":"e_1","session":"s_1","ts":0.0,"data":{"session":"s_1","brain":"freefall/0.2","provider":"fake:demo","decider":"local","stt":"off","voice_local":false}}"#,
        )
        .unwrap();
        assert!(brain.is_brain_frame());
        let created: SessionCreated = serde_json::from_value(brain.data).unwrap();
        assert_eq!(created.brain, "freefall/0.2");
    }

    #[test]
    fn media_header_parses_13_bytes_big_endian() {
        let mut bytes = Vec::new();
        bytes.push(MEDIA_SCREEN_FRAME);
        bytes.extend_from_slice(&12.5f64.to_be_bytes());
        bytes.extend_from_slice(&17u32.to_be_bytes());
        let header = MediaHeader::parse(&bytes).unwrap();
        assert_eq!(header.kind, MEDIA_SCREEN_FRAME);
        assert!((header.ts - 12.5).abs() < 1e-9);
        assert_eq!(header.seq, 17);
        assert!(MediaHeader::parse(&bytes[..MEDIA_HEADER_LEN - 1]).is_none());
    }

    #[test]
    fn task_updated_accepts_numeric_and_string_ids() {
        let numeric: TaskUpdated =
            serde_json::from_str(r#"{"task_id": 1, "state": "active", "title": "show me a dry run", "notes": [], "origin": "user"}"#).unwrap();
        assert_eq!(numeric.task_id, serde_json::json!(1));
        let string_id: TaskUpdated =
            serde_json::from_str(r#"{"task_id": "t-9", "state": "done", "title": "x"}"#).unwrap();
        assert_eq!(string_id.task_id, serde_json::json!("t-9"));
    }
}
