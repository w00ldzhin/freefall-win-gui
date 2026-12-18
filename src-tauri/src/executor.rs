//! Command line grammar and the dry-run executor (Sprint 1.2).
//!
//! Ported from upstream:
//! - `clients/core/src/lines.rs` — the canonical grammar (move/click/double/
//!   drag/scroll/type/press/hold/release/wait, element lines `#N`, `open`,
//!   noop verbs, alias verbs, quotes/escapes, round-half-to-even numbers);
//!   `copy X Y W H` is adapted (the upstream client parser lacks it; the
//!   brain's `clients/brain/lines` validates X Y W H there, the client only
//!   parses — the image payload arrives in `WireCommand.image`).
//! - `clients/core/src/safety.rs::check_mode` — the mode gate (guide never
//!   acts, background needs a bound target, drive needs consent, a command
//!   mode must match the session mode).
//! - `clients/core/src/session.rs` — result shapes: noop lines ack as
//!   `{"via": "noop"}`, dry-run acting lines as `{"via": "dry-run",
//!   "planned": [...]}`.
//!
//! Safety rules held here (protocol/README.md):
//! - dry-run is the default mode: plan every event, post nothing;
//! - guide never acts: the client itself refuses every input-posting line;
//! - a resting label (`Listening`, `Paused`) drops the pending queue.

use crate::protocol::{AxElement, CommandResult, WireCommand};
use crate::uia::AxAction;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

// ── mode ───────────────────────────────────────────────────────────────────

/// The session modes (protocol `x-modes`). Dry-run is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    #[default]
    DryRun,
    Background,
    Drive,
    Guide,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::DryRun => "dry-run",
            Mode::Background => "background",
            Mode::Drive => "drive",
            Mode::Guide => "guide",
        }
    }

    /// The wire format is lowercase ("dry-run" | "background" | "drive" |
    /// "guide"); anything else is not a mode.
    pub fn parse(text: &str) -> Option<Mode> {
        match text {
            "dry-run" => Some(Mode::DryRun),
            "background" => Some(Mode::Background),
            "drive" => Some(Mode::Drive),
            "guide" => Some(Mode::Guide),
            _ => None,
        }
    }
}

// ── line grammar (ported from upstream lines.rs) ───────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    Move { x: i64, y: i64 },
    Click { x: i64, y: i64, button: Button, count: u32 },
    Double { x: i64, y: i64 },
    Drag { x1: i64, y1: i64, x2: i64, y2: i64 },
    Scroll { x: i64, y: i64, dx: i64, dy: i64 },
    Type { text: String },
    Press { keys: Vec<String> },
    Hold { key: String },
    Release { key: String },
    Wait { ms: u64 },
    PressElement { n: u32 },
    TypeElement { n: u32, text: String },
    FocusElement { n: u32 },
    Open { target: String },
    /// `copy X Y W H`: the region of the sent frame onto the clipboard.
    /// Acts (clipboard), so guide refuses it and dry-run plans it.
    Copy { x: i64, y: i64, w: i64, h: i64 },
    /// say, done, note, task, inspect, point: nothing is posted.
    NoInput { verb: String },
}

pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_WAIT_MS: u64 = 10_000;
pub const MAX_OPEN_CHARS: usize = 200;

impl Line {
    pub fn is_element(&self) -> bool {
        matches!(
            self,
            Line::PressElement { .. } | Line::TypeElement { .. } | Line::FocusElement { .. }
        )
    }

    /// The frame-pixel point a pointer line acts on (first point for drag,
    /// region origin for copy).
    pub fn point(&self) -> Option<(i64, i64)> {
        match *self {
            Line::Move { x, y }
            | Line::Click { x, y, .. }
            | Line::Double { x, y }
            | Line::Scroll { x, y, .. } => Some((x, y)),
            Line::Drag { x1, y1, .. } => Some((x1, y1)),
            Line::Copy { x, y, .. } => Some((x, y)),
            _ => None,
        }
    }

    /// Does this line post OS input (or act)? NoInput and Wait do not.
    pub fn posts_input(&self) -> bool {
        !matches!(self, Line::NoInput { .. } | Line::Wait { .. })
    }
}

/// Arguments, separated by spaces or commas.
fn tokens(rest: &str) -> impl Iterator<Item = &str> {
    rest.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
}

/// A whole or decimal number in the i32 range, rounded half to even like the
/// Python and Swift parsers. No exponents.
fn int(tok: Option<&str>) -> Result<i64, String> {
    let t = tok.ok_or("missing number")?;
    let unsigned = t.strip_prefix('-').unwrap_or(t);
    let (whole, part) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    if [whole, part]
        .iter()
        .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("not a number".into());
    }
    let v = t.parse::<f64>().map_err(|_| "not a number")?;
    if !(i32::MIN as f64..=i32::MAX as f64).contains(&v) {
        return Err("number out of range".into());
    }
    Ok(v.round_ties_even() as i64)
}

/// `#N` and what follows it.
fn element_id(rest: &str) -> Result<(u32, &str), String> {
    let digits = rest.strip_prefix('#').ok_or("missing #N")?;
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let (n, tail) = digits.split_at(end);
    match n.parse::<u32>() {
        Ok(n) if (1..=100_000).contains(&n) && !tail.starts_with(is_word) => Ok((n, tail.trim())),
        _ => Err("bad element id".into()),
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_quoted(s: &str) -> bool {
    s.len() >= 2 && s.starts_with(['"', '\'']) && s.chars().next() == s.chars().last()
}

/// The text of a line: quoted (`"` or `'`, with `\\ \" \' \n \t` escapes) or as
/// written. An unknown escape stays as it is, so the client types exactly the
/// text the brain checked.
fn unquote(s: &str) -> Result<String, String> {
    let s = s.trim();
    let Some(quote) = s.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        return Ok(s.into());
    };
    let mut escaped = false;
    let closed = s[1..].chars().any(|c| {
        let end = !escaped && c == quote;
        escaped = !escaped && c == '\\';
        end
    });
    if !closed {
        return Err("unterminated string".into());
    }
    if !is_quoted(s) {
        return Ok(s.into());
    }
    let mut out = String::new();
    let mut chars = s[1..s.len() - 1].chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(c @ ('"' | '\'' | '\\')) => out.push(c),
            Some(c) => out.extend(['\\', c]),
            None => out.push('\\'),
        }
    }
    Ok(out)
}

fn typed(text: String) -> Result<String, String> {
    match text.chars().count() {
        0 => Err("type needs text".into()),
        n if n > MAX_TYPE_CHARS => Err("text too long".into()),
        _ => Ok(text),
    }
}

/// `cmd+shift+t`, `ctrl + t`, `cmd++` (cmd and "+").
fn combo(rest: &str) -> Result<Vec<String>, String> {
    if !rest.contains('+') {
        return Ok(vec![tokens(rest).next().ok_or("missing key")?.to_ascii_lowercase()]);
    }
    let text = rest.split_whitespace().collect::<String>().to_ascii_lowercase();
    let mut keys: Vec<String> = text.split('+').map(String::from).collect();
    if text.ends_with("++") {
        keys.truncate(keys.len() - 2);
        keys.push("+".into());
    }
    if keys.iter().any(String::is_empty) {
        return Err("empty key in combo".into());
    }
    Ok(keys)
}

/// Other names the brain accepts for a verb and sends on unchanged.
fn canonical(verb: &str) -> &str {
    match verb {
        "doubleclick" | "double_click" | "dblclick" => "double",
        "rightclick" | "right_click" => "click",
        "mouse_move" | "hover" => "move",
        "key" | "hotkey" | "keypress" => "press",
        "sleep" => "wait",
        "finish" => "done",
        "write" => "type",
        v => v,
    }
}

/// Parse one command line (the canonical grammar; see the module doc).
pub fn parse(line: &str) -> Result<Line, String> {
    let line = line.trim();
    let end = line
        .find(|c: char| !(c.is_ascii_alphabetic() || c == '_'))
        .unwrap_or(line.len());
    let (word, rest) = line.split_at(end);
    if rest.starts_with(is_word) {
        return Err(format!(
            "unknown verb {}",
            line.split_whitespace().next().unwrap_or_default()
        ));
    }
    let word = word.to_ascii_lowercase();
    let right = matches!(word.as_str(), "rightclick" | "right_click");
    let verb = canonical(&word);
    let rest = rest.trim();
    if verb == "focus" || (matches!(verb, "press" | "click" | "type") && rest.starts_with('#')) {
        return element(verb, right, rest);
    }
    let quoted = rest.strip_prefix(':').unwrap_or(rest); // `type: "text"` is accepted too
    let mut toks = tokens(rest);
    Ok(match verb {
        "move" => Line::Move {
            x: int(toks.next())?,
            y: int(toks.next())?,
        },
        "click" => {
            let (x, y) = (int(toks.next())?, int(toks.next())?);
            let mut button = if right { Button::Right } else { Button::Left };
            let mut count = 1;
            for t in toks {
                match t.to_ascii_lowercase().as_str() {
                    "left" => button = Button::Left,
                    "right" => button = Button::Right,
                    "middle" => button = Button::Middle,
                    "x1" => count = 1,
                    "x2" => count = 2,
                    "x3" => count = 3,
                    _ => return Err(format!("unknown click option {t}")),
                }
            }
            Line::Click { x, y, button, count }
        }
        "double" => Line::Double {
            x: int(toks.next())?,
            y: int(toks.next())?,
        },
        "drag" => Line::Drag {
            x1: int(toks.next())?,
            y1: int(toks.next())?,
            x2: int(toks.next())?,
            y2: int(toks.next())?,
        },
        "scroll" => Line::Scroll {
            x: int(toks.next())?,
            y: int(toks.next())?,
            dx: int(toks.next())?,
            dy: int(toks.next())?,
        },
        "type" => Line::Type {
            text: typed(unquote(quoted)?)?,
        },
        "press" => Line::Press { keys: combo(rest)? },
        "hold" | "release" => {
            let mut key = toks.next().ok_or("missing key")?.to_ascii_lowercase();
            if key == "mouse" {
                // hold mouse [left|right|middle] / release mouse [...]: a
                // button, left by default.
                let button = toks
                    .next()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| "left".into());
                if !matches!(button.as_str(), "left" | "right" | "middle") {
                    return Err(format!("unknown mouse button {button:?}"));
                }
                key = format!("mouse_{button}");
            }
            if verb == "hold" {
                Line::Hold { key }
            } else {
                Line::Release { key }
            }
        }
        "wait" => match int(toks.next())? {
            ms if (0..=MAX_WAIT_MS as i64).contains(&ms) => Line::Wait { ms: ms as u64 },
            _ => return Err("wait out of range".into()),
        },
        "open" => {
            let target = unquote(quoted)?;
            if target.trim().is_empty()
                || target.chars().count() > MAX_OPEN_CHARS
                || target.chars().any(char::is_control)
            {
                return Err("open needs an app or folder name".into());
            }
            Line::Open { target }
        }
        // copy X Y W H (adapted: the brain validates the region against the
        // frame it sent; the client only parses). Exactly four numbers.
        "copy" => {
            let x = int(toks.next())?;
            let y = int(toks.next())?;
            let w = int(toks.next())?;
            let h = int(toks.next())?;
            if toks.next().is_some() {
                return Err("copy takes no options".into());
            }
            Line::Copy { x, y, w, h }
        }
        "inspect" | "say" | "done" | "note" | "task" | "point" => Line::NoInput { verb: verb.into() },
        "" => return Err("empty line".into()),
        other => return Err(format!("unknown verb {other}")),
    })
}

/// `press #N`, `click #N`, `type #N "text"`, `focus #N`.
fn element(verb: &str, right: bool, rest: &str) -> Result<Line, String> {
    let (n, tail) = element_id(rest)?;
    if verb == "type" {
        if !is_quoted(tail) {
            return Err("type #N needs quoted text".into());
        }
        return Ok(Line::TypeElement {
            n,
            text: typed(unquote(tail)?)?,
        });
    }
    if right || !tail.is_empty() {
        return Err(format!("{verb} #N takes no options"));
    }
    Ok(if verb == "focus" {
        Line::FocusElement { n }
    } else {
        Line::PressElement { n }
    })
}

// ── mode gate (ported from upstream safety.rs::check_mode) ─────────────────

/// May a command with `cmd_mode` run in a session in `session_mode`?
/// Err is the `bad_command` reason sent back (ported from upstream
/// safety.rs::check_mode).
pub fn check_mode(
    session_mode: Mode,
    cmd_mode: Option<Mode>,
    drive_consent: bool,
    bound: bool,
) -> Result<(), String> {
    if let Some(m) = cmd_mode {
        if m != session_mode {
            return Err(format!(
                "bad_command: mode {} in a {} session",
                m.as_str(),
                session_mode.as_str()
            ));
        }
    }
    match session_mode {
        Mode::DryRun => Ok(()),
        // Defense in depth: the brain never sends acting lines in guide, and
        // the client refuses them anyway (like the Swift Executor).
        Mode::Guide => Err("bad_command: guide mode never acts".into()),
        Mode::Background if !bound => Err("no_target_app".into()),
        Mode::Background => Ok(()),
        Mode::Drive if !drive_consent => Err("bad_command: drive needs consent".into()),
        Mode::Drive => Ok(()),
    }
}

// ── dry-run executor ───────────────────────────────────────────────────────

/// Executes command batches in the session mode. Sprint 1.2 implements
/// dry-run (plan, post nothing) and the guide refusal; background and drive
/// act in later sprints and are refused honestly until then.
#[derive(Debug, Default)]
pub struct Executor;

impl Executor {
    /// Execute one batch: parse → noop ack → mode gate → plan (dry-run).
    /// `now` is the session clock (seconds) recorded as the result `at`.
    /// One result per command, in order.
    pub fn execute_batch(
        &self,
        cmds: &[WireCommand],
        mode: Mode,
        now: f64,
        drive_consent: bool,
        bound: bool,
    ) -> Vec<CommandResult> {
        cmds.iter()
            .map(|cmd| execute_one(cmd, mode, now, drive_consent, bound))
            .collect()
    }
}

fn execute_one(
    cmd: &WireCommand,
    mode: Mode,
    now: f64,
    drive_consent: bool,
    bound: bool,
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

    // No-input lines ack as noop in every mode (lines.rs): nothing is posted,
    // so no mode gate applies.
    if !line.posts_input() {
        return result(true, None, Some(serde_json::json!({ "via": "noop" })));
    }

    // Mode gate (safety.rs::check_mode): Err is the reason sent back.
    let cmd_mode = cmd.mode.as_deref().and_then(Mode::parse);
    if let Err(reason) = check_mode(mode, cmd_mode, drive_consent, bound) {
        return result(false, Some(&reason), None);
    }

    // Only dry-run is implemented (Sprint 1.2): plan, post nothing. The
    // planned shapes follow upstream session.rs — element lines as
    // "ax {verb} #N", open as ["open"], release all as ["release all"];
    // other acting lines as the line the brain sent. Full OS-event planning
    // lands with the background executor (Sprint 2).
    let planned = match &line {
        Line::PressElement { n } => vec![format!("ax press #{n}")],
        Line::TypeElement { n, .. } => vec![format!("ax type #{n}")],
        Line::FocusElement { n } => vec![format!("ax focus #{n}")],
        Line::Open { .. } => vec!["open".to_string()],
        Line::Release { key } if key == "all" => vec!["release all".to_string()],
        _ => vec![cmd.line.trim().to_string()],
    };
    result(
        true,
        None,
        Some(serde_json::json!({ "via": "dry-run", "planned": planned })),
    )
}

// ── background element execution (Sprint 2.2) ──────────────────────────────

/// One element table the client sent the brain: its id, the frame it was
/// read from, and its elements. Element references `{table, n}` resolve
/// against the stored tables (upstream `run_element`).
#[derive(Debug, Clone)]
pub struct TableEntry {
    pub id: String,
    pub frame_seq: u32,
    pub elements: Vec<AxElement>,
}

/// How many tables stay resolvable (upstream KEEP_TABLES).
pub const KEEP_TABLES: usize = 8;

/// The tables the client knows.
#[derive(Debug, Default)]
pub struct TableStore {
    tables: VecDeque<TableEntry>,
}

impl TableStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a table, dropping the oldest beyond KEEP_TABLES.
    pub fn record(&mut self, id: String, frame_seq: u32, elements: Vec<AxElement>) {
        self.tables
            .push_back(TableEntry { id, frame_seq, elements });
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
    }

    /// The table with this id.
    pub fn get(&self, id: &str) -> Option<&TableEntry> {
        self.tables.iter().find(|t| t.id == id)
    }

    /// The newest table.
    pub fn current(&self) -> Option<&TableEntry> {
        self.tables.back()
    }

    pub fn len(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }
}

/// Resolve an element reference `{table, n}` against the stored tables
/// (ported from upstream `run_element`): the table or the element gone, or
/// the command planned against a different frame than the table's, is
/// `stale_target`; a line number differing from the table reference is
/// `bad_command`.
pub fn resolve_element(store: &TableStore, cmd: &WireCommand, n: u32) -> Result<AxElement, String> {
    let r = cmd
        .element
        .as_ref()
        .ok_or("bad_command: element line without a table")?;
    if r.n != n {
        return Err("bad_command: element id differs from the table reference".into());
    }
    let entry = store.get(&r.table).ok_or("stale_target")?;
    // The command must have been planned against the frame the table came
    // from: a different frame_seq means a stale element reference.
    if let Some(seq) = cmd.frame_seq.or(cmd.seq) {
        if seq != entry.frame_seq {
            return Err("stale_target".into());
        }
    }
    entry
        .elements
        .iter()
        .find(|e| e.n == Some(n))
        .cloned()
        .ok_or("stale_target".into())
}

/// The action an element line asks for.
pub fn element_action(line: &Line) -> Option<AxAction> {
    match line {
        Line::PressElement { .. } => Some(AxAction::Press),
        Line::FocusElement { .. } => Some(AxAction::Focus),
        Line::TypeElement { text, .. } => Some(AxAction::Insert(text.clone())),
        _ => None,
    }
}

/// A disabled element takes Focus only (upstream `run_element`).
pub fn check_enabled(el: &AxElement, action: &AxAction) -> Result<(), String> {
    if el.enabled == Some(false) && !matches!(action, AxAction::Focus) {
        return Err("element_disabled".into());
    }
    Ok(())
}

/// What a Background-mode command steps to.
// The variants differ in size (AxElement vs a &str), but the enum is created
// and consumed immediately per command — never stored — so boxing the
// payload would add allocation for no gain.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundStep {
    /// Ack with this `observed.via` (no-input lines ack "noop"; a release
    /// acks "hid-events" — nothing is held in this client).
    Noop(&'static str),
    /// ok:false with this reason.
    Refuse(String),
    /// Act on the element through UIA patterns (never the pointer).
    Act { element: AxElement, action: AxAction },
}

/// Classify one command for Background mode: the mode gate first (upstream
/// `check_mode`), then noop / element act / honest refusals. Raw coordinate
/// input needs the message-posting backend (`background.rs` upstream), which
/// this client does not have yet; apps cannot be opened yet either.
pub fn plan_background(
    cmd: &WireCommand,
    store: &TableStore,
    bound: bool,
) -> Result<BackgroundStep, String> {
    let line = match parse(&cmd.line) {
        Ok(line) => line,
        Err(_) => return Ok(BackgroundStep::Refuse("bad_command".into())),
    };
    // No-input lines ack as noop before the gate (upstream order).
    if !line.posts_input() {
        return Ok(BackgroundStep::Noop("noop"));
    }
    // The mode gate: the command mode must match the session, and acting
    // needs the bound target.
    let cmd_mode = cmd.mode.as_deref().and_then(Mode::parse);
    if let Err(reason) = check_mode(Mode::Background, cmd_mode, false, bound) {
        return Ok(BackgroundStep::Refuse(reason));
    }
    match &line {
        Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => {
            let n = *n;
            let element = match resolve_element(store, cmd, n) {
                Ok(element) => element,
                Err(reason) => return Ok(BackgroundStep::Refuse(reason)),
            };
            let action = match element_action(&line) {
                Some(action) => action,
                None => {
                    return Ok(BackgroundStep::Refuse(
                        "bad_command: not an element line".to_string(),
                    ))
                }
            };
            if let Err(reason) = check_enabled(&element, &action) {
                return Ok(BackgroundStep::Refuse(reason));
            }
            Ok(BackgroundStep::Act { element, action })
        }
        // Nothing is held in this client: a release acks with an empty list.
        Line::Release { key } if key == "all" => Ok(BackgroundStep::Noop("hid-events")),
        Line::Open { .. } => Ok(BackgroundStep::Refuse(
            "bad_command: this client cannot open apps or folders yet".to_string(),
        )),
        // Raw coordinate input needs the message-posting backend, which this
        // client does not have yet; say so instead of pretending.
        _ => Ok(BackgroundStep::Refuse(
            "background: raw coordinate input is not implemented yet; element commands (#N) work"
                .to_string(),
        )),
    }
}

// ── pending queue (resting-label reset) ────────────────────────────────────

/// Commands received but not yet executed. A resting label
/// (`computer.label.updated` "Listening"/"Paused") drops the queue: the
/// brain starts a new turn and stale commands must not run (protocol
/// LabelUpdated: "a client drops its pending commands and releases held
/// input on it").
#[derive(Debug, Default)]
pub struct CommandQueue {
    pending: VecDeque<WireCommand>,
}

impl CommandQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a batch, keeping order.
    pub fn push_batch(&mut self, cmds: Vec<WireCommand>) {
        self.pending.extend(cmds);
    }

    /// Take everything for processing, in order.
    pub fn drain(&mut self) -> Vec<WireCommand> {
        let mut out = Vec::with_capacity(self.pending.len());
        out.extend(self.pending.drain(..));
        out
    }

    /// The next command without taking it (drive mode peeks before the
    /// wait gate).
    pub fn peek(&self) -> Option<&WireCommand> {
        self.pending.front()
    }

    /// Take the next command, in order.
    pub fn pop(&mut self) -> Option<WireCommand> {
        self.pending.pop_front()
    }

    /// Drop everything unprocessed; returns how many were dropped.
    pub fn clear(&mut self) -> usize {
        let dropped = self.pending.len();
        self.pending.clear();
        dropped
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// "Listening" is the resting label between tasks; "Paused" the same —
/// a client drops its pending commands on both (protocol LabelUpdated).
pub fn is_resting_label(label: &str) -> bool {
    label == "Listening" || label == "Paused"
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cmd(cmd_id: &str, line: &str) -> WireCommand {
        WireCommand {
            cmd_id: cmd_id.to_string(),
            line: line.to_string(),
            seq: None,
            frame_seq: None,
            mode: None,
            target: None,
            element: None,
            ax_only: None,
            image: None,
        }
    }

    fn cmd_with_mode(cmd_id: &str, line: &str, mode: &str) -> WireCommand {
        let mut c = cmd(cmd_id, line);
        c.mode = Some(mode.to_string());
        c
    }

    // ── grammar: the upstream lines.rs test tables, verbatim ──────────────

    #[test]
    fn parses_the_demo_script_and_elements() {
        assert_eq!(parse("move 640 360").unwrap(), Line::Move { x: 640, y: 360 });
        assert_eq!(
            parse("click 640 360 right x2").unwrap(),
            Line::Click { x: 640, y: 360, button: Button::Right, count: 2 }
        );
        assert_eq!(parse("double 12 34").unwrap(), Line::Double { x: 12, y: 34 });
        assert_eq!(
            parse("drag 1 2 3 4").unwrap(),
            Line::Drag { x1: 1, y1: 2, x2: 3, y2: 4 }
        );
        assert_eq!(
            parse("scroll 5 6 0 -3").unwrap(),
            Line::Scroll { x: 5, y: 6, dx: 0, dy: -3 }
        );
        assert_eq!(
            parse(r#"type "hello \"you\"\n""#).unwrap(),
            Line::Type { text: "hello \"you\"\n".into() }
        );
        assert_eq!(
            parse("press cmd+Space").unwrap(),
            Line::Press { keys: vec!["cmd".into(), "space".into()] }
        );
        assert_eq!(parse("press #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(parse("click #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(
            parse(r#"type #2 "Jev""#).unwrap(),
            Line::TypeElement { n: 2, text: "Jev".into() }
        );
        assert_eq!(parse("focus #9").unwrap(), Line::FocusElement { n: 9 });
        assert_eq!(
            parse(r#"say "This is a dry run.""#).unwrap(),
            Line::NoInput { verb: "say".into() }
        );
        assert_eq!(parse("drag 1 2 3 4").unwrap().point(), Some((1, 2)));
        assert_eq!(parse("hold Control").unwrap(), Line::Hold { key: "control".into() });
        assert_eq!(parse("hold mouse").unwrap(), Line::Hold { key: "mouse_left".into() });
        assert_eq!(
            parse("hold mouse right").unwrap(),
            Line::Hold { key: "mouse_right".into() }
        );
        assert_eq!(
            parse("release mouse").unwrap(),
            Line::Release { key: "mouse_left".into() }
        );
        assert_eq!(parse("release all").unwrap(), Line::Release { key: "all".into() });
        assert!(parse("hold mouse sideways").is_err());
    }

    #[test]
    fn reads_lines_as_models_write_them() {
        let click = |x, y, button| Line::Click { x, y, button, count: 1 };
        assert_eq!(parse("CLICK 10, 20").unwrap(), click(10, 20, Button::Left));
        assert_eq!(parse("click 10.6 20.5").unwrap(), click(11, 20, Button::Left)); // half to even
        assert_eq!(parse("right_click 3 4").unwrap(), click(3, 4, Button::Right));
        assert_eq!(parse("double_click 3 4").unwrap(), Line::Double { x: 3, y: 4 });
        assert_eq!(parse("hover 3 4").unwrap(), Line::Move { x: 3, y: 4 });
        assert_eq!(parse("sleep 250 ms").unwrap(), Line::Wait { ms: 250 });
        for (line, keys) in [
            ("hotkey ctrl + t", ["ctrl", "t"]),
            ("press cmd++", ["cmd", "+"]),
            ("press cmd+,", ["cmd", ","]),
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Line::Press { keys: keys.map(String::from).into() },
                "{line}"
            );
        }
        for (line, text) in [
            ("type hello", "hello"),
            ("write 'hi'", "hi"),
            (r#"type: "a""#, "a"),
            (r#"type "it\'s""#, "it's"),
            (r#"type "C:\dir""#, r"C:\dir"),
            (r#"type "a" b"#, r#""a" b"#),
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Line::Type { text: text.into() },
                "{line}"
            );
        }
    }

    #[test]
    fn parses_open_and_copy() {
        assert_eq!(
            parse(r#"open "Notepad""#).unwrap(),
            Line::Open { target: "Notepad".into() }
        );
        assert!(
            parse(r#"open "Notepad""#).unwrap().posts_input(),
            "open acts, so the mode gate applies"
        );
        assert_eq!(
            parse("copy 10 20 100 50").unwrap(),
            Line::Copy { x: 10, y: 20, w: 100, h: 50 }
        );
        assert!(
            parse("copy 10 20 100 50").unwrap().posts_input(),
            "copy acts (clipboard), so guide refuses it"
        );
        assert!(parse("copy 10 20 100").is_err(), "copy needs X Y W H");
        assert!(parse("copy 10 20 100 50 extra").is_err(), "copy takes no options");
    }

    #[test]
    fn element_lines_are_elements_and_point_only_where_they_act() {
        assert!(parse("press #1").unwrap().is_element());
        assert!(parse(r#"type #2 "x""#).unwrap().is_element());
        assert!(parse("focus #3").unwrap().is_element());
        assert!(!parse("click 1 2").unwrap().is_element());
        assert_eq!(parse("click 1 2").unwrap().point(), Some((1, 2)));
        assert_eq!(parse("press #1").unwrap().point(), None, "elements act by table, not point");
        assert!(!parse("say hi").unwrap().posts_input());
        assert!(!parse("wait 10").unwrap().posts_input());
        assert!(parse("press a").unwrap().posts_input());
    }

    #[test]
    fn rejects_malformed_lines() {
        for bad in [
            "",
            "click",
            "click 1",
            "click 1 2 sideways",
            "click 1 2 x9",
            "click 1e3 2",
            "click1 2",
            r#"type "cut off"#,
            r#"type """#,
            "press",
            "press a++b",
            "press +",
            "focus 3",
            "press #0",
            "press #3 x2",
            "right_click #3",
            "type #2 hello",
            "hold mouse sideways",
            "wait 99999",
            "scroll 0 0 0 2147483648",
            r#"open """#,
            "open \"a\\nb\"",
            "rm -rf /",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let long = format!("type \"{}\"", "a".repeat(MAX_TYPE_CHARS + 1));
        assert!(parse(&long).is_err());
    }

    // ── mode ───────────────────────────────────────────────────────────────

    #[test]
    fn mode_parses_and_renders_the_protocol_spellings() {
        assert_eq!(Mode::parse("dry-run"), Some(Mode::DryRun));
        assert_eq!(Mode::parse("background"), Some(Mode::Background));
        assert_eq!(Mode::parse("drive"), Some(Mode::Drive));
        assert_eq!(Mode::parse("guide"), Some(Mode::Guide));
        assert_eq!(Mode::parse("Dry-Run"), None, "the wire format is lowercase");
        assert_eq!(Mode::parse(""), None);
        assert_eq!(Mode::DryRun.as_str(), "dry-run");
        assert_eq!(Mode::Background.as_str(), "background");
        assert_eq!(Mode::Drive.as_str(), "drive");
        assert_eq!(Mode::Guide.as_str(), "guide");
        assert_eq!(Mode::default(), Mode::DryRun, "dry-run is the protocol default");
    }

    // ── mode gate (safety.rs::check_mode parity) ───────────────────────────

    #[test]
    fn modes_gate_commands() {
        assert!(check_mode(Mode::DryRun, Some(Mode::DryRun), false, false).is_ok());
        assert!(check_mode(Mode::DryRun, Some(Mode::Drive), true, true).is_err());
        assert_eq!(
            check_mode(Mode::Background, None, false, false),
            Err("no_target_app".into())
        );
        assert!(check_mode(Mode::Drive, None, false, true).is_err());
        assert!(check_mode(Mode::Drive, None, true, false).is_ok());
        assert!(
            check_mode(Mode::Guide, None, true, true).is_err(),
            "guide never acts, even bound and consented"
        );
        assert!(check_mode(Mode::Guide, Some(Mode::Guide), true, true).is_err());
    }

    // ── dry-run executor ───────────────────────────────────────────────────

    #[test]
    fn dry_run_plans_every_valid_line_and_reports_results() {
        let executor = Executor;
        let batch = vec![
            cmd("0001", "click 640 360"),
            cmd("0002", r#"type "hi""#),
            cmd("0003", r#"say "This is a dry run.""#),
            cmd("0004", "wait 100"),
        ];
        let results = executor.execute_batch(&batch, Mode::DryRun, 1.25, false, false);
        assert_eq!(results.len(), 4, "one result per command, in order");

        assert_eq!(results[0].cmd_id, "0001");
        assert!(results[0].ok);
        assert_eq!(results[0].at, 1.25);
        let observed = results[0].observed.as_ref().expect("acting line carries observed");
        assert_eq!(observed["via"].as_str(), Some("dry-run"));
        assert_eq!(
            observed["planned"].as_array().map(|a| a.len()),
            Some(1),
            "planned lists the line that would post"
        );
        assert!(results[1].ok);
        assert_eq!(results[1].observed.as_ref().unwrap()["via"].as_str(), Some("dry-run"));

        // No-input lines ack as noop in every mode (lines.rs).
        assert_eq!(results[2].cmd_id, "0003");
        assert!(results[2].ok);
        assert_eq!(results[2].observed.as_ref().unwrap()["via"].as_str(), Some("noop"));
        assert!(results[2].observed.as_ref().unwrap().get("planned").is_none());

        assert_eq!(results[3].cmd_id, "0004");
        assert!(results[3].ok);
        assert_eq!(results[3].observed.as_ref().unwrap()["via"].as_str(), Some("noop"));
    }

    #[test]
    fn malformed_and_unknown_lines_are_bad_command() {
        let executor = Executor;
        let batch = vec![cmd("0001", "rm -rf /"), cmd("0002", "click 1 2 sideways")];
        let results = executor.execute_batch(&batch, Mode::DryRun, 0.5, false, false);
        assert_eq!(results.len(), 2);
        for result in &results {
            assert!(!result.ok, "{} must fail", result.cmd_id);
            assert_eq!(result.error.as_deref(), Some("bad_command"));
            assert!(result.observed.is_none());
            assert_eq!(result.at, 0.5);
        }
    }

    #[test]
    fn guide_mode_refuses_acting_lines_but_still_speaks() {
        let executor = Executor;
        let batch = vec![
            cmd("0001", "click 640 360"),
            cmd("0002", r#"type "hi""#),
            cmd("0003", "press #2"),
            cmd("0004", r#"say "explaining""#),
        ];
        let results = executor.execute_batch(&batch, Mode::Guide, 2.0, false, false);
        for result in &results[..3] {
            assert!(!result.ok, "{}: guide never acts", result.cmd_id);
            let error = result.error.as_deref().unwrap_or("");
            assert!(error.contains("guide mode never acts"), "{error}");
        }
        assert!(results[3].ok, "say is not input: guide still speaks");
        assert_eq!(results[3].observed.as_ref().unwrap()["via"].as_str(), Some("noop"));
    }

    #[test]
    fn command_mode_mismatch_is_refused() {
        let executor = Executor;
        let batch = vec![cmd_with_mode("0001", "click 1 2", "drive")];
        let results = executor.execute_batch(&batch, Mode::DryRun, 1.0, false, false);
        assert!(!results[0].ok);
        let error = results[0].error.as_deref().unwrap_or("");
        assert!(
            error.contains("mode drive in a dry-run session"),
            "{error}"
        );
    }

    #[test]
    fn background_without_a_bound_target_is_no_target_app() {
        let executor = Executor;
        let batch = vec![cmd("0001", "click 1 2")];
        let results = executor.execute_batch(&batch, Mode::Background, 1.0, false, false);
        assert!(!results[0].ok);
        assert_eq!(results[0].error.as_deref(), Some("no_target_app"));
    }

    #[test]
    fn element_and_special_lines_plan_in_the_upstream_shapes() {
        let executor = Executor;
        let cases: Vec<(WireCommand, Vec<&str>)> = vec![
            (cmd("0001", "press #2"), vec!["ax press #2"]),
            (cmd("0002", r#"type #2 "Jev""#), vec!["ax type #2"]),
            (cmd("0003", "focus #9"), vec!["ax focus #9"]),
            (cmd("0004", r#"open "Notepad""#), vec!["open"]),
            (cmd("0005", "release all"), vec!["release all"]),
        ];
        for (command, planned) in cases {
            let results =
                executor.execute_batch(std::slice::from_ref(&command), Mode::DryRun, 1.0, false, false);
            assert!(results[0].ok, "{}", command.line);
            let observed = results[0].observed.as_ref().unwrap();
            assert_eq!(observed["via"].as_str(), Some("dry-run"));
            let got: Vec<&str> = observed["planned"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect();
            assert_eq!(got, planned, "{}", command.line);
        }
    }

    // ── pending queue and resting labels ───────────────────────────────────

    #[test]
    fn queue_pushes_drains_and_resets() {
        let mut queue = CommandQueue::new();
        assert!(queue.is_empty());
        queue.push_batch(vec![cmd("0001", "click 1 2"), cmd("0002", "wait 5")]);
        queue.push_batch(vec![cmd("0003", r#"say "x""#)]);
        assert_eq!(queue.len(), 3);
        let drained = queue.drain();
        let ids: Vec<&str> = drained.iter().map(|c| c.cmd_id.as_str()).collect();
        assert_eq!(ids, ["0001", "0002", "0003"], "batches keep their order");
        assert!(queue.is_empty(), "drain takes everything");

        queue.push_batch(vec![cmd("0004", "click 3 4")]);
        queue.push_batch(vec![cmd("0005", "click 5 6")]);
        assert_eq!(queue.clear(), 2, "clear reports what was dropped");
        assert!(queue.is_empty());
        assert_eq!(queue.clear(), 0, "clearing an empty queue drops nothing");
    }

    #[test]
    fn resting_labels_are_listening_and_paused() {
        assert!(is_resting_label("Listening"));
        assert!(is_resting_label("Paused"));
        assert!(!is_resting_label("Thinking"));
        assert!(!is_resting_label("Working"));
        assert!(!is_resting_label("Waiting for you"));
        assert!(!is_resting_label("Idle"));
        assert!(!is_resting_label(""));
    }

    // ── background element execution (Sprint 2.2) ──────────────────────────

    fn element_cmd(cmd_id: &str, line: &str, table: &str, n: u32, frame_seq: Option<u32>) -> WireCommand {
        WireCommand {
            cmd_id: cmd_id.to_string(),
            line: line.to_string(),
            seq: None,
            frame_seq,
            mode: None,
            target: None,
            element: Some(crate::protocol::ElementRef {
                table: table.to_string(),
                n,
            }),
            ax_only: None,
            image: None,
        }
    }

    fn ax_el(n: u32, role: &str, enabled: Option<bool>) -> AxElement {
        AxElement {
            n: Some(n),
            role: role.to_string(),
            enabled,
            x: 0,
            y: 0,
            w: 10,
            h: 10,
            ..Default::default()
        }
    }

    #[test]
    fn table_store_records_and_caps() {
        let mut store = TableStore::new();
        assert!(store.is_empty());
        for i in 0..10 {
            store.record(format!("t{i}"), i, vec![ax_el(1, "button", None)]);
        }
        assert!(store.len() <= KEEP_TABLES, "old tables dropped: {}", store.len());
        assert_eq!(store.current().unwrap().id, "t9", "the newest table");
        assert!(store.get("t0").is_none(), "the oldest is gone");
        assert!(store.get("t9").is_some());
    }

    #[test]
    fn resolve_element_finds_known_entries() {
        let mut store = TableStore::new();
        store.record(
            "t1".to_string(),
            17,
            vec![ax_el(1, "field", None), ax_el(2, "button", None)],
        );
        let cmd = element_cmd("0001", "press #2", "t1", 2, Some(17));
        let el = resolve_element(&store, &cmd, 2).unwrap();
        assert_eq!(el.n, Some(2));
        assert_eq!(el.role, "button");
    }

    #[test]
    fn resolve_element_refuses_unknown_table_and_number() {
        let mut store = TableStore::new();
        store.record("t1".to_string(), 17, vec![ax_el(1, "button", None)]);
        let unknown_table = element_cmd("0001", "press #1", "t9", 1, Some(17));
        assert_eq!(
            resolve_element(&store, &unknown_table, 1).unwrap_err(),
            "stale_target"
        );
        let unknown_n = element_cmd("0002", "press #5", "t1", 5, Some(17));
        assert_eq!(
            resolve_element(&store, &unknown_n, 5).unwrap_err(),
            "stale_target"
        );
    }

    #[test]
    fn resolve_element_refuses_frame_seq_mismatch() {
        let mut store = TableStore::new();
        store.record("t1".to_string(), 17, vec![ax_el(1, "button", None)]);
        let stale = element_cmd("0001", "press #1", "t1", 1, Some(20));
        assert_eq!(
            resolve_element(&store, &stale, 1).unwrap_err(),
            "stale_target",
            "planned against a different frame than the table's"
        );
        let no_seq = element_cmd("0002", "press #1", "t1", 1, None);
        assert!(
            resolve_element(&store, &no_seq, 1).is_ok(),
            "an absent frame_seq is accepted"
        );
    }

    #[test]
    fn resolve_element_refuses_n_mismatch() {
        let mut store = TableStore::new();
        store.record(
            "t1".to_string(),
            17,
            vec![ax_el(1, "button", None), ax_el(2, "button", None)],
        );
        // The line says #3, the table reference says n=2.
        let cmd = element_cmd("0001", "press #3", "t1", 2, Some(17));
        let err = resolve_element(&store, &cmd, 3).unwrap_err();
        assert!(err.contains("bad_command"), "{err}");
    }

    #[test]
    fn check_enabled_refuses_disabled_unless_focus() {
        let disabled = ax_el(1, "button", Some(false));
        assert!(check_enabled(&disabled, &AxAction::Press).is_err());
        assert!(check_enabled(&disabled, &AxAction::Insert("x".into())).is_err());
        assert!(check_enabled(&disabled, &AxAction::Focus).is_ok());
        let enabled = ax_el(1, "button", None);
        assert!(check_enabled(&enabled, &AxAction::Press).is_ok());
        assert!(check_enabled(&enabled, &AxAction::Insert("x".into())).is_ok());
    }

    #[test]
    fn element_action_maps_lines() {
        assert_eq!(element_action(&parse("press #2").unwrap()), Some(AxAction::Press));
        assert_eq!(element_action(&parse("click #2").unwrap()), Some(AxAction::Press));
        assert_eq!(element_action(&parse("focus #2").unwrap()), Some(AxAction::Focus));
        assert_eq!(
            element_action(&parse(r#"type #2 "hi""#).unwrap()),
            Some(AxAction::Insert("hi".to_string()))
        );
        assert_eq!(element_action(&parse("click 1 2").unwrap()), None);
        assert_eq!(element_action(&parse(r#"say "x""#).unwrap()), None);
    }

    #[test]
    fn plan_background_classifies_lines() {
        let mut store = TableStore::new();
        store.record("t1".to_string(), 17, vec![ax_el(2, "button", None)]);

        // No-input lines ack as noop.
        assert_eq!(
            plan_background(&cmd("0001", r#"say "x""#), &store, true).unwrap(),
            BackgroundStep::Noop("noop")
        );
        assert_eq!(
            plan_background(&cmd("0002", "wait 10"), &store, true).unwrap(),
            BackgroundStep::Noop("noop")
        );
        // A release acks hid-events: nothing is held in this client.
        assert_eq!(
            plan_background(&cmd("0003", "release all"), &store, true).unwrap(),
            BackgroundStep::Noop("hid-events")
        );

        // Raw coordinate input is refused honestly until the message backend lands.
        match plan_background(&cmd("0004", "click 100 200"), &store, true).unwrap() {
            BackgroundStep::Refuse(reason) => assert!(reason.contains("coordinate"), "{reason}"),
            other => panic!("{other:?}"),
        }
        // Opening apps is refused (no launcher yet).
        match plan_background(&cmd("0005", r#"open "Notepad""#), &store, true).unwrap() {
            BackgroundStep::Refuse(reason) => assert!(reason.contains("cannot open"), "{reason}"),
            other => panic!("{other:?}"),
        }
        // Malformed lines are bad_command.
        match plan_background(&cmd("0006", "rm -rf /"), &store, true).unwrap() {
            BackgroundStep::Refuse(reason) => assert_eq!(reason, "bad_command"),
            other => panic!("{other:?}"),
        }
        // A command mode that does not match the session is refused.
        let mismatch = WireCommand {
            mode: Some("drive".to_string()),
            ..element_cmd("0007", "press #2", "t1", 2, Some(17))
        };
        match plan_background(&mismatch, &store, true).unwrap() {
            BackgroundStep::Refuse(reason) => {
                assert!(reason.contains("mode drive in a background session"), "{reason}")
            }
            other => panic!("{other:?}"),
        }
        // Element lines act through UIA.
        match plan_background(&element_cmd("0008", "press #2", "t1", 2, Some(17)), &store, true).unwrap() {
            BackgroundStep::Act { element, action } => {
                assert_eq!(element.n, Some(2));
                assert_eq!(action, AxAction::Press);
            }
            other => panic!("{other:?}"),
        }
        // Unbound session: acting lines get no_target_app.
        match plan_background(&element_cmd("0009", "press #2", "t1", 2, Some(17)), &store, false).unwrap() {
            BackgroundStep::Refuse(reason) => assert_eq!(reason, "no_target_app"),
            other => panic!("{other:?}"),
        }
        // Unknown table: stale_target.
        match plan_background(&element_cmd("0010", "press #2", "t9", 2, Some(17)), &store, true).unwrap() {
            BackgroundStep::Refuse(reason) => assert_eq!(reason, "stale_target"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_resting_label_drops_pending_commands() {
        // The rule the session router applies: on Listening/Paused the
        // pending queue is dropped (held input would be released too —
        // nothing is held in dry-run).
        let mut queue = CommandQueue::new();
        queue.push_batch(vec![cmd("0001", "click 1 2"), cmd("0002", "type \"x\"")]);
        let label = "Listening";
        if is_resting_label(label) {
            let dropped = queue.clear();
            assert_eq!(dropped, 2);
        }
        assert!(queue.is_empty());
        assert!(!is_resting_label("Thinking"));
    }

    // keep the json import used when the executor shapes are asserted
    #[allow(dead_code)]
    fn _shape_helper() -> serde_json::Value {
        json!({"via": "dry-run", "planned": ["click 1 2"]})
    }
}
