//! Low-level keyboard and mouse hooks: the user's emergency stop (Sprint 4).
//!
//! Ported from upstream:
//! - `clients/windows/src/hooks.rs` — hook data to user events, pure;
//! - `clients/core/src/safety.rs` — `KillSwitch` (Esc twice) and
//!   `InputArbiter` (takeover), mirroring the Swift client.
//!
//! The real monitor (`Monitor` below) installs WH_KEYBOARD_LL and
//! WH_MOUSE_LL on a thread of its own with a message loop, never swallows an
//! event (always `CallNextHookEx`), and feeds the session: Esc twice stops
//! everything; other user input while the agent works takes over.
//!
//! The agent's own SendInput records carry `EVENT_TAG` in `dwExtraInfo`, so
//! the arbiter ignores them. Input injected by any other program has another
//! tag and counts as the user's, which is the safe side.

// ── user events (core safety.rs) ────────────────────────────────────────────

/// Tag put on every input event the agent posts, so the monitor can tell
/// agent input from the user's. Same value as the Python core and the Swift
/// client.
pub const EVENT_TAG: i64 = 0x05C7_D1FE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserEventKind {
    KeyDown { escape: bool },
    KeyUp,
    MouseDown,
    MouseUp,
    MouseMove,
    Scroll,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UserEvent {
    pub kind: UserEventKind,
    /// The tag the OS reports for the event (`EVENT_TAG` for agent input).
    pub tag: i64,
    pub t: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Ignore,
    /// The user took over: NACK pending commands, release held input.
    Interrupt,
    /// Esc twice: stop everything, release everything.
    KillAll,
}

/// Esc twice stops everything: the second Esc within `window_s` of the first
/// triggers (upstream `KillSwitch`: 1.0 s).
#[derive(Debug, Clone, Default)]
pub struct KillSwitch {
    window_s: f64,
    last_escape: Option<f64>,
    reason: Option<String>,
}

impl KillSwitch {
    pub fn new() -> Self {
        KillSwitch {
            window_s: 1.0,
            last_escape: None,
            reason: None,
        }
    }
    pub fn stopped(&self) -> bool {
        self.reason.is_some()
    }
    pub fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }
    /// Returns true when this Esc is the second within the window.
    pub fn on_escape(&mut self, t: f64) -> bool {
        if let Some(last) = self.last_escape {
            if t - last >= 0.0 && t - last <= self.window_s {
                self.trigger("Esc pressed twice");
                self.last_escape = None;
                return true;
            }
        }
        self.last_escape = Some(t);
        false
    }
    pub fn trigger(&mut self, why: &str) {
        if self.reason.is_none() {
            self.reason = Some(why.to_string());
        }
    }
    pub fn reset(&mut self) {
        self.reason = None;
        self.last_escape = None;
    }
}

#[derive(Debug, Clone, Default)]
pub struct InputArbiter {
    pub kill: KillSwitch,
    moves: Vec<f64>,
}

impl InputArbiter {
    pub fn new() -> Self {
        InputArbiter {
            kill: KillSwitch::new(),
            moves: Vec::new(),
        }
    }
    /// One user event. `agent_busy`: commands are in flight or the agent
    /// holds a key or button (takeover only applies then; Esc twice applies
    /// in every mode).
    pub fn observe(&mut self, e: UserEvent, agent_busy: bool) -> Decision {
        if e.tag == EVENT_TAG {
            return Decision::Ignore;
        }
        if let UserEventKind::KeyDown { escape: true } = e.kind {
            if self.kill.on_escape(e.t) {
                return Decision::KillAll;
            }
            return if agent_busy {
                Decision::Interrupt
            } else {
                Decision::Ignore
            };
        }
        if !agent_busy {
            return Decision::Ignore;
        }
        match e.kind {
            UserEventKind::KeyDown { .. } | UserEventKind::MouseDown | UserEventKind::Scroll => Decision::Interrupt,
            UserEventKind::MouseMove => {
                self.moves.retain(|t| e.t - t <= 0.25);
                self.moves.push(e.t);
                if self.moves.len() >= 3 {
                    Decision::Interrupt
                } else {
                    Decision::Ignore
                }
            }
            UserEventKind::KeyUp | UserEventKind::MouseUp => Decision::Ignore,
        }
    }
}

// ── hook data to user events (pure, upstream hooks.rs) ──────────────────────

pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_KEYUP: u32 = 0x0101;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_SYSKEYUP: u32 = 0x0105;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_RBUTTONDOWN: u32 = 0x0204;
pub const WM_RBUTTONUP: u32 = 0x0205;
pub const WM_MBUTTONDOWN: u32 = 0x0207;
pub const WM_MBUTTONUP: u32 = 0x0208;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_XBUTTONDOWN: u32 = 0x020B;
pub const WM_XBUTTONUP: u32 = 0x020C;
pub const WM_MOUSEHWHEEL: u32 = 0x020E;
pub const VK_ESCAPE: u32 = 0x1B;

/// When the hook thread dies, Esc twice can no longer be seen: the session
/// stops as if the user pressed it (fail-safe), and the run ends.
pub fn hooks_lost(t: f64) -> [UserEvent; 2] {
    let esc = |t| UserEvent {
        kind: UserEventKind::KeyDown { escape: true },
        tag: 0,
        t,
    };
    [esc(t), esc(t + 0.01)]
}

/// Input that stops a typed line in drive mode: a key or button press or a
/// scroll by the user, not the agent's own tagged input. Releases and plain
/// pointer moves do not count.
pub fn counts_as_user_input(e: &UserEvent) -> bool {
    e.tag != EVENT_TAG
        && matches!(
            e.kind,
            UserEventKind::KeyDown { .. } | UserEventKind::MouseDown | UserEventKind::Scroll
        )
}

/// KBDLLHOOKSTRUCT fields to an event. `extra` is dwExtraInfo.
pub fn keyboard(wparam: u32, vk: u32, extra: usize, t: f64) -> Option<UserEvent> {
    let kind = match wparam {
        WM_KEYDOWN | WM_SYSKEYDOWN => UserEventKind::KeyDown {
            escape: vk == VK_ESCAPE,
        },
        WM_KEYUP | WM_SYSKEYUP => UserEventKind::KeyUp,
        _ => return None,
    };
    Some(UserEvent {
        kind,
        tag: extra as i64,
        t,
    })
}

/// MSLLHOOKSTRUCT fields to an event. `extra` is dwExtraInfo.
pub fn mouse(wparam: u32, extra: usize, t: f64) -> Option<UserEvent> {
    let kind = match wparam {
        WM_MOUSEMOVE => UserEventKind::MouseMove,
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => UserEventKind::MouseDown,
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_XBUTTONUP => UserEventKind::MouseUp,
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => UserEventKind::Scroll,
        _ => return None,
    };
    Some(UserEvent {
        kind,
        tag: extra as i64,
        t,
    })
}

/// When a GetMessageW return value means for a message loop: a message to
/// dispatch (non-zero), WM_QUIT (0), or an error (-1). Treating -1 as a
/// message, as `BOOL::as_bool` does, spins the loop forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pumped {
    Message,
    Quit,
    Failed,
}

pub fn pumped(get_message: i32) -> Pumped {
    match get_message {
        0 => Pumped::Quit,
        -1 => Pumped::Failed,
        _ => Pumped::Message,
    }
}

// ── Windows monitor (WH_KEYBOARD_LL / WH_MOUSE_LL) ──────────────────────────
//
// The hook thread runs a message loop (low-level hooks need one), passes
// every event on (CallNextHookEx) and forwards a copy to the session through
// a tokio channel. The agent's own input is tagged (drive.rs EXTRA_INFO) and
// ignored by the arbiter. Key or button presses and scrolls by the user are
// also counted on an atomic, which drive mode reads between typed characters
// to stop a long line at once (TypingWatch).

/// Set when GetMessageW fails on the hook thread (the hooks are gone).
#[cfg(target_os = "windows")]
static LOST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Key or button presses and scrolls by the user (not the agent's own tagged
/// input), counted on the hook thread. Drive mode reads it between typed
/// characters to stop a long line at once; the events still go to the
/// session, which decides Esc twice or a takeover.
#[cfg(target_os = "windows")]
static USER_INPUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The session's event sink: one monitor per process (the low-level hook
/// callbacks are static functions and can only reach a global).
#[cfg(target_os = "windows")]
static SINK: std::sync::OnceLock<
    std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<UserEvent>>>,
> = std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
static CLOCK: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

#[cfg(target_os = "windows")]
fn now() -> f64 {
    CLOCK
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_secs_f64()
}

/// The user-input count; `u64::MAX` once the hooks are lost (Esc twice can
/// no longer be seen, so typing stops).
#[cfg(target_os = "windows")]
pub fn user_input_count() -> u64 {
    if LOST.load(std::sync::atomic::Ordering::SeqCst) {
        return u64::MAX;
    }
    USER_INPUT.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(target_os = "windows")]
fn forward(e: Option<UserEvent>) {
    use std::sync::atomic::Ordering;
    if let Some(e) = &e {
        if counts_as_user_input(e) {
            USER_INPUT.fetch_add(1, Ordering::SeqCst);
        }
    }
    if let Some(e) = e {
        if let Some(sink) = SINK.get() {
            if let Ok(guard) = sink.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(e);
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn keyboard_hook(code: i32, wparam: windows::Win32::Foundation::WPARAM, lparam: windows::Win32::Foundation::LPARAM) -> windows::Win32::Foundation::LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to a KBDLLHOOKSTRUCT.
        let k = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        forward(keyboard(wparam.0 as u32, k.vkCode, k.dwExtraInfo, now()));
    }
    // SAFETY: always pass the event on; the monitor never swallows input.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn mouse_hook(code: i32, wparam: windows::Win32::Foundation::WPARAM, lparam: windows::Win32::Foundation::LPARAM) -> windows::Win32::Foundation::LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points to an MSLLHOOKSTRUCT.
        let m = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        forward(mouse(wparam.0 as u32, m.dwExtraInfo, now()));
    }
    // SAFETY: as above.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(target_os = "windows")]
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
    PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_QUIT,
};

/// Non-Windows: no low-level hooks (the Stop button still sends the same
/// nack), so the session runs without an emergency-stop monitor.
#[cfg(not(target_os = "windows"))]
pub struct Monitor;

#[cfg(not(target_os = "windows"))]
impl Monitor {
    pub fn start() -> Result<(Monitor, tokio::sync::mpsc::UnboundedReceiver<UserEvent>), String> {
        Err("input hooks are Windows-only".to_string())
    }
}

/// A running input monitor: one per session, dropped with it (the hooks come
/// off, the thread ends).
#[cfg(target_os = "windows")]
pub struct Monitor {
    thread: u32,
}

#[cfg(target_os = "windows")]
impl Monitor {
    /// Install both hooks on a thread of their own. Returns the monitor and
    /// the receiver the session polls.
    pub fn start() -> Result<(Monitor, tokio::sync::mpsc::UnboundedReceiver<UserEvent>), String> {
        use std::sync::atomic::Ordering;
        use windows::Win32::Foundation::HINSTANCE;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::System::Threading::GetCurrentThreadId;

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<UserEvent>();
        let sink = SINK.get_or_init(|| std::sync::Mutex::new(None));
        *sink.lock().map_err(|_| "monitor: poisoned")? = Some(tx.clone());
        now(); // start the clock
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<u32, String>>();
        std::thread::Builder::new()
            .name("freefall-input-monitor".into())
            .spawn(move || {
                // SAFETY: hooks are installed and removed on this thread, which
                // runs the message loop they need.
                unsafe {
                    let module = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
                    let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0);
                    let ms = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), module, 0);
                    let (kb, ms) = match (kb, ms) {
                        (Ok(kb), Ok(ms)) => (kb, ms),
                        (kb, ms) => {
                            if let Ok(h) = kb {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            if let Ok(h) = ms {
                                let _ = UnhookWindowsHookEx(h);
                            }
                            let _ = ready_tx.send(Err("monitor: cannot install the low-level hooks".into()));
                            return;
                        }
                    };
                    let _ = ready_tx.send(Ok(GetCurrentThreadId()));
                    let mut msg = MSG::default();
                    loop {
                        match pumped(GetMessageW(&mut msg, None, 0, 0).0) {
                            Pumped::Message => {
                                let _ = TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                            Pumped::Quit => break,
                            Pumped::Failed => {
                                // Never spin on -1: the hooks are gone. Esc
                                // twice can no longer be seen, so the session
                                // stops as if the user pressed it (fail-safe).
                                LOST.store(true, Ordering::SeqCst);
                                for e in hooks_lost(now()) {
                                    let _ = tx.send(e);
                                }
                                break;
                            }
                        }
                    }
                    let _ = UnhookWindowsHookEx(kb);
                    let _ = UnhookWindowsHookEx(ms);
                }
            })
            .map_err(|e| format!("monitor: {e}"))?;
        let thread = ready_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|_| "monitor: hook thread did not start")??;
        Ok((Monitor { thread }, rx))
    }
}

#[cfg(target_os = "windows")]
impl Drop for Monitor {
    fn drop(&mut self) {
        if let Some(sink) = SINK.get() {
            if let Ok(mut g) = sink.lock() {
                *g = None;
            }
        }
        // SAFETY: ends the hook thread's message loop; it unhooks itself.
        unsafe {
            let _ = PostThreadMessageW(
                self.thread,
                WM_QUIT,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

// ── tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drive::EXTRA_INFO;

    fn key(escape: bool, t: f64) -> UserEvent {
        UserEvent {
            kind: UserEventKind::KeyDown { escape },
            tag: 0,
            t,
        }
    }

    // ── Esc×2 ──────────────────────────────────────────────────────────────

    #[test]
    fn escape_twice_within_the_window_kills() {
        let mut a = InputArbiter::new();
        assert_eq!(a.observe(key(true, 0.0), false), Decision::Ignore);
        assert_eq!(a.observe(key(true, 1.5), false), Decision::Ignore, "too slow: starts again");
        assert_eq!(a.observe(key(true, 2.2), true), Decision::KillAll);
        assert!(a.kill.stopped());
    }

    #[test]
    fn the_first_escape_interrupts_only_while_the_agent_works() {
        let mut a = InputArbiter::new();
        assert_eq!(a.observe(key(true, 0.0), true), Decision::Interrupt);
        let mut b = InputArbiter::new();
        assert_eq!(b.observe(key(true, 0.0), false), Decision::Ignore, "idle: an Esc is nothing");
    }

    #[test]
    fn agent_escape_never_counts_toward_the_kill() {
        // The agent's own Esc (tagged) never counts toward Esc twice.
        let mut a = InputArbiter::new();
        let ours = |t| keyboard(WM_KEYDOWN, VK_ESCAPE, EXTRA_INFO, t).unwrap();
        assert_eq!(a.observe(ours(0.0), true), Decision::Ignore);
        assert_eq!(a.observe(ours(0.1), true), Decision::Ignore);
        assert!(!a.kill.stopped());
    }

    #[test]
    fn losing_the_hooks_stops_instead_of_losing_esc() {
        let mut a = InputArbiter::new();
        let d: Vec<Decision> = hooks_lost(5.0).into_iter().map(|e| a.observe(e, false)).collect();
        assert_eq!(d.last(), Some(&Decision::KillAll), "losing the hooks stops the session");
    }

    // ── takeover ───────────────────────────────────────────────────────────

    #[test]
    fn agent_input_is_ignored_and_user_input_interrupts() {
        let mut a = InputArbiter::new();
        let ours = UserEvent {
            kind: UserEventKind::MouseDown,
            tag: EVENT_TAG,
            t: 0.0,
        };
        assert_eq!(a.observe(ours, true), Decision::Ignore);
        assert_eq!(
            a.observe(UserEvent { kind: UserEventKind::MouseDown, tag: 0, t: 0.1 }, true),
            Decision::Interrupt
        );
        assert_eq!(a.observe(key(false, 0.2), false), Decision::Ignore);
        let mv = |t| UserEvent { kind: UserEventKind::MouseMove, tag: 0, t };
        assert_eq!(a.observe(mv(1.0), true), Decision::Ignore);
        assert_eq!(a.observe(mv(1.1), true), Decision::Ignore);
        assert_eq!(a.observe(mv(1.2), true), Decision::Interrupt, "three moves in 0.25 s");
    }

    #[test]
    fn only_the_users_presses_and_scrolls_stop_a_typed_line() {
        let user = |e: Option<UserEvent>| counts_as_user_input(&e.unwrap());
        assert!(user(keyboard(WM_KEYDOWN, VK_ESCAPE, 0, 0.0)));
        assert!(user(keyboard(WM_SYSKEYDOWN, 0x12, 0, 0.0)));
        assert!(user(mouse(WM_RBUTTONDOWN, 0, 0.0)));
        assert!(user(mouse(WM_MOUSEWHEEL, 0, 0.0)));
        // The agent's own typing is tagged and never stops itself.
        assert!(!user(keyboard(WM_KEYDOWN, 0x41, EXTRA_INFO, 0.0)));
        assert!(!user(mouse(WM_LBUTTONDOWN, EXTRA_INFO, 0.0)));
        // Releases and a bumped mouse do not count.
        assert!(!user(keyboard(WM_KEYUP, 0x10, 0, 0.0)));
        assert!(!user(mouse(WM_LBUTTONUP, 0, 0.0)));
        assert!(!user(mouse(WM_MOUSEMOVE, 0, 0.0)));
    }

    // ── hook data mapping ──────────────────────────────────────────────────

    #[test]
    fn hook_fields_map_to_events_and_unknown_messages_are_skipped() {
        assert_eq!(
            keyboard(WM_SYSKEYDOWN, 0x12, 0, 0.0).unwrap().kind,
            UserEventKind::KeyDown { escape: false }
        );
        assert_eq!(
            keyboard(WM_KEYDOWN, VK_ESCAPE, 7, 1.5).unwrap(),
            UserEvent { kind: UserEventKind::KeyDown { escape: true }, tag: 7, t: 1.5 }
        );
        assert_eq!(keyboard(WM_KEYUP, 0x41, 0, 0.0).unwrap().kind, UserEventKind::KeyUp);
        assert_eq!(mouse(WM_MOUSEHWHEEL, 0, 0.0).unwrap().kind, UserEventKind::Scroll);
        assert_eq!(mouse(WM_XBUTTONDOWN, 0, 0.0).unwrap().kind, UserEventKind::MouseDown);
        assert_eq!(mouse(WM_MBUTTONUP, 0, 0.0).unwrap().kind, UserEventKind::MouseUp);
        assert!(mouse(0x0999, 0, 0.0).is_none());
        assert!(keyboard(0x0999, VK_ESCAPE, 0, 0.0).is_none());
    }

    #[test]
    fn a_failed_message_loop_stops_instead_of_spinning() {
        assert_eq!(pumped(1), Pumped::Message);
        assert_eq!(pumped(0), Pumped::Quit);
        assert_eq!(pumped(-1), Pumped::Failed, "-1 is an error, not a message");
    }

    #[test]
    fn kill_switch_window_and_reason() {
        let mut k = KillSwitch::new();
        assert!(!k.stopped());
        assert!(!k.on_escape(0.0), "first Esc");
        assert!(k.on_escape(0.4), "second within 1 s");
        assert!(k.stopped());
        assert_eq!(k.reason(), Some("Esc pressed twice"));
        k.reset();
        assert!(!k.stopped());
        assert!(!k.on_escape(10.0));
        assert!(!k.on_escape(20.0), "10 s apart: no kill");
        assert!(k.on_escape(20.5));
    }
}