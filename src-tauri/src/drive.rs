//! Drive mode: real mouse and keyboard through Win32 `SendInput` (Sprint 4).
//!
//! Ported from upstream (same behaviour, tested there on every OS):
//! - `clients/windows/src/keys.rs` — key names to virtual-key codes, planned
//!   events to `INPUT` records, the 65536-unit absolute pointer mapping,
//!   Unicode typing as UTF-16 units with the 15 ms one-character-per-call
//!   pacing (public #939), the `drive` loop (batch splitting at sleeps,
//!   held tracking, blocked-post release, mid-line stop within one pause);
//! - `clients/core/src/plan.rs` — frame pixels to global points (`Mapping`),
//!   parsed lines to OS-neutral events (`PlannedEvent`), and `Held` (what the
//!   agent holds down: keys and mouse buttons, released on Esc×2, takeover,
//!   a failed post and `release all`).
//!
//! SendInput posts system input: it moves the user's pointer and goes to the
//! foreground window. That is exactly what drive mode is for — and why the
//! hooks (`hooks.rs`) watch for the user taking over and for Esc×2, and why
//! every record carries `EVENT_TAG` in `dwExtraInfo` so the agent's own
//! input is told apart from the user's.
//!
//! Pure logic first (no Win32 calls): tested on any OS. The Windows backend
//! (`SendInput`, layouts, the virtual screen) sits at the bottom behind
//! `cfg(target_os = "windows")`.

use crate::executor::{Button, Line};

// ── Win32 constants (values fixed by the platform) ──────────────────────────

pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
pub const KEYEVENTF_KEYUP: u32 = 0x0002;
pub const KEYEVENTF_UNICODE: u32 = 0x0004;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0D;
pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
pub const WHEEL_DELTA: i64 = 120;

/// Screenshot pixels per scroll line (the macOS client's
/// `EventPlan.scrollPxPerLine` and the Python planner's `SCROLL_PX_PER_LINE`).
pub const SCROLL_PX_PER_LINE: i64 = 40;
/// Lines per wheel notch (detent): the brain's `NOTCH_PX` of 120 px is three
/// lines of 40 px, and Windows and the X11 toolkits scroll three lines a notch.
pub const LINES_PER_NOTCH: i64 = 3;

/// Drive mode's pause between typed characters, in milliseconds (public
/// #939): one `SendInput` burst of KEYEVENTF_UNICODE records dropped and
/// repeated characters in Windows 11 Notepad; one character per call with a
/// ~15 ms pause was exact in 30 of 30 runs. The brain refuses a Windows
/// Drive `type` line over 1,000 characters, so a line takes at most about
/// 15 s, inside its 30 s wait for the command.
pub const TYPE_GAP_MS: u64 = 15;

/// Left and right Shift, Ctrl, Alt and Windows keys: input must not start
/// while the user holds one, or plain input would become a different
/// shortcut. Side-specific codes, so a key the agent itself holds (left
/// Ctrl for `hold control`) is told apart from the other side.
pub const MODIFIER_VKS: [u16; 8] = [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0x5B, 0x5C];

/// `dwExtraInfo` of every INPUT record the agent sends: the low-level hooks
/// see it and the arbiter ignores the agent's own input.
pub const EXTRA_INFO: usize = crate::hooks::EVENT_TAG as usize;

// ── planned events (OS-neutral, from a parsed line) ─────────────────────────

/// How the pixels of one frame map to global points (core `plan::Mapping`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    /// Area the frame shows, `[x, y, w, h]` in global points.
    pub region: [f64; 4],
    /// `[width, height]` of the frame in pixels.
    pub frame: [u32; 2],
}

impl Mapping {
    pub fn to_global(&self, px: i64, py: i64) -> Result<(f64, f64), String> {
        let [w, h] = self.frame;
        if px < 0 || py < 0 || px >= w as i64 || py >= h as i64 {
            return Err("bad_command: point outside the frame".into());
        }
        let sx = self.region[2] / w as f64;
        let sy = self.region[3] / h as f64;
        Ok((
            self.region[0] + (px as f64 + 0.5) * sx,
            self.region[1] + (py as f64 + 0.5) * sy,
        ))
    }
}

/// One OS-neutral event a parsed line steps to (core `plan::PlannedEvent`).
#[derive(Debug, Clone, PartialEq)]
pub enum PlannedEvent {
    MouseMove { x: f64, y: f64 },
    MouseDown { button: Button },
    MouseUp { button: Button },
    /// Wheel lines, positive up and left (the CGEvent sign, as the macOS
    /// client and the Python planner): `plan_line` turns the protocol's
    /// screenshot pixels (DY > 0 down, DX > 0 right) into these.
    Scroll { dx: i64, dy: i64 },
    KeyDown { key: String },
    KeyUp { key: String },
    /// Text typed as Unicode (no clipboard, no layout dependence).
    Unicode { text: String },
    Sleep { ms: u64 },
}

/// `hold mouse right` parses to the key `mouse_right`: that button.
pub fn mouse_button(key: &str) -> Option<Button> {
    match key {
        "mouse_left" => Some(Button::Left),
        "mouse_right" => Some(Button::Right),
        "mouse_middle" => Some(Button::Middle),
        _ => None,
    }
}

fn button_name(b: Button) -> &'static str {
    match b {
        Button::Left => "mouse_left",
        Button::Right => "mouse_right",
        Button::Middle => "mouse_middle",
    }
}

/// What the agent holds down after the events it posted (drive mode): keys
/// pressed and not released (`hold control`), and mouse buttons. The input
/// backend keeps one, leaves these out of the "user holds a modifier" check,
/// and lets go of all of them on Esc×2, takeover, a failed post and exit.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Held {
    keys: Vec<String>,
    buttons: Vec<Button>,
    /// Where the last posted move went, and where the first held button went
    /// down (global points): a stop lets go there.
    pointer: Option<(f64, f64)>,
    pressed_at: Option<(f64, f64)>,
}

impl Held {
    /// One event that went out (all of its OS records were accepted).
    pub fn apply(&mut self, e: &PlannedEvent) {
        match e {
            PlannedEvent::KeyDown { key } if !self.keys.contains(key) => self.keys.push(key.clone()),
            PlannedEvent::KeyUp { key } => self.keys.retain(|k| k != key),
            PlannedEvent::MouseMove { x, y } => self.pointer = Some((*x, *y)),
            PlannedEvent::MouseDown { button } if !self.buttons.contains(button) => {
                if self.buttons.is_empty() {
                    self.pressed_at = self.pointer;
                }
                self.buttons.push(*button)
            }
            PlannedEvent::MouseUp { button } => {
                self.buttons.retain(|b| b != button);
                if self.buttons.is_empty() {
                    self.pressed_at = None;
                }
            }
            _ => {}
        }
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }
    pub fn keys(&self) -> &[String] {
        &self.keys
    }
    /// Names for `computer.input.nack` `released` and `client.state` `held`
    /// (the macOS client's names: keys, then mouse_left and friends).
    pub fn names(&self) -> Vec<String> {
        self.keys
            .iter()
            .cloned()
            .chain(self.buttons.iter().map(|b| button_name(*b).to_string()))
            .collect()
    }
    /// Events that let go of everything: buttons up first, then keys up in
    /// the reverse order they went down.
    pub fn release_events(&self) -> Vec<PlannedEvent> {
        self.buttons
            .iter()
            .map(|b| PlannedEvent::MouseUp { button: *b })
            .chain(self.keys.iter().rev().map(|k| PlannedEvent::KeyUp { key: k.clone() }))
            .collect()
    }
    /// What a stop (Esc×2, takeover, a failed post, exit) lets go with: a
    /// held button first moves back to where it went down, since a button
    /// fires where it is released, then everything goes up as in
    /// `release_events`. A `release all` line uses `release_events`: it ends
    /// a drag where the pointer is.
    pub fn let_go_events(&self) -> Vec<PlannedEvent> {
        let back = match self.pressed_at {
            Some((x, y)) if !self.buttons.is_empty() => Some(PlannedEvent::MouseMove { x, y }),
            _ => None,
        };
        back.into_iter().chain(self.release_events()).collect()
    }
    pub fn clear(&mut self) {
        self.keys.clear();
        self.buttons.clear();
        self.pressed_at = None;
    }
}

/// Wheel lines for a scroll of `pixels` screenshot pixels, the planners'
/// rule: `-round(pixels / 40)` with Python's half-to-even rounding, and one
/// line the right way for any small non-zero distance. Positive lines move
/// up or left.
pub fn scroll_lines(pixels: i64) -> i64 {
    let lines = (pixels as f64 / SCROLL_PX_PER_LINE as f64).round_ties_even() as i64;
    if lines == 0 {
        -pixels.signum()
    } else {
        -lines
    }
}

/// One parsed line to the OS-neutral events it steps to (core `plan::plan`,
/// adapted to this client's grammar). Element lines (`#N`) act through UIA
/// instead and `open`/`copy` are not posted here: all plan to nothing.
pub fn plan_line(line: &Line, map: &Mapping) -> Result<Vec<PlannedEvent>, String> {
    use PlannedEvent::*;
    let at = |x, y| map.to_global(x, y).map(|(x, y)| MouseMove { x, y });
    let click = |button: Button, n: u32| {
        (0..n).flat_map(move |_| [MouseDown { button }, MouseUp { button }])
    };
    Ok(match line {
        Line::Move { x, y } => vec![at(*x, *y)?],
        Line::Click { x, y, button, count } => {
            std::iter::once(at(*x, *y)?).chain(click(*button, *count)).collect()
        }
        Line::Double { x, y } => std::iter::once(at(*x, *y)?).chain(click(Button::Left, 2)).collect(),
        Line::Drag { x1, y1, x2, y2 } => vec![
            at(*x1, *y1)?,
            MouseDown { button: Button::Left },
            at(*x2, *y2)?,
            MouseUp { button: Button::Left },
        ],
        Line::Scroll { x, y, dx, dy } => vec![
            at(*x, *y)?,
            Scroll {
                dx: scroll_lines(*dx),
                dy: scroll_lines(*dy),
            },
        ],
        Line::Type { text } => vec![Unicode { text: text.clone() }],
        Line::Press { keys } => keys
            .iter()
            .map(|k| KeyDown { key: k.clone() })
            .chain(keys.iter().rev().map(|k| KeyUp { key: k.clone() }))
            .collect(),
        Line::Hold { key } => vec![match mouse_button(key) {
            Some(button) => MouseDown { button },
            None => KeyDown { key: key.clone() },
        }],
        // `release all` lets go of what the input backend holds (the router).
        Line::Release { key } if key == "all" => vec![],
        Line::Release { key } => vec![match mouse_button(key) {
            Some(button) => MouseUp { button },
            None => KeyUp { key: key.clone() },
        }],
        Line::Wait { ms } => vec![Sleep { ms: *ms }],
        Line::PressElement { .. }
        | Line::TypeElement { .. }
        | Line::FocusElement { .. }
        | Line::Open { .. }
        | Line::Copy { .. }
        | Line::NoInput { .. } => vec![],
    })
}

// ── key names to virtual-key codes ──────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Vk {
    Code(u16),
    /// Punctuation: the code depends on the target window's keyboard layout
    /// (VkKeyScanExW). The real backend resolves it and must refuse a key
    /// that would need extra modifiers.
    NeedsLayout(char),
}

const NAMED: &[(&str, u16)] = &[
    ("delete", 0x08),
    ("backspace", 0x08),
    ("tab", 0x09),
    ("return", 0x0D),
    ("enter", 0x0D),
    ("capslock", 0x14),
    ("escape", 0x1B),
    ("esc", 0x1B),
    ("space", 0x20),
    ("pageup", 0x21),
    ("pagedown", 0x22),
    ("end", 0x23),
    ("home", 0x24),
    ("left", 0x25),
    ("up", 0x26),
    ("right", 0x27),
    ("down", 0x28),
    ("forwarddelete", 0x2E),
    ("help", 0x2F),
    ("cmd", 0x5B),
    ("win", 0x5B),
    ("rightcmd", 0x5C),
    ("shift", 0xA0),
    ("rightshift", 0xA1),
    ("control", 0xA2),
    ("ctrl", 0xA2),
    ("rightcontrol", 0xA3),
    ("option", 0xA4),
    ("alt", 0xA4),
    ("rightoption", 0xA5),
    ("mute", 0xAD),
    ("volumedown", 0xAE),
    ("volumeup", 0xAF),
];

const EXTENDED: &[&str] = &[
    "pageup",
    "pagedown",
    "end",
    "home",
    "left",
    "up",
    "right",
    "down",
    "forwarddelete",
    "cmd",
    "win",
    "rightcmd",
    "rightcontrol",
    "rightoption",
    "mute",
    "volumedown",
    "volumeup",
];

pub fn virtual_key(key: &str) -> Result<Vk, String> {
    let k = key.to_ascii_lowercase();
    if let Some((_, vk)) = NAMED.iter().find(|(n, _)| *n == k) {
        return Ok(Vk::Code(*vk));
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
        if (1..=12).contains(&n) {
            return Ok(Vk::Code(0x70 + n - 1));
        }
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Ok(Vk::Code(c.to_ascii_uppercase() as u16)),
        (Some(c), None) => Ok(Vk::NeedsLayout(c)),
        _ => Err(format!("unsupported Windows key: {key}")),
    }
}

/// The virtual keys of the extended keys (navigation cluster, Win and the
/// right-side modifiers), for messages built from a code.
pub const EXTENDED_VKS: [u16; 16] = [
    0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2E, 0x5B, 0x5C, 0xA3, 0xA5, 0xAD, 0xAE, 0xAF,
];

pub fn is_extended(key: &str) -> bool {
    EXTENDED.contains(&key.to_ascii_lowercase().as_str())
}

/// A global pixel to SendInput's 0..65535 absolute space over the virtual
/// desktop (`origin`, `size` from SM_X/YVIRTUALSCREEN, SM_CX/CYVIRTUALSCREEN),
/// aiming inside the target pixel.
pub fn absolute(point: f64, origin: i32, size: i32) -> Result<i32, String> {
    let pixel = point.floor() as i64 - origin as i64;
    if !(0 < size && size <= 65536 && 0 <= pixel && pixel < size as i64) {
        return Err("pointer outside the addressable Windows desktop".into());
    }
    Ok((((pixel as f64 + 0.5) * 65536.0 / size as f64) - 0.5).ceil() as i32)
}

/// One piece of typed text: a virtual key, or a UTF-16 unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typed {
    Key(u16),
    Unit(u16),
}

pub fn utf16_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// Typed text as Windows should receive it: line breaks as VK_RETURN (CRLF
/// is one) and tabs as VK_TAB, since most controls ignore a raw LF or TAB
/// unit; every other character as its UTF-16 units, surrogate pairs included.
pub fn typed(text: &str) -> Vec<Typed> {
    let mut out = Vec::new();
    let mut buf = [0u16; 2];
    for ch in text.replace("\r\n", "\n").chars() {
        match ch {
            '\n' | '\r' => out.push(Typed::Key(VK_RETURN)),
            '\t' => out.push(Typed::Key(VK_TAB)),
            _ => out.extend(ch.encode_utf16(&mut buf).iter().map(|&u| Typed::Unit(u))),
        }
    }
    out
}

/// Wheel units for a count of scroll lines (positive up or left): a notch of
/// `WHEEL_DELTA` is three lines, so a line is 40 units. None past the signed
/// 16-bit range a wheel record carries.
pub fn wheel_units(lines: i64) -> Option<i16> {
    lines
        .checked_mul(WHEEL_DELTA / LINES_PER_NOTCH)
        .and_then(|units| i16::try_from(units).ok())
}

/// Drive mode types one character per SendInput call, with TYPE_GAP_MS
/// between characters: each `Unicode` event becomes one event per character
/// with a pause between them, and `drive` sends each run between pauses as
/// its own call. The flags say which sleeps are those pauses (`drive` checks
/// for a stop there). A character is never split (a surrogate pair stays in
/// one call), and CR LF stays one Return, as `typed` sends it.
pub fn pace_typing(events: &[PlannedEvent]) -> (Vec<PlannedEvent>, Vec<bool>) {
    let mut out = Vec::with_capacity(events.len());
    let mut gap = Vec::with_capacity(events.len());
    for e in events {
        let PlannedEvent::Unicode { text } = e else {
            out.push(e.clone());
            gap.push(false);
            continue;
        };
        let text = text.replace("\r\n", "\n");
        for (i, ch) in text.chars().enumerate() {
            if i > 0 {
                out.push(PlannedEvent::Sleep { ms: TYPE_GAP_MS });
                gap.push(true);
            }
            out.push(PlannedEvent::Unicode { text: ch.to_string() });
            gap.push(false);
        }
    }
    (out, gap)
}

/// What drive mode checks before each typed character after the first
/// (#939 review): a 2,000-character line types for seconds, and Esc twice,
/// a takeover, held modifiers and the window in front are otherwise only
/// looked at between commands. Any change stops the line.
pub struct TypingWatch<'a> {
    /// A count of user input the hooks saw (key or button down, scroll);
    /// any change since the line began stops it, and so does `u64::MAX`,
    /// which the caller reports when the hooks are lost.
    pub user_input: &'a dyn Fn() -> u64,
    /// `modifier_guard` for the keys held now, given what the agent holds.
    pub modifiers: &'a dyn Fn(&Held) -> Result<(), String>,
    /// The window in front now.
    pub front: &'a dyn Fn() -> isize,
    /// Private mode: whether that window is the bound app's (always true otherwise).
    pub on_target: &'a dyn Fn(isize) -> bool,
    input_at_start: u64,
    window: Option<isize>,
}

impl<'a> TypingWatch<'a> {
    /// Takes the user-input count now: create it before the batch is sent.
    pub fn new(
        user_input: &'a dyn Fn() -> u64,
        modifiers: &'a dyn Fn(&Held) -> Result<(), String>,
        front: &'a dyn Fn() -> isize,
        on_target: &'a dyn Fn(isize) -> bool,
    ) -> Self {
        TypingWatch {
            user_input,
            modifiers,
            front,
            on_target,
            input_at_start: user_input(),
            window: None,
        }
    }

    /// Ok while typing may go on. The window in front is taken at the first
    /// check, after the line's first character, so a click earlier in the
    /// same batch may still bring a window forward.
    pub fn check(&mut self, held: &Held) -> Result<(), String> {
        let input = (self.user_input)();
        if input == u64::MAX {
            return Err("interrupted: the input hooks are lost".into());
        }
        if input != self.input_at_start {
            return Err("interrupted: user input while typing".into());
        }
        (self.modifiers)(held)?;
        let now = (self.front)();
        if !(self.on_target)(now) {
            return Err("off_target_window: the target app is no longer in front".into());
        }
        match self.window {
            None => self.window = Some(now),
            Some(w) if w != now => {
                return Err("off_target_window: another window came to the front while typing".into());
            }
            Some(_) => {}
        }
        Ok(())
    }
}

/// One SendInput INPUT record, before it becomes the Win32 struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Mouse { dx: i32, dy: i32, data: i32, flags: u32 },
    Key { vk: u16, scan: u16, flags: u32 },
    Sleep { ms: u64 },
}

/// The virtual desktop: `[x, y, width, height]` in physical pixels.
pub type VirtualScreen = [i32; 4];

fn buttons(b: Button) -> (u32, u32) {
    match b {
        Button::Left => (0x0002, 0x0004),
        Button::Right => (0x0008, 0x0010),
        Button::Middle => (0x0020, 0x0040),
    }
}

/// Drive mode never starts while the user holds Shift, Ctrl, Alt or Win:
/// plain agent input would combine with it into another shortcut. `is_down`
/// answers GetAsyncKeyState's high bit for a virtual key, which also reports
/// keys the agent injected; `agent_holds` are those ([`held_vks`]) and are
/// left out.
pub fn modifier_guard(is_down: &dyn Fn(u16) -> bool, agent_holds: &[u16]) -> Result<(), String> {
    if MODIFIER_VKS.iter().any(|vk| !agent_holds.contains(vk) && is_down(*vk)) {
        return Err("bad_command: release Shift, Ctrl, Alt and Win before Freefall types".into());
    }
    Ok(())
}

/// The virtual keys of the keys the agent holds.
pub fn held_vks(held: &Held) -> Vec<u16> {
    held.keys()
        .iter()
        .filter_map(|k| match virtual_key(k) {
            Ok(Vk::Code(vk)) => Some(vk),
            _ => None,
        })
        .collect()
}

/// Private mode in drive: every point the pointer moves to, presses or
/// scrolls at must be on the bound app's own window (`on_target`, from
/// WindowFromPoint), and keys go out only while that app is in front
/// (`keys_on_target`). Checked for the whole batch before anything is sent.
/// Releasing (key up, button up) is always allowed. `cursor` is where the
/// pointer is now.
pub fn require_on_target(
    events: &[PlannedEvent],
    cursor: (f64, f64),
    on_target: &dyn Fn(f64, f64) -> bool,
    keys_on_target: bool,
) -> Result<(), String> {
    let mut at = cursor;
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => {
                at = (*x, *y);
                if !on_target(*x, *y) {
                    return Err("off_target_window".into());
                }
            }
            PlannedEvent::MouseDown { .. } | PlannedEvent::Scroll { .. } if !on_target(at.0, at.1) => {
                return Err("off_target_window".into());
            }
            PlannedEvent::KeyDown { .. } | PlannedEvent::Unicode { .. } if !keys_on_target => {
                return Err("off_target_window: the target app is not in front".into());
            }
            _ => {}
        }
    }
    Ok(())
}

/// Drive mode, pure. Plans every event's records first (an unknown key
/// refuses the whole batch before anything is sent), then sends them in
/// SendInput batches split at sleeps. `send` returns how many records
/// Windows accepted. `held` follows each event whose records all went out.
/// When Windows cuts a batch short (UIPI, a secure desktop), it lets go of
/// everything the agent holds, including a key left down in the middle of
/// an event (a Unicode character), and returns an error. Typed text goes one
/// character per call (`pace_typing`, public #939). Each pause between typed
/// characters goes through `pause`, which sleeps and then checks that typing
/// may go on (`TypingWatch`); when it says no, everything held is let go and
/// the error is returned, so a stop lands within one pause.
#[allow(clippy::too_many_arguments)]
pub fn drive(
    events: &[PlannedEvent],
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
    held: &mut Held,
    send: &mut dyn FnMut(&[Record]) -> usize,
    sleep: &mut dyn FnMut(u64),
    pause: &mut dyn FnMut(u64, &Held) -> Result<(), String>,
) -> Result<(), String> {
    let (paced, gaps) = pace_typing(events);
    let events = &paced[..];
    let per_event: Vec<Vec<Record>> = events
        .iter()
        .map(|e| records_with(std::slice::from_ref(e), screen, layout))
        .collect::<Result<_, _>>()?;
    let mut i = 0;
    while i < events.len() {
        if let PlannedEvent::Sleep { ms } = events[i] {
            if !gaps[i] {
                sleep(ms);
            } else if let Err(e) = pause(ms, held) {
                let release = release_records(held, screen, layout);
                held.clear();
                if !release.is_empty() {
                    send(&release);
                }
                return Err(e);
            }
            i += 1;
            continue;
        }
        let end = (i..events.len())
            .find(|&k| matches!(events[k], PlannedEvent::Sleep { .. }))
            .unwrap_or(events.len());
        let batch: Vec<Record> = per_event[i..end].iter().flatten().cloned().collect();
        let sent = if batch.is_empty() {
            0
        } else {
            send(&batch).min(batch.len())
        };
        let mut left = sent;
        let mut dangling = Vec::new();
        for k in i..end {
            let n = per_event[k].len();
            if left >= n {
                held.apply(&events[k]);
                left -= n;
            } else {
                dangling = ups_for(&per_event[k][..left]);
                break;
            }
        }
        if sent < batch.len() {
            let mut release = dangling;
            release.extend(release_records(held, screen, layout));
            held.clear();
            if !release.is_empty() {
                send(&release);
            }
            return Err("input: SendInput was blocked part way (UIPI or a secure desktop); held keys released".into());
        }
        i = end;
    }
    Ok(())
}

/// The keyboard layout the keys still held went down with. They go up with
/// it too: by then another window, with another layout, may be in front,
/// where a punctuation key (`hold ;`) maps to another key or to none, so the
/// held key would stay down. `L` is the platform's layout handle.
#[derive(Debug, Default)]
pub struct HeldLayout<L>(Option<L>);

impl<L: Copy> HeldLayout<L> {
    /// The layout for a batch: the held keys' while any are held, else `front`.
    pub fn for_batch(&self, front: L) -> L {
        self.0.unwrap_or(front)
    }

    /// After a batch sent with `used`: kept while keys stay held, forgotten
    /// once none do.
    pub fn after_batch(&mut self, held: &Held, used: L) {
        self.0 = (!held.is_empty()).then_some(used);
    }

    /// The layout to let every held key go with; forgotten afterwards.
    pub fn for_release(&mut self, front: L) -> L {
        self.0.take().unwrap_or(front)
    }
}

/// Records that let go of everything in `held`.
pub fn release_records(
    held: &Held,
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
) -> Vec<Record> {
    records_each(&held.release_events(), screen, layout)
}

/// Records a stop lets go with: a held button moves back to where it went
/// down first (`Held::let_go_events`).
pub fn let_go_records(
    held: &Held,
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
) -> Vec<Record> {
    records_each(&held.let_go_events(), screen, layout)
}

fn records_each(
    events: &[PlannedEvent],
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
) -> Vec<Record> {
    events
        .iter()
        .filter_map(|e| records_with(std::slice::from_ref(e), screen, layout).ok())
        .flatten()
        .collect()
}

/// Key-up and button-up records for what a cut-short prefix left down.
fn ups_for(prefix: &[Record]) -> Vec<Record> {
    let mut down: Vec<Record> = Vec::new();
    for r in prefix {
        match *r {
            Record::Key { vk, scan, flags } if flags & KEYEVENTF_KEYUP == 0 => {
                down.push(Record::Key { vk, scan, flags })
            }
            Record::Key { vk, scan, .. } => {
                down.retain(|d| !matches!(*d, Record::Key { vk: v, scan: s, .. } if v == vk && s == scan))
            }
            Record::Mouse { flags, .. } => {
                for (dn, up) in [(0x0002, 0x0004), (0x0008, 0x0010), (0x0020, 0x0040)] {
                    if flags & dn != 0 {
                        down.push(Record::Mouse {
                            dx: 0,
                            dy: 0,
                            data: 0,
                            flags: up,
                        });
                    }
                    if flags & up != 0 {
                        down.retain(|d| !matches!(*d, Record::Mouse { flags: f, .. } if f == up));
                    }
                }
            }
            Record::Sleep { .. } => {}
        }
    }
    down.into_iter()
        .rev()
        .map(|r| match r {
            Record::Key { vk, scan, flags } => Record::Key {
                vk,
                scan,
                flags: flags | KEYEVENTF_KEYUP,
            },
            other => other,
        })
        .collect()
}

/// A VkKeyScanExW result for `c` (low byte the virtual key, high byte the
/// shift state; -1 when the layout has no key for it) to a virtual key.
/// Keys that need Shift, Ctrl or Alt on this layout are refused: the plan
/// presses exactly the keys it names.
pub fn layout_vk(c: char, scan: i16) -> Result<u16, String> {
    if scan == -1 {
        return Err(format!("key {c:?} is not on the target's keyboard layout"));
    }
    let [vk, shift] = (scan as u16).to_le_bytes();
    if shift & 0x07 != 0 {
        return Err(format!(
            "key {c:?} needs a modifier on the target's keyboard layout; use type \"{c}\""
        ));
    }
    Ok(vk as u16)
}

/// Planned events to SendInput records. Keys that need the target's layout
/// are refused here; the real backend resolves them first.
pub fn records(events: &[PlannedEvent], screen: VirtualScreen) -> Result<Vec<Record>, String> {
    records_with(events, screen, &|_| None)
}

/// [`records`] with a keyboard layout: `layout` answers VkKeyScanExW for a
/// punctuation key on the target's layout (None: no layout, refuse).
pub fn records_with(
    events: &[PlannedEvent],
    screen: VirtualScreen,
    layout: &dyn Fn(char) -> Option<i16>,
) -> Result<Vec<Record>, String> {
    let mut out = Vec::new();
    for e in events {
        match e {
            PlannedEvent::MouseMove { x, y } => out.push(Record::Mouse {
                dx: absolute(*x, screen[0], screen[2])?,
                dy: absolute(*y, screen[1], screen[3])?,
                data: 0,
                flags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            }),
            PlannedEvent::MouseDown { button } => out.push(Record::Mouse {
                dx: 0,
                dy: 0,
                data: 0,
                flags: buttons(*button).0,
            }),
            PlannedEvent::MouseUp { button } => out.push(Record::Mouse {
                dx: 0,
                dy: 0,
                data: 0,
                flags: buttons(*button).1,
            }),
            PlannedEvent::Scroll { dx, dy } => {
                // Lines are positive up or left; positive wheel deltas scroll
                // up or right, so the horizontal sign flips. Checked: a huge
                // or i64::MIN distance is refused, never overflowed.
                let (Some(up), Some(left)) = (wheel_units(*dy), wheel_units(*dx)) else {
                    return Err("scroll distance exceeds the Windows wheel range".into());
                };
                for (flags, data) in [
                    (MOUSEEVENTF_WHEEL, i32::from(up)),
                    (MOUSEEVENTF_HWHEEL, -i32::from(left)),
                ] {
                    if data != 0 {
                        out.push(Record::Mouse {
                            dx: 0,
                            dy: 0,
                            data,
                            flags,
                        });
                    }
                }
            }
            PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                let vk = match virtual_key(key)? {
                    Vk::Code(vk) => vk,
                    Vk::NeedsLayout(c) => match layout(c) {
                        Some(scan) => layout_vk(c, scan)?,
                        None => return Err(format!("key {c:?} needs the target's keyboard layout")),
                    },
                };
                let mut flags = if is_extended(key) { KEYEVENTF_EXTENDEDKEY } else { 0 };
                if matches!(e, PlannedEvent::KeyUp { .. }) {
                    flags |= KEYEVENTF_KEYUP;
                }
                out.push(Record::Key { vk, scan: 0, flags });
            }
            PlannedEvent::Unicode { text } => {
                // UTF-16 units straight to the window: the clipboard and the
                // user's layout stay untouched; surrogate pairs included.
                // Line breaks and tabs go as Return and Tab keys (keys::typed).
                for piece in typed(text) {
                    let (vk, scan, flags) = match piece {
                        Typed::Key(vk) => (vk, 0, 0),
                        Typed::Unit(unit) => (0, unit, KEYEVENTF_UNICODE),
                    };
                    out.push(Record::Key { vk, scan, flags });
                    out.push(Record::Key {
                        vk,
                        scan,
                        flags: flags | KEYEVENTF_KEYUP,
                    });
                }
            }
            PlannedEvent::Sleep { ms } => out.push(Record::Sleep { ms: *ms }),
        }
    }
    Ok(out)
}

// ── Windows backend (SendInput, ported from upstream win/input.rs) ──────────

#[cfg(target_os = "windows")]
mod win_backend {
    use super::{
        drive, held_vks, let_go_records, modifier_guard, require_on_target, release_records, Held,
        HeldLayout, PlannedEvent, Record, TypingWatch, VirtualScreen, EXTRA_INFO,
    };
    use crate::winlist::TargetBinding;
    use std::time::Duration;
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
        KEYBD_EVENT_FLAGS, KEYBDINPUT, MOUSE_EVENT_FLAGS, MOUSEINPUT, SendInput, VIRTUAL_KEY, VkKeyScanExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WindowFromPoint,
    };

    /// The window is the bound instance's (same pid, same start time).
    fn owned_by(h: HWND, target: TargetBinding) -> bool {
        !h.0.is_null()
            && crate::winlist::win32::pid_of(h) == target.pid
            && crate::winlist::win32::start_time(target.pid) == Some(target.start_time)
    }

    fn input(r: &Record) -> Option<INPUT> {
        Some(match *r {
            Record::Mouse { dx, dy, data, flags } => INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: data as u32,
                        dwFlags: MOUSE_EVENT_FLAGS(flags),
                        time: 0,
                        dwExtraInfo: EXTRA_INFO,
                    },
                },
            },
            Record::Key { vk, scan, flags } => INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: scan,
                        dwFlags: KEYBD_EVENT_FLAGS(flags),
                        time: 0,
                        dwExtraInfo: EXTRA_INFO,
                    },
                },
            },
            Record::Sleep { .. } => return None,
        })
    }

    /// One SendInput call; returns how many records Windows accepted.
    fn send(records: &[Record]) -> usize {
        let inputs: Vec<INPUT> = records.iter().filter_map(input).collect();
        if inputs.is_empty() {
            return records.len();
        }
        // SAFETY: a slice of fully initialized INPUT records.
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) as usize }
    }

    /// The virtual screen and the foreground thread's keyboard layout.
    fn screen_and_layout() -> (VirtualScreen, HKL) {
        // SAFETY: system metrics and the foreground thread's layout are plain reads.
        unsafe {
            let screen = [
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            ];
            let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
            (screen, GetKeyboardLayout(thread))
        }
    }

    fn layout_fn(layout: HKL) -> impl Fn(char) -> Option<i16> {
        move |c| {
            let mut units = [0u16; 2];
            // SAFETY: VkKeyScanExW is a pure lookup in the layout.
            (c.encode_utf16(&mut units).len() == 1).then(|| unsafe { VkKeyScanExW(units[0], layout) })
        }
    }

    /// A layout handle carried as a usize (Send) back to an HKL: layout
    /// handles are valid process-wide, so the round trip is sound.
    fn hkll(layout: usize) -> HKL {
        HKL(layout as *mut std::ffi::c_void)
    }

    type Records = fn(&Held, VirtualScreen, &dyn Fn(char) -> Option<i16>) -> Vec<Record>;

    /// Holds what the agent holds down in drive mode, so the modifier guard
    /// skips it and `release_all` / `let_go` let go of it. Send: the layout
    /// handle is carried as a usize (a layout handle is valid process-wide).
    #[derive(Default)]
    pub struct DriveBackend {
        held: Held,
        held_layout: HeldLayout<usize>,
    }

    impl DriveBackend {
        pub fn new() -> Self {
            Self::default()
        }

        /// Post one batch of planned events through SendInput (drive mode).
        /// `target` (Private mode) keeps the pointer and the keys on the
        /// bound app. Returns the `observed.via` ("hid-events").
        pub fn post(
            &mut self,
            events: &[PlannedEvent],
            target: Option<TargetBinding>,
        ) -> Result<&'static str, String> {
            // SAFETY: GetAsyncKeyState only reads key state.
            modifier_guard(
                &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
                &held_vks(&self.held),
            )?;
            if let Some(target) = target {
                // Private mode: the pointer and the keys stay on the bound
                // app, as in background mode. Checked before anything is sent.
                let mut cursor = POINT::default();
                // SAFETY: plain reads; results are checked before use.
                let (cursor, front) = unsafe {
                    let _ = GetCursorPos(&mut cursor);
                    (cursor, GetForegroundWindow())
                };
                let on_target = |x: f64, y: f64| {
                    // SAFETY: a plain query; the window is checked against the target.
                    owned_by(
                        unsafe { WindowFromPoint(POINT { x: x.floor() as i32, y: y.floor() as i32 }) },
                        target,
                    )
                };
                require_on_target(events, (cursor.x as f64, cursor.y as f64), &on_target, owned_by(front, target))?;
            }
            let (screen, front_layout) = screen_and_layout();
            let layout = self.held_layout.for_batch(front_layout.0 as usize);
            // Checked again before each typed character after the first
            // (#939 review): Esc, a takeover, a held modifier or another
            // window in front stops the line within one pause.
            let user_input = crate::hooks::user_input_count;
            // SAFETY: GetAsyncKeyState only reads key state.
            let modifiers =
                |held: &Held| modifier_guard(&|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0, &held_vks(held));
            // SAFETY: a plain read.
            let front = || unsafe { GetForegroundWindow() }.0 as isize;
            let on_target = |w: isize| target.is_none_or(|t| owned_by(HWND(w as *mut _), t));
            let mut watch = TypingWatch::new(&user_input, &modifiers, &front, &on_target);
            let layout_fn = layout_fn(hkll(layout));
            let driven = drive(
                events,
                screen,
                &layout_fn,
                &mut self.held,
                &mut send,
                &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
                &mut |ms, held| {
                    std::thread::sleep(Duration::from_millis(ms));
                    watch.check(held)
                },
            );
            self.held_layout.after_batch(&self.held, layout);
            driven?;
            Ok("hid-events")
        }

        pub fn held(&self) -> Vec<String> {
            self.held.names()
        }

        /// `release all`: let go of everything, ending a drag where the
        /// pointer is. Returns the names released.
        pub fn release_all(&mut self) -> Result<Vec<String>, String> {
            self.release_with(release_records)
        }

        /// A stop (Esc×2, takeover, a failed post, exit): a held button moves
        /// back to where it went down first, then everything goes up.
        pub fn let_go(&mut self) -> Result<Vec<String>, String> {
            self.release_with(let_go_records)
        }

        fn release_with(&mut self, records_for: Records) -> Result<Vec<String>, String> {
            if self.held.is_empty() {
                return Ok(Vec::new());
            }
            let names = self.held.names();
            let (screen, front_layout) = screen_and_layout();
            let layout = self.held_layout.for_release(front_layout.0 as usize);
            let layout_fn = layout_fn(hkll(layout));
            let records = records_for(&self.held, screen, &layout_fn);
            // Forget them either way: retrying a blocked release would only repeat.
            self.held.clear();
            if send(&records) < records.len() {
                return Err(format!("input: Windows blocked releasing {}", names.join(", ")));
            }
            Ok(names)
        }
    }
}

#[cfg(target_os = "windows")]
pub use win_backend::DriveBackend;

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::parse;

    // ── key names ──────────────────────────────────────────────────────────

    #[test]
    fn named_letters_function_and_layout_keys() {
        assert_eq!(virtual_key("return").unwrap(), Vk::Code(0x0D));
        assert_eq!(virtual_key("cmd").unwrap(), Vk::Code(0x5B));
        assert_eq!(virtual_key("a").unwrap(), Vk::Code(0x41));
        assert_eq!(virtual_key("7").unwrap(), Vk::Code(0x37));
        assert_eq!(virtual_key("F12").unwrap(), Vk::Code(0x7B));
        assert_eq!(virtual_key(";").unwrap(), Vk::NeedsLayout(';'));
        assert!(virtual_key("f13").is_err());
        assert!(virtual_key("hyper").is_err());
        assert!(is_extended("left") && !is_extended("a"));
        for k in ["pageup", "left", "win", "rightcontrol", "volumeup"] {
            let Vk::Code(vk) = virtual_key(k).unwrap() else {
                panic!("{k}")
            };
            assert!(EXTENDED_VKS.contains(&vk), "{k} {vk:#x}");
        }
    }

    #[test]
    fn absolute_mapping_hits_the_pixel_and_refuses_outside() {
        assert_eq!(absolute(0.0, 0, 1920).unwrap(), 17);
        assert_eq!(absolute(1919.9, 0, 1920).unwrap(), 65519);
        assert_eq!(absolute(-1920.0, -1920, 3840).unwrap(), 9);
        assert!(absolute(1920.0, 0, 1920).is_err());
        assert!(absolute(-1.0, 0, 1920).is_err());
        assert!(absolute(0.0, 0, 70000).is_err());
    }

    #[test]
    fn typed_text_maps_newlines_and_tabs_to_keys() {
        use Typed::{Key, Unit};
        // CRLF is one Return; a tab is VK_TAB; everything else UTF-16 units.
        assert_eq!(
            typed("a\r\nb\té"),
            vec![
                Unit('a' as u16),
                Key(VK_RETURN),
                Unit('b' as u16),
                Key(VK_TAB),
                Unit(0xE9),
            ]
        );
        // A surrogate pair stays two units of one character.
        assert_eq!(typed("😀").len(), 2);
        assert_eq!(utf16_units("ab"), vec!['a' as u16, 'b' as u16]);
    }

    #[test]
    fn wheel_units_are_lines_not_pixels() {
        assert_eq!(wheel_units(0), Some(0));
        assert_eq!(wheel_units(1), Some(40));
        assert_eq!(wheel_units(-3), Some(-120));
        assert_eq!(wheel_units(819), Some(32760));
        assert_eq!(wheel_units(820), None, "past the signed 16-bit range");
        assert_eq!(wheel_units(i64::MAX), None, "never overflowed");
        assert_eq!(wheel_units(i64::MIN), None);
    }

    #[test]
    fn scroll_pixels_become_signed_lines_like_the_other_planners() {
        // Public #322: the protocol's DX/DY are screenshot pixels (DY > 0
        // down), and every client wants wheel lines, positive up and left.
        for (dx, dy, lines_x, lines_y) in [
            (0, 360, 0, -9), // "scroll down": three notches of 120 px
            (120, -5, -3, 1),
            (-1, 0, 1, 0),
            (59, -60, -1, 2),
            (100, -100, -2, 2), // half lines round to even, as in the Python planner
        ] {
            assert_eq!((scroll_lines(dx), scroll_lines(dy)), (lines_x, lines_y), "{dx} {dy}");
        }
        assert_eq!(scroll_lines(0), 0);
        assert!(scroll_lines(i64::MIN) > 0);
        assert!(scroll_lines(i64::MAX) < 0);
    }

    // ── records ────────────────────────────────────────────────────────────

    const SCREEN: VirtualScreen = [0, 0, 1920, 1080];

    fn no_layout(_: char) -> Option<i16> {
        None
    }

    #[test]
    fn records_for_a_click_a_combo_text_and_scroll() {
        let ev = |e| vec![e];
        let r = records(&ev(PlannedEvent::MouseMove { x: 960.0, y: 540.0 }), SCREEN).unwrap();
        assert_eq!(
            r,
            vec![Record::Mouse {
                dx: 32785,
                dy: 32798,
                data: 0,
                flags: 0xC001
            }]
        );
        let r = records(
            &[
                PlannedEvent::KeyDown { key: "control".into() },
                PlannedEvent::KeyUp { key: "right".into() },
            ],
            SCREEN,
        )
        .unwrap();
        assert_eq!(
            r,
            vec![
                Record::Key { vk: 0xA2, scan: 0, flags: 0 },
                Record::Key { vk: 0x27, scan: 0, flags: 3 },
            ]
        );
        let r = records(&ev(PlannedEvent::Unicode { text: "é😀".into() }), SCREEN).unwrap();
        assert_eq!(r.len(), 6, "one BMP unit plus a surrogate pair, down and up each");
        // Lines, positive up and left: 2 lines down, 1 line right.
        let r = records(&ev(PlannedEvent::Scroll { dx: -1, dy: -2 }), SCREEN).unwrap();
        assert_eq!(
            r,
            vec![
                Record::Mouse { dx: 0, dy: 0, data: -80, flags: MOUSEEVENTF_WHEEL },
                Record::Mouse { dx: 0, dy: 0, data: 40, flags: MOUSEEVENTF_HWHEEL },
            ]
        );
        assert!(records(&ev(PlannedEvent::Scroll { dx: 0, dy: 820 }), SCREEN).is_err());
        for (dx, dy) in [(i64::MAX, 0), (0, i64::MIN), (i64::MIN, i64::MIN), (i64::MAX / 100, 1)] {
            assert!(records(&ev(PlannedEvent::Scroll { dx, dy }), SCREEN).is_err(), "{dx} {dy}");
        }
        assert!(records(&ev(PlannedEvent::KeyDown { key: ";".into() }), SCREEN).is_err());
    }

    #[test]
    fn layout_keys_resolve_without_extra_modifiers() {
        // US layout: ';' is VK_OEM_1 (0xBA) unshifted; ':' needs Shift (0x01BA).
        assert_eq!(layout_vk(';', 0x00BA).unwrap(), 0xBA);
        assert!(layout_vk(':', 0x01BA).is_err());
        assert!(layout_vk('@', 0x0632).is_err(), "AltGr (ctrl+alt) refused");
        assert!(layout_vk('§', -1).is_err());
        let us = |c: char| Some(if c == ';' { 0x00BA } else { 0x01BA });
        let r = records_with(&[PlannedEvent::KeyDown { key: ";".into() }], SCREEN, &us).unwrap();
        assert_eq!(r, vec![Record::Key { vk: 0xBA, scan: 0, flags: 0 }]);
        assert!(records_with(&[PlannedEvent::KeyDown { key: ":".into() }], SCREEN, &us).is_err());
    }

    #[test]
    fn modifier_guard_refuses_while_the_user_holds_one() {
        assert!(modifier_guard(&|_| false, &[]).is_ok());
        assert!(modifier_guard(&|vk| vk == 0xA2, &[]).is_err(), "left ctrl held");
        assert!(modifier_guard(&|vk| vk == 0xA3, &[]).is_err(), "right ctrl held");
        assert!(modifier_guard(&|vk| vk == 0x5C, &[]).is_err(), "right win held");
        assert!(modifier_guard(&|vk| vk == 0x41, &[]).is_ok(), "a letter is not a modifier");
        assert_eq!(EXTRA_INFO as i64, crate::hooks::EVENT_TAG);
    }

    #[test]
    fn keys_the_agent_holds_are_left_out_of_the_guard() {
        // `hold control` went out: GetAsyncKeyState now reports left ctrl down.
        let mut held = Held::default();
        held.apply(&PlannedEvent::KeyDown { key: "control".into() });
        let agent = held_vks(&held);
        assert_eq!(agent, vec![0xA2]);
        let left_ctrl_down = |vk: u16| vk == 0xA2;
        assert!(modifier_guard(&left_ctrl_down, &agent).is_ok(), "the agent's own hold does not block it");
        // The user holding the other ctrl, or shift, still blocks.
        assert!(modifier_guard(&|vk| vk == 0xA2 || vk == 0xA3, &agent).is_err());
        assert!(modifier_guard(&|vk| vk == 0xA2 || vk == 0xA0, &agent).is_err());
    }

    // ── planning: line -> events -> records (the task's four sequences) ────

    const MAP: Mapping = Mapping {
        region: [100.0, 50.0, 640.0, 400.0],
        frame: [1280, 800],
    };

    #[test]
    fn maps_frame_pixels_into_the_region() {
        assert_eq!(MAP.to_global(0, 0).unwrap(), (100.25, 50.25));
        assert_eq!(MAP.to_global(1279, 799).unwrap(), (739.75, 449.75));
        assert!(MAP.to_global(1280, 0).is_err());
        assert!(MAP.to_global(-1, 0).is_err());
    }

    #[test]
    fn click_line_produces_move_press_release() {
        let events = plan_line(&parse("click 640 360").unwrap(), &MAP).unwrap();
        let (x, y) = MAP.to_global(640, 360).unwrap();
        assert_eq!(
            events,
            vec![
                PlannedEvent::MouseMove { x, y },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        );
        let records = records(&events, [0, 0, 1920, 1080]).unwrap();
        assert_eq!(records.len(), 3, "one move, one press, one release");
        assert!(matches!(records[0], Record::Mouse { flags: 0xC001, .. }));
        assert!(matches!(records[1], Record::Mouse { flags: 0x0002, .. }), "left down");
        assert!(matches!(records[2], Record::Mouse { flags: 0x0004, .. }), "left up");
    }

    #[test]
    fn press_ctrl_c_produces_the_combo_in_order() {
        let events = plan_line(&parse("press ctrl+c").unwrap(), &MAP).unwrap();
        assert_eq!(
            events,
            vec![
                PlannedEvent::KeyDown { key: "ctrl".into() },
                PlannedEvent::KeyDown { key: "c".into() },
                PlannedEvent::KeyUp { key: "c".into() },
                PlannedEvent::KeyUp { key: "ctrl".into() },
            ]
        );
        let records = records(&events, SCREEN).unwrap();
        assert_eq!(
            records,
            vec![
                Record::Key { vk: 0xA2, scan: 0, flags: 0 }, // ctrl down
                Record::Key { vk: 0x43, scan: 0, flags: 0 }, // c down
                Record::Key { vk: 0x43, scan: 0, flags: KEYEVENTF_KEYUP }, // c up
                Record::Key { vk: 0xA2, scan: 0, flags: KEYEVENTF_KEYUP }, // ctrl up
            ]
        );
    }

    #[test]
    fn type_line_is_typed_one_character_per_call_with_pauses() {
        let events = plan_line(&parse(r#"type "hi""#).unwrap(), &MAP).unwrap();
        assert_eq!(events, vec![PlannedEvent::Unicode { text: "hi".into() }]);
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let mut paused = Vec::new();
        drive(
            &events,
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |_| panic!("typing pauses go through pause"),
            &mut |ms, _| {
                paused.push(ms);
                Ok(())
            },
        )
        .unwrap();
        // One SendInput call per character: 'h' down+up, 'i' down+up.
        let sizes: Vec<usize> = sent.iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![2, 2]);
        assert_eq!(paused, vec![TYPE_GAP_MS]);
        assert!(matches!(sent[0][0], Record::Key { scan, flags, .. } if scan == 'h' as u16 && flags == KEYEVENTF_UNICODE));
        assert!(matches!(sent[1][0], Record::Key { scan, flags, .. } if scan == 'i' as u16 && flags == KEYEVENTF_UNICODE));
        assert!(held.is_empty());
    }

    #[test]
    fn release_all_lets_go_of_everything_the_agent_holds() {
        let mut held = Held::default();
        for key in ["control", "shift"] {
            held.apply(&PlannedEvent::KeyDown { key: key.into() });
        }
        held.apply(&PlannedEvent::MouseDown { button: Button::Left });
        // The `release all` line itself plans to nothing: the session lets go.
        assert!(plan_line(&parse("release all").unwrap(), &MAP).unwrap().is_empty());
        let release = release_records(&held, SCREEN, &no_layout);
        assert_eq!(
            release,
            vec![
                Record::Mouse { dx: 0, dy: 0, data: 0, flags: 0x0004 }, // button up first
                Record::Key { vk: 0xA0, scan: 0, flags: KEYEVENTF_KEYUP }, // shift up (reverse)
                Record::Key { vk: 0xA2, scan: 0, flags: KEYEVENTF_KEYUP }, // ctrl up
            ]
        );
        assert_eq!(held.names(), ["control", "shift", "mouse_left"]);
    }

    #[test]
    fn plan_line_covers_every_acting_line() {
        let at = |x, y| {
            let (gx, gy) = MAP.to_global(x, y).unwrap();
            PlannedEvent::MouseMove { x: gx, y: gy }
        };
        assert_eq!(plan_line(&parse("move 1 2").unwrap(), &MAP).unwrap(), vec![at(1, 2)]);
        assert_eq!(
            plan_line(&parse("double 12 34").unwrap(), &MAP).unwrap(),
            vec![
                at(12, 34),
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
                PlannedEvent::MouseDown { button: Button::Left },
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        );
        assert_eq!(
            plan_line(&parse("drag 1 2 3 4").unwrap(), &MAP).unwrap(),
            vec![
                at(1, 2),
                PlannedEvent::MouseDown { button: Button::Left },
                at(3, 4),
                PlannedEvent::MouseUp { button: Button::Left },
            ]
        );
        // DY = -3 px up is one line up (small distances move one line).
        assert_eq!(
            plan_line(&parse("scroll 5 6 0 -3").unwrap(), &MAP).unwrap(),
            vec![at(5, 6), PlannedEvent::Scroll { dx: 0, dy: 1 }],
        );
        assert_eq!(
            plan_line(&parse("hold control").unwrap(), &MAP).unwrap(),
            vec![PlannedEvent::KeyDown { key: "control".into() }]
        );
        assert_eq!(
            plan_line(&parse("hold mouse right").unwrap(), &MAP).unwrap(),
            vec![PlannedEvent::MouseDown { button: Button::Right }]
        );
        assert_eq!(
            plan_line(&parse("release mouse").unwrap(), &MAP).unwrap(),
            vec![PlannedEvent::MouseUp { button: Button::Left }]
        );
        assert_eq!(
            plan_line(&parse("wait 250").unwrap(), &MAP).unwrap(),
            vec![PlannedEvent::Sleep { ms: 250 }]
        );
        // Element lines act through UIA; open/copy/no-input post nothing here.
        for line in ["press #2", r#"type #2 "x""#, "focus #3", r#"open "Notepad""#, "copy 1 2 3 4", r#"say "x""#] {
            assert!(plan_line(&parse(line).unwrap(), &MAP).unwrap().is_empty(), "{line}");
        }
        // A point outside the frame is refused.
        assert!(plan_line(&parse("click 5000 5").unwrap(), &MAP).is_err());
    }

    #[test]
    fn a_stop_lets_go_where_the_button_went_down() {
        let mut h = Held::default();
        for line in ["move 10 72", "hold mouse", "move 70 74"] {
            for e in plan_line(&parse(line).unwrap(), &MAP).unwrap() {
                h.apply(&e);
            }
        }
        let back = MAP.to_global(10, 72).unwrap();
        assert_eq!(
            h.let_go_events(),
            [
                PlannedEvent::MouseMove { x: back.0, y: back.1 },
                PlannedEvent::MouseUp { button: Button::Left }
            ]
        );
        // A `release all` line ends the drag where the pointer is.
        assert_eq!(h.release_events(), [PlannedEvent::MouseUp { button: Button::Left }]);
        h.apply(&PlannedEvent::MouseUp { button: Button::Left });
        assert!(h.let_go_events().is_empty());
    }

    #[test]
    fn held_tracks_holds_and_releases_in_reverse() {
        let mut h = Held::default();
        for line in [
            "hold control",
            "hold shift",
            "press a",
            "hold mouse",
            "hold mouse right",
            "release mouse right",
        ] {
            for e in plan_line(&parse(line).unwrap(), &MAP).unwrap() {
                h.apply(&e);
            }
        }
        assert_eq!(h.names(), ["control", "shift", "mouse_left"]);
        assert_eq!(
            h.release_events(),
            vec![
                PlannedEvent::MouseUp { button: Button::Left },
                PlannedEvent::KeyUp { key: "shift".into() },
                PlannedEvent::KeyUp { key: "control".into() },
            ]
        );
        h.apply(&PlannedEvent::KeyUp { key: "control".into() });
        assert_eq!(h.keys(), ["shift"]);
        h.clear();
        assert!(h.is_empty() && h.release_events().is_empty());
    }

    // ── the drive loop ─────────────────────────────────────────────────────

    #[test]
    fn drive_tracks_holds_and_sleeps_between_batches() {
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let mut slept = Vec::new();
        let events = [
            PlannedEvent::KeyDown { key: "control".into() },
            PlannedEvent::Sleep { ms: 5 },
            PlannedEvent::MouseMove { x: 10.0, y: 10.0 },
            PlannedEvent::MouseDown { button: Button::Left },
        ];
        drive(
            &events,
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |ms| slept.push(ms),
            &mut |_, _| panic!("no typed text, so no typing pause"),
        )
        .unwrap();
        assert_eq!(sent.len(), 2, "split at the sleep");
        assert_eq!(slept, vec![5]);
        assert_eq!(held.names(), ["control", "mouse_left"]);
        // Release: button up, then ctrl up.
        let release = release_records(&held, SCREEN, &no_layout);
        assert_eq!(
            release,
            vec![
                Record::Mouse { dx: 0, dy: 0, data: 0, flags: 0x0004 },
                Record::Key { vk: 0xA2, scan: 0, flags: KEYEVENTF_KEYUP },
            ]
        );
    }

    #[test]
    fn typing_is_split_into_one_character_per_event() {
        let events = [
            PlannedEvent::KeyDown { key: "shift".into() },
            PlannedEvent::Unicode { text: "a😀\r\nb".into() },
            PlannedEvent::Unicode { text: String::new() },
            PlannedEvent::Sleep { ms: 5 },
        ];
        let gap = PlannedEvent::Sleep { ms: TYPE_GAP_MS };
        let ch = |s: &str| PlannedEvent::Unicode { text: s.into() };
        let (paced, gaps) = pace_typing(&events);
        assert_eq!(
            gaps,
            [false, false, true, false, true, false, true, false, false],
            "only the pauses between characters are typing pauses, not the plan's own sleep"
        );
        assert_eq!(
            paced,
            vec![
                PlannedEvent::KeyDown { key: "shift".into() },
                ch("a"),
                gap.clone(),
                ch("😀"), // a surrogate pair stays one character
                gap.clone(),
                ch("\n"), // CR LF is one Return, as typed() sends it
                gap.clone(),
                ch("b"),
                PlannedEvent::Sleep { ms: 5 },
            ]
        );
    }

    #[test]
    fn drive_types_one_character_per_sendinput_call() {
        // Public #939: one SendInput burst of the whole text dropped and
        // repeated characters in Windows 11 Notepad.
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let mut paused = Vec::new();
        drive(
            &[PlannedEvent::Unicode { text: "hi😀\r\n".into() }],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                b.len()
            },
            &mut |_| panic!("typing pauses go through pause"),
            &mut |ms, _| {
                paused.push(ms);
                Ok(())
            },
        )
        .unwrap();
        let sizes: Vec<usize> = sent.iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![2, 2, 4, 2], "h, i, the surrogate pair, one Return");
        assert_eq!(paused, vec![TYPE_GAP_MS; 3]);
        assert_eq!(
            sent[3],
            vec![
                Record::Key { vk: VK_RETURN, scan: 0, flags: 0 },
                Record::Key { vk: VK_RETURN, scan: 0, flags: KEYEVENTF_KEYUP },
            ]
        );
        assert!(held.is_empty());
    }

    #[test]
    fn a_stop_mid_line_ends_typing_within_one_pause_and_releases_held_keys() {
        // #939 review: Esc twice, a takeover or the brain's stop must not
        // wait for the whole line.
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let stop = std::cell::Cell::new(false);
        let mut pauses = 0;
        let r = drive(
            &[
                PlannedEvent::KeyDown { key: "shift".into() },
                PlannedEvent::Unicode { text: "abcdef".into() },
            ],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                if sent.len() == 2 {
                    stop.set(true); // the user presses Esc while 'b' goes out
                }
                b.len()
            },
            &mut |_| {},
            &mut |_, h| {
                pauses += 1;
                assert_eq!(h.names(), ["shift"], "the pause sees what the agent holds");
                if stop.get() {
                    Err("interrupted: user input while typing".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(r.unwrap_err(), "interrupted: user input while typing");
        assert_eq!(pauses, 2, "stopped at the first pause after the stop");
        assert_eq!(
            sent.len(),
            3,
            "shift + a, then b, then the release; c to f never go out"
        );
        assert_eq!(
            sent[2],
            vec![Record::Key { vk: 0xA0, scan: 0, flags: KEYEVENTF_KEYUP }],
            "shift is let go"
        );
        assert!(held.is_empty());
    }

    #[test]
    fn a_blocked_sendinput_releases_everything() {
        let mut held = Held::default();
        let mut sent: Vec<Vec<Record>> = Vec::new();
        let r = drive(
            &[
                PlannedEvent::KeyDown { key: "control".into() },
                PlannedEvent::MouseDown { button: Button::Left },
            ],
            SCREEN,
            &no_layout,
            &mut held,
            &mut |b| {
                sent.push(b.to_vec());
                // Windows accepts only the first record (UIPI cut).
                1.min(b.len())
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        );
        assert!(r.is_err(), "a cut-short batch is an error");
        assert!(held.is_empty(), "everything held is let go");
        let last = sent.last().unwrap();
        assert!(
            last.iter().any(|r| matches!(r, Record::Key { vk: 0xA2, flags, .. } if flags & KEYEVENTF_KEYUP != 0)),
            "ctrl is let go"
        );
    }

    #[test]
    fn typing_watch_stops_on_input_modifiers_hooks_lost_and_window_changes() {
        use std::cell::Cell;
        let input = Cell::new(7u64);
        let modifier_down = Cell::new(false);
        let front = Cell::new(100isize);
        let target_windows = [100isize, 101];
        let user_input = || input.get();
        let modifiers = |_: &Held| {
            if modifier_down.get() {
                Err("bad_command: release Shift".to_string())
            } else {
                Ok(())
            }
        };
        let front_now = || front.get();
        let on_target = |w: isize| target_windows.contains(&w);
        let held = Held::default();
        let reset = || {
            input.set(7);
            modifier_down.set(false);
            front.set(100);
        };
        let watch = || TypingWatch::new(&user_input, &modifiers, &front_now, &on_target);

        let mut w = watch();
        assert!(w.check(&held).is_ok());
        assert!(w.check(&held).is_ok(), "nothing changed");
        input.set(8); // a key or button press, or a scroll, by the user
        assert!(w.check(&held).unwrap_err().starts_with("interrupted"));

        reset();
        let mut w = watch();
        input.set(u64::MAX); // the hooks are lost
        assert!(w.check(&held).unwrap_err().contains("hooks are lost"));

        reset();
        let mut w = watch();
        assert!(w.check(&held).is_ok());
        modifier_down.set(true);
        assert!(w.check(&held).unwrap_err().contains("Shift"));

        reset();
        let mut w = watch();
        assert!(w.check(&held).is_ok());
        front.set(200); // Private mode: the user switched to another app
        assert!(w.check(&held).unwrap_err().contains("no longer in front"));

        reset();
        let mut w = watch();
        assert!(w.check(&held).is_ok());
        front.set(101); // still the target app, but another of its windows
        assert!(w.check(&held).unwrap_err().contains("another window"));
    }

    #[test]
    fn a_held_punctuation_key_goes_up_only_with_the_same_layout() {
        // From public #1561 (fiodorov9): another window's layout maps ';'
        // elsewhere (here 'Z', as on Dvorak) or to a shifted key, which is
        // dropped, so the layout a key went down with must be kept.
        let us = |c: char| (c == ';').then_some(0x00BA);
        let other = |c: char| (c == ';').then_some(0x005A);
        let shifted = |c: char| (c == ';').then_some(0x01BC);
        let mut held = Held::default();
        let mut down = Vec::new();
        drive(
            &[PlannedEvent::KeyDown { key: ";".into() }],
            SCREEN,
            &us,
            &mut held,
            &mut |b| {
                down.extend_from_slice(b);
                b.len()
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        )
        .unwrap();
        let vk = |r: &[Record]| match r {
            [Record::Key { vk, .. }] => Some(*vk),
            _ => None,
        };
        assert_eq!(vk(&down), Some(0xBA));
        assert_eq!(vk(&release_records(&held, SCREEN, &us)), Some(0xBA));
        assert_eq!(vk(&release_records(&held, SCREEN, &other)), Some(0x5A), "another key goes up");
        assert!(release_records(&held, SCREEN, &shifted).is_empty(), "no key goes up");
    }

    /// Layout handles 1 (US: ';' is 0xBA) and 2 (';' is Z's key).
    fn layout_of(id: u8) -> impl Fn(char) -> Option<i16> {
        move |c| (c == ';').then_some(if id == 1 { 0x00BA } else { 0x005A })
    }

    /// One drive batch the way win/input.rs sends it, with `front` in front.
    fn batch(events: &[PlannedEvent], front: u8, held: &mut Held, pin: &mut HeldLayout<u8>) -> Vec<Record> {
        let layout = pin.for_batch(front);
        let mut sent = Vec::new();
        drive(
            events,
            SCREEN,
            &layout_of(layout),
            held,
            &mut |b| {
                sent.extend_from_slice(b);
                b.len()
            },
            &mut |_| {},
            &mut |_, _| Ok(()),
        )
        .unwrap();
        pin.after_batch(held, layout);
        sent
    }

    #[test]
    fn held_keys_go_up_with_the_layout_they_went_down_with() {
        let vk = |r: &[Record]| match r {
            [Record::Key { vk, .. }] => Some(*vk),
            _ => None,
        };
        let (mut held, mut pin) = (Held::default(), HeldLayout::default());
        let down = batch(&[PlannedEvent::KeyDown { key: ";".into() }], 1, &mut held, &mut pin);
        assert_eq!(vk(&down), Some(0xBA));
        // Another window, with layout 2, is now in front.
        let up = batch(&[PlannedEvent::KeyUp { key: ";".into() }], 2, &mut held, &mut pin);
        assert_eq!(vk(&up), Some(0xBA), "the key that went down goes up");
        assert!(held.is_empty());
        // Nothing held: the front window's layout again.
        let press = batch(&[PlannedEvent::KeyDown { key: ";".into() }], 2, &mut held, &mut pin);
        assert_eq!(vk(&press), Some(0x5A));

        // release all / Esc twice / a takeover: the same rule.
        let layout = pin.for_release(1);
        assert_eq!(vk(&release_records(&held, SCREEN, &layout_of(layout))), Some(0x5A));
        held.clear();
        assert_eq!(pin.for_batch(1), 1, "forgotten after the release");
    }

    #[test]
    fn require_on_target_refuses_off_target_points_and_keys() {
        let on = |x: f64, y: f64| x < 100.0 && y < 100.0;
        let ev = |e| vec![e];
        // On target: fine.
        assert!(require_on_target(
            &ev(PlannedEvent::MouseMove { x: 10.0, y: 10.0 }),
            (0.0, 0.0),
            &on,
            true
        )
        .is_ok());
        // The pointer moving off target refuses.
        assert_eq!(
            require_on_target(&ev(PlannedEvent::MouseMove { x: 500.0, y: 10.0 }), (0.0, 0.0), &on, true),
            Err("off_target_window".to_string())
        );
        // A press at the (off-target) cursor position refuses.
        assert!(require_on_target(
            &ev(PlannedEvent::MouseDown { button: Button::Left }),
            (500.0, 0.0),
            &on,
            true
        )
        .is_err());
        // Keys need the target in front.
        assert!(require_on_target(
            &ev(PlannedEvent::KeyDown { key: "a".into() }),
            (0.0, 0.0),
            &on,
            false
        )
        .is_err());
        // Releasing is always allowed.
        assert!(require_on_target(
            &ev(PlannedEvent::MouseUp { button: Button::Left }),
            (500.0, 500.0),
            &on,
            false
        )
        .is_ok());
    }
}