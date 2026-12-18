//! UI Automation elements to the normalized accessibility nodes and the
//! protocol envelopes. Pure: the real backend reads the fields with
//! IUIAutomation (cached properties, a cache request scoped to the target's
//! top-level windows) and hands them here, so the mapping and the privacy
//! rules are tested on any OS.
//!
//! Ported from upstream `clients/windows/src/uia.rs`, `win/ax.rs` (tree side)
//! and `clients/core/src/privacy.rs` (element_table, dialog_text).
//!
//! Security rule (protocol/README.md): Accessibility reads only the bound
//! target; secure text fields and everything under them are never read or
//! listed; another app's name never goes to the brain.
//!
//! STUB notes: the RED phase stubs the mapping/table/envelope functions; the
//! Win32 UIA reader side lands in the Green phase.

use crate::protocol::{AxElement, Envelope};
use crate::winlist::TargetBinding;

/// UIA_*ControlTypeId values.
pub mod control {
    pub const BUTTON: i32 = 50000;
    pub const CHECK_BOX: i32 = 50002;
    pub const COMBO_BOX: i32 = 50003;
    pub const EDIT: i32 = 50004;
    pub const HYPERLINK: i32 = 50005;
    pub const IMAGE: i32 = 50006;
    pub const LIST_ITEM: i32 = 50007;
    pub const MENU_ITEM: i32 = 50011;
    pub const RADIO_BUTTON: i32 = 50013;
    pub const SLIDER: i32 = 50015;
    pub const SPINNER: i32 = 50016;
    pub const TAB_ITEM: i32 = 50019;
    pub const TEXT: i32 = 50020;
    pub const TREE_ITEM: i32 = 50024;
    pub const DATA_ITEM: i32 = 50029;
    pub const DOCUMENT: i32 = 50030;
    pub const SPLIT_BUTTON: i32 = 50031;
    pub const WINDOW: i32 = 50032;
}

pub fn role(control_type: i32) -> &'static str {
    use control::*;
    match control_type {
        BUTTON | SPLIT_BUTTON => "button",
        EDIT => "field",
        DOCUMENT => "document", // a whole page or document: not a text field for the focus floor
        HYPERLINK => "link",
        TAB_ITEM => "tab",
        MENU_ITEM => "menuitem",
        DATA_ITEM => "cell",
        LIST_ITEM | TREE_ITEM => "row",
        CHECK_BOX => "checkbox",
        RADIO_BUTTON => "radio",
        COMBO_BOX => "combobox",
        SLIDER | SPINNER => "slider",
        TEXT => "text",
        IMAGE => "image",
        WINDOW => "window",
        _ => "group",
    }
}

/// UIA_*PropertyId values the backend's one cache request holds. The value
/// (ValuePattern.Value) is deliberately not cached: it is read afterwards for
/// text fields only, and never for a password field or anything under it.
pub mod property {
    pub const BOUNDING_RECTANGLE: i32 = 30001;
    pub const PROCESS_ID: i32 = 30002;
    pub const CONTROL_TYPE: i32 = 30003;
    pub const NAME: i32 = 30005;
    pub const IS_ENABLED: i32 = 30010;
    pub const AUTOMATION_ID: i32 = 30011;
    pub const HELP_TEXT: i32 = 30013;
    pub const IS_PASSWORD: i32 = 30019;
    pub const CLASS_NAME: i32 = 30012;
    /// WindowPattern.IsModal.
    pub const WINDOW_IS_MODAL: i32 = 30077;
    /// Windows 10 1809 and later; added to the cache request when the
    /// system knows it (an older one refuses the id).
    pub const IS_DIALOG: i32 = 30174;

    pub const CACHED: [i32; 8] = [
        BOUNDING_RECTANGLE,
        PROCESS_ID,
        CONTROL_TYPE,
        NAME,
        IS_ENABLED,
        AUTOMATION_ID,
        HELP_TEXT,
        IS_PASSWORD,
    ];

    /// Cached too, each only when the system accepts it: they tell a dialog
    /// (`uia::is_dialog`), and an unknown one reads as "not a dialog".
    pub const DIALOG: [i32; 3] = [CLASS_NAME, WINDOW_IS_MODAL, IS_DIALOG];
}

/// The window class of a classic Win32 dialog box (MessageBox, the common
/// dialogs, DialogBox).
pub const DIALOG_CLASS: &str = "#32770";

/// A dialog or alert: UIA's IsDialog (set by apps and browsers for
/// role="dialog" and role="alertdialog"), a modal window (WindowPattern
/// IsModal), or a classic Win32 dialog box window. Its name and text are the
/// `dialog` of every element in it.
pub fn is_dialog(e: &UiaElement) -> bool {
    e.is_dialog || e.is_modal || (e.control_type == control::WINDOW && e.class_name == DIALOG_CLASS)
}

/// Longest field value put in an element table.
pub const MAX_VALUE_CHARS: usize = 200;

/// Is the value of this element read for the table? Text fields and combo
/// boxes only, never a password field, never anything under one.
pub fn reads_value(control_type: i32, is_password: bool, under_password: bool) -> bool {
    !is_password && !under_password && matches!(control_type, control::EDIT | control::COMBO_BOX)
}

/// A field value as the table holds it: at most MAX_VALUE_CHARS characters.
pub fn clip_value(v: &str) -> String {
    v.chars().take(MAX_VALUE_CHARS).collect()
}

/// The control patterns an element supports, asked at act time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Patterns {
    pub invoke: bool,
    pub toggle: bool,
    pub selection_item: bool,
    pub expand_collapse: bool,
    pub value: bool,
    /// LegacyIAccessiblePattern: classic Win32 controls that offer none of
    /// the patterns above still have a default action (from public #75).
    pub default_action: bool,
}

/// The UIA properties the backend caches for each element.
#[derive(Debug, Clone, Default)]
pub struct UiaElement {
    /// Index of the live IUIAutomationElement in the backend's store.
    pub handle: usize,
    pub patterns: Patterns,
    pub control_type: i32,
    pub name: String,
    pub automation_id: String,
    pub help_text: String,
    /// ValuePattern.Value; never read for password fields.
    pub value: Option<String>,
    pub is_enabled: bool,
    /// UIA_IsPasswordPropertyId.
    pub is_password: bool,
    pub process_id: u32,
    /// BoundingRectangle mapped to frame pixels by the backend.
    pub rect: [i64; 4],
    /// UIA_ClassNamePropertyId.
    pub class_name: String,
    /// UIA_IsDialogPropertyId.
    pub is_dialog: bool,
    /// UIA_WindowIsModalPropertyId.
    pub is_modal: bool,
    pub children: Vec<UiaElement>,
}

/// One accessibility node as an OS backend reads it, rect in frame pixels.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AxNode {
    /// Normalized role: button, field, link, tab, menuitem, cell, row,
    /// checkbox, radio, combobox, slider, text, image, group, window, ...
    pub role: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub placeholder: Option<String>,
    pub id: Option<String>,
    pub value: Option<String>,
    pub enabled: bool,
    /// Password or other protected text: never listed, nor anything under it.
    pub secure: bool,
    pub owner: Option<TargetBinding>,
    pub rect: [i64; 4],
    /// A dialog, sheet or alert. Its title and text become the `dialog` of
    /// every element under it.
    pub dialog: bool,
    pub children: Vec<AxNode>,
}

fn non_empty(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_string())
}

/// `start_time` answers the start time of a pid (GetProcessTimes), so each
/// node carries the app instance it belongs to and the table can drop nodes
/// of any other process.
pub fn to_ax(e: &UiaElement, start_time: &dyn Fn(u32) -> Option<u64>) -> AxNode {
    AxNode {
        role: role(e.control_type).to_string(),
        title: non_empty(&e.name),
        label: non_empty(&e.help_text),
        placeholder: None,
        id: non_empty(&e.automation_id),
        value: if e.is_password { None } else { e.value.clone() },
        enabled: e.is_enabled,
        secure: e.is_password,
        owner: start_time(e.process_id).map(|start_time| TargetBinding {
            pid: e.process_id,
            start_time,
        }),
        rect: e.rect,
        dialog: !e.is_password && is_dialog(e),
        children: if e.is_password {
            Vec::new()
        } else {
            e.children.iter().map(|c| to_ax(c, start_time)).collect()
        },
    }
}

/// A BoundingRectangle (`[left, top, width, height]` in screen pixels) to
/// pixels of the frame that shows `region` (global points; on Windows the
/// client is per-monitor DPI aware, so points are physical pixels) at `frame`.
pub fn frame_rect(screen: [f64; 4], region: [f64; 4], frame: [u32; 2]) -> [i64; 4] {
    let sx = frame[0] as f64 / region[2];
    let sy = frame[1] as f64 / region[3];
    [
        ((screen[0] - region[0]) * sx).round() as i64,
        ((screen[1] - region[1]) * sy).round() as i64,
        (screen[2] * sx).round() as i64,
        (screen[3] * sy).round() as i64,
    ]
}

/// Longest `dialog` text, in characters (as on macOS).
pub const DIALOG_LIMIT: usize = 200;
/// Nodes read under a dialog for its text.
const DIALOG_NODES: usize = 80;

/// A dialog's title (its name, else its description), then the text nodes
/// under it, whitespace collapsed, repeats dropped, on one line and capped
/// at DIALOG_LIMIT characters. A bounded walk that never reads under a
/// secure field nor into another process's nodes.
pub fn dialog_text(d: &AxNode, binding: TargetBinding) -> String {
    let own = d
        .title
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .or(d.label.as_deref());
    let mut parts: Vec<&str> = own.into_iter().collect();
    let mut stack: Vec<&AxNode> = d.children.iter().rev().collect();
    let mut seen = 0;
    while let Some(n) = stack.pop() {
        if seen >= DIALOG_NODES {
            break;
        }
        seen += 1;
        if n.secure || n.owner != Some(binding) {
            continue; // and nothing under it
        }
        if n.role == "text" {
            if let Some(t) = n.title.as_deref().or(n.value.as_deref()) {
                parts.push(t);
            }
        }
        stack.extend(n.children.iter().rev());
    }
    let mut out: Vec<String> = Vec::new();
    for p in parts {
        let p = p.split_whitespace().collect::<Vec<_>>().join(" ");
        if !p.is_empty() && !out.contains(&p) {
            out.push(p);
        }
    }
    out.join(" ").chars().take(DIALOG_LIMIT).collect()
}

/// The longest element table (protocol: elements maxItems 150).
pub const MAX_ELEMENTS: usize = 150;

const CONTROLS: [&str; 13] = [
    "button", "field", "link", "tab", "menuitem", "cell", "row", "checkbox", "radio", "combobox",
    "slider", "document", "terminal",
];
const CONTENT: [&str; 2] = ["text", "image"];

/// Build the numbered element table of the bound target: enabled controls,
/// then disabled ones, then text and images, each in reading order; at most
/// 150 (`truncated` when more). Nodes of other processes, secure fields and
/// their subtrees, and nodes whose centre is outside the frame are dropped.
pub fn element_table(
    roots: &[AxNode],
    binding: TargetBinding,
    frame: [u32; 2],
) -> (Vec<AxElement>, bool) {
    type Found<'a> = Vec<(u8, &'a AxNode, Option<String>)>;
    let mut found: Found = Vec::new();
    /// `dialog`: the text of the innermost dialog `n` sits in. A dialog with
    /// no text keeps the one around it: the field is never dropped.
    fn walk<'a>(
        n: &'a AxNode,
        binding: TargetBinding,
        frame: [u32; 2],
        dialog: Option<&str>,
        out: &mut Found<'a>,
    ) {
        if n.secure || n.owner != Some(binding) {
            return; // the whole subtree
        }
        let (cx, cy) = (n.rect[0] + n.rect[2] / 2, n.rect[1] + n.rect[3] / 2);
        let inside = cx >= 0 && cy >= 0 && cx < frame[0] as i64 && cy < frame[1] as i64;
        let group = if CONTROLS.contains(&n.role.as_str()) {
            Some(if n.enabled { 0 } else { 1 })
        } else if CONTENT.contains(&n.role.as_str()) {
            Some(2)
        } else {
            None
        };
        if let Some(g) = group {
            if inside {
                out.push((g, n, dialog.map(str::to_string)));
            }
        }
        let own = n.dialog.then(|| dialog_text(n, binding)).filter(|t| !t.is_empty());
        let inner = own.as_deref().or(dialog);
        for c in &n.children {
            walk(c, binding, frame, inner, out);
        }
    }
    for r in roots {
        walk(r, binding, frame, None, &mut found);
    }
    found.sort_by_key(|(g, n, _)| (*g, n.rect[1], n.rect[0]));
    let truncated = found.len() > MAX_ELEMENTS;
    let table = found
        .into_iter()
        .take(MAX_ELEMENTS)
        .enumerate()
        .map(|(i, (_, n, dialog))| AxElement {
            n: Some(i as u32 + 1),
            role: n.role.clone(),
            title: n.title.clone(),
            label: n.label.clone(),
            placeholder: n.placeholder.clone(),
            id: n.id.clone(),
            value: n.value.clone(),
            enabled: (!n.enabled).then_some(false),
            dialog,
            x: n.rect[0],
            y: n.rect[1],
            w: n.rect[2],
            h: n.rect[3],
            help: None,
            ancestor: None,
            layer: None,
        })
        .collect();
    (table, truncated)
}

/// `client.state.frontmost_app`: the target's name when it is frontmost,
/// else None. Another app's name never leaves the client.
pub fn frontmost_app_name(
    frontmost: Option<TargetBinding>,
    binding: TargetBinding,
    name: &str,
) -> Option<String> {
    (frontmost == Some(binding)).then(|| name.to_string())
}

/// The `ax.elements` envelope: the table of a bound target, bound to the
/// frame it was read from (protocol 3.13).
pub fn ax_elements_envelope(
    table: &str,
    frame_seq: u32,
    frame: [u32; 2],
    elements: Vec<AxElement>,
    truncated: bool,
) -> Envelope {
    Envelope {
        kind: "ax.elements".to_string(),
        id: None,
        session: None,
        ts: None,
        data: serde_json::json!({
            "table": table,
            "frame_seq": frame_seq,
            "frame": frame,
            "elements": elements,
            "truncated": truncated,
        }),
    }
}

/// The `ax.result` envelope: the answer to `ax.query` (protocol 3.13).
pub fn ax_result_envelope(
    query_id: &str,
    app: Option<&str>,
    elements: &[AxElement],
    frame: Option<[u32; 2]>,
) -> Envelope {
    let mut data = serde_json::json!({
        "query_id": query_id,
        "elements": elements,
    });
    if let Some(app) = app {
        data["app"] = serde_json::json!(app);
    }
    if let Some(frame) = frame {
        data["frame"] = serde_json::json!(frame);
    }
    Envelope {
        kind: "ax.result".to_string(),
        id: None,
        session: None,
        ts: None,
        data,
    }
}

/// The `ax.elements` envelope when the table is identical to the last one:
/// the same table id, `unchanged: true`, no elements (upstream send_table).
pub fn ax_elements_unchanged_envelope(table: &str, frame_seq: u32, frame: [u32; 2]) -> Envelope {
    Envelope {
        kind: "ax.elements".to_string(),
        id: None,
        session: None,
        ts: None,
        data: serde_json::json!({
            "table": table,
            "frame_seq": frame_seq,
            "frame": frame,
            "unchanged": true,
        }),
    }
}

// ── background-mode element actions (ported from upstream uia.rs) ──────────

/// What an element line asks of the accessibility backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AxAction {
    Focus,
    Press,
    Insert(String),
}

/// What the backend does through UI Automation for one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiaAct {
    Invoke,
    Toggle,
    Select,
    Expand,
    /// LegacyIAccessiblePattern.DoDefaultAction: the last press fallback.
    DefaultAction,
    Focus,
    /// ValuePattern.SetValue with the whole new value.
    SetValue(String),
}

impl UiaAct {
    /// `observed.via` for the result.
    pub fn via(&self) -> &'static str {
        match self {
            UiaAct::Invoke | UiaAct::Toggle | UiaAct::Select | UiaAct::Expand | UiaAct::DefaultAction => "ax-press",
            UiaAct::Focus => "ax-focus",
            UiaAct::SetValue(_) => "ax-value",
        }
    }
}

/// Pick the pattern for an action, without the pointer (ported from upstream
/// uia::plan_act). `current` is the field's ValuePattern.Value read just
/// before (never for a password field); typed text is appended to it.
/// `background` is the session mode: in Background mode the client must not
/// steal foreground focus (#747), so actions whose whole point is focusing
/// are refused with a recoverable `background_focus` error the planner can
/// work around. Invoke/SetValue still run.
pub fn plan_act(
    e: &UiaElement,
    action: &AxAction,
    current: Option<&str>,
    background: bool,
) -> Result<UiaAct, String> {
    // A password field is never read or typed by element, ever.
    if e.is_password {
        return Err("bad_command: secure text fields are never read or typed by element".into());
    }
    if background {
        let wants_focus = match action {
            AxAction::Focus => true,
            // Press on a field plans to Focus (below): same refusal.
            AxAction::Press => matches!(role(e.control_type), "field" | "combobox" | "document"),
            AxAction::Insert(_) => false,
        };
        if wants_focus {
            return Err("background_focus: focusing would steal the foreground in Background mode; use coordinates or Drive mode".into());
        }
    }
    let p = e.patterns;
    let field = matches!(role(e.control_type), "field" | "combobox" | "document");
    Ok(match action {
        AxAction::Focus => UiaAct::Focus,
        AxAction::Press if p.invoke => UiaAct::Invoke,
        AxAction::Press if p.toggle => UiaAct::Toggle,
        AxAction::Press if p.selection_item => UiaAct::Select,
        AxAction::Press if p.expand_collapse => UiaAct::Expand,
        // "press #N" on a text field focuses it (the planner prompt says so).
        AxAction::Press if field => UiaAct::Focus,
        // Only when no modern pattern is there: one action, chosen here,
        // never a try-and-fall-through.
        AxAction::Press if p.default_action => UiaAct::DefaultAction,
        AxAction::Press => return Err("bad_command: element has no press action".into()),
        AxAction::Insert(text) if p.value => {
            let current = current.ok_or("bad_command: could not read the current field value")?;
            UiaAct::SetValue(format!("{current}{text}"))
        }
        AxAction::Insert(_) => return Err("bad_command: element takes no text".into()),
    })
}

/// The live element the session picked from the table: walked with the same
/// rules as the table (other processes and password subtrees skipped), same
/// role and names, rect within a pixel. None when it is gone.
pub fn locate<'a>(
    roots: &'a [UiaElement],
    el: &AxElement,
    start_time: &dyn Fn(u32) -> Option<u64>,
    target: TargetBinding,
) -> Option<&'a UiaElement> {
    fn walk<'a>(
        e: &'a UiaElement,
        el: &AxElement,
        start_time: &dyn Fn(u32) -> Option<u64>,
        target: TargetBinding,
    ) -> Option<&'a UiaElement> {
        if e.is_password
            || start_time(e.process_id) != Some(target.start_time)
            || e.process_id != target.pid
        {
            return None;
        }
        let n = to_ax(
            &UiaElement {
                children: Vec::new(),
                ..e.clone()
            },
            start_time,
        );
        let close = |a: i64, b: i64| (a - b).abs() <= 1;
        if n.role == el.role
            && (n.title.as_ref(), n.label.as_ref(), n.id.as_ref())
                == (el.title.as_ref(), el.label.as_ref(), el.id.as_ref())
            && close(n.rect[0], el.x)
            && close(n.rect[1], el.y)
            && close(n.rect[2], el.w)
            && close(n.rect[3], el.h)
        {
            return Some(e);
        }
        e.children.iter().find_map(|c| walk(c, el, start_time, target))
    }
    roots.iter().find_map(|r| walk(r, el, start_time, target))
}

// ── Win32 UIA reader side (ported from upstream win/ax.rs, tree only) ──────

#[cfg(target_os = "windows")]
pub mod win32 {
    use super::{
        clip_value, element_table, frame_rect, locate, plan_act, property, to_ax, AxAction, AxNode,
        Patterns, UiaAct, UiaElement,
    };
    use crate::protocol::AxElement;
    use crate::winlist::TargetBinding;
    use windows::core::BSTR;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
        IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
        IUIAutomationLegacyIAccessiblePattern, IUIAutomationSelectionItemPattern,
        IUIAutomationTogglePattern, IUIAutomationValuePattern, TreeScope_Subtree,
        UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ClassNamePropertyId,
        UIA_ControlTypePropertyId, UIA_ExpandCollapsePatternId, UIA_HelpTextPropertyId,
        UIA_InvokePatternId, UIA_IsDialogPropertyId, UIA_IsEnabledPropertyId,
        UIA_IsPasswordPropertyId, UIA_LegacyIAccessiblePatternId, UIA_NamePropertyId,
        UIA_PROPERTY_ID, UIA_ProcessIdPropertyId, UIA_SelectionItemPatternId,
        UIA_TogglePatternId, UIA_ValuePatternId, UIA_WindowIsModalPropertyId,
    };

    // The pure module's ids are the SDK's: checked when this compiles for
    // Windows (ported from upstream win/ax.rs).
    const _: () = {
        assert!(UIA_BoundingRectanglePropertyId.0 == property::BOUNDING_RECTANGLE);
        assert!(UIA_ProcessIdPropertyId.0 == property::PROCESS_ID);
        assert!(UIA_ControlTypePropertyId.0 == property::CONTROL_TYPE);
        assert!(UIA_NamePropertyId.0 == property::NAME);
        assert!(UIA_IsEnabledPropertyId.0 == property::IS_ENABLED);
        assert!(UIA_AutomationIdPropertyId.0 == property::AUTOMATION_ID);
        assert!(UIA_HelpTextPropertyId.0 == property::HELP_TEXT);
        assert!(UIA_IsPasswordPropertyId.0 == property::IS_PASSWORD);
        assert!(UIA_ClassNamePropertyId.0 == property::CLASS_NAME);
        assert!(UIA_WindowIsModalPropertyId.0 == property::WINDOW_IS_MODAL);
        assert!(UIA_IsDialogPropertyId.0 == property::IS_DIALOG);
    };

    /// Bounds of one read, so a huge app cannot stall the session.
    const MAX_NODES: usize = 3000;
    const MAX_DEPTH: usize = 40;

    fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
        move |e| format!("uia: {what}: {e}")
    }

    /// A cached boolean property; false when it is not cached, not supported
    /// or not a boolean.
    unsafe fn cached_bool(e: &IUIAutomationElement, id: i32) -> bool {
        // SAFETY: a cached read on an element from this thread's UIA client.
        unsafe { e.GetCachedPropertyValue(UIA_PROPERTY_ID(id)) }
            .ok()
            .and_then(|v| bool::try_from(&v).ok())
            .unwrap_or(false)
    }

    /// One UIA client + the single cache request (control view, subtree) for
    /// the whole session read. COM must be initialized on this thread
    /// (winapi::ComGuard / winapi::init).
    pub struct UiaReader {
        uia: IUIAutomation,
        cache: IUIAutomationCacheRequest,
        /// Live elements of the last read, indexed by `UiaElement::handle`.
        #[allow(dead_code)]
        store: Vec<IUIAutomationElement>,
    }

    impl UiaReader {
        pub fn new() -> Result<Self, String> {
            // SAFETY: COM is initialized (MTA) on the calling thread.
            unsafe {
                let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                    .map_err(err("CUIAutomation"))?;
                let cache = uia.CreateCacheRequest().map_err(err("cache request"))?;
                for id in property::CACHED {
                    cache
                        .AddProperty(UIA_PROPERTY_ID(id))
                        .map_err(err("cache property"))?;
                }
                for id in property::DIALOG {
                    // An older system refuses IsDialog: the others still tell a dialog.
                    let _ = cache.AddProperty(UIA_PROPERTY_ID(id));
                }
                cache
                    .SetTreeScope(TreeScope_Subtree)
                    .map_err(err("tree scope"))?;
                cache
                    .SetTreeFilter(&uia.ControlViewCondition().map_err(err("control view"))?)
                    .map_err(err("tree filter"))?;
                Ok(UiaReader {
                    uia,
                    cache,
                    store: Vec::new(),
                })
            }
        }

        /// One cached element to the pure struct; its value read only when
        /// allowed (plain fields, never a password field or anything under it).
        fn read(
            &mut self,
            e: &IUIAutomationElement,
            under_password: bool,
            depth: usize,
        ) -> Result<UiaElement, String> {
            // SAFETY: cached reads on an element from this thread's UIA client.
            unsafe {
                let control_type = e.CachedControlType().map(|c| c.0).unwrap_or(0); // unknown: "group"
                // unknown: treat as secret (fail closed)
                let is_password = e.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(true);
                let r = e.CachedBoundingRectangle().unwrap_or_default();
                let mut out = UiaElement {
                    handle: self.store.len(),
                    control_type,
                    name: e.CachedName().map(|s| s.to_string()).unwrap_or_default(),
                    automation_id: e
                        .CachedAutomationId()
                        .map(|s| s.to_string())
                        .unwrap_or_default(),
                    help_text: e.CachedHelpText().map(|s| s.to_string()).unwrap_or_default(),
                    is_enabled: e.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false),
                    is_password,
                    process_id: e.CachedProcessId().unwrap_or(0) as u32,
                    class_name: e.CachedClassName().map(|s| s.to_string()).unwrap_or_default(),
                    is_dialog: cached_bool(e, property::IS_DIALOG),
                    is_modal: cached_bool(e, property::WINDOW_IS_MODAL),
                    // Screen rect for now; mapped to frame pixels by `tree`.
                    rect: [
                        r.left as i64,
                        r.top as i64,
                        (r.right - r.left) as i64,
                        (r.bottom - r.top) as i64,
                    ],
                    ..Default::default()
                };
                self.store.push(e.clone());
                if super::reads_value(control_type, is_password, under_password) {
                    if let Ok(p) =
                        e.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    {
                        if let Ok(v) = p.CurrentValue() {
                            out.value = Some(clip_value(&v.to_string()));
                        }
                    }
                }
                if depth < MAX_DEPTH && self.store.len() < MAX_NODES {
                    if let Ok(children) = e.GetCachedChildren() {
                        let n = children.Length().unwrap_or(0);
                        for i in 0..n {
                            if self.store.len() >= MAX_NODES {
                                break;
                            }
                            if let Ok(c) = children.GetElement(i) {
                                let child = self.read(&c, under_password || is_password, depth + 1)?;
                                out.children.push(child);
                            }
                        }
                    }
                }
                Ok(out)
            }
        }
    }

    fn map_rects(e: &mut UiaElement, region: [f64; 4], frame: [u32; 2]) {
        let r = e.rect;
        e.rect = frame_rect(
            [r[0] as f64, r[1] as f64, r[2] as f64, r[3] as f64],
            region,
            frame,
        );
        for c in &mut e.children {
            map_rects(c, region, frame);
        }
    }

    impl UiaReader {
        /// The bound target's own top-level windows as cached element trees:
        /// only the target is read (Store apps from their CoreWindow), rects
        /// mapped into the frame that shows `region` at `frame`.
        fn read_roots(
            &mut self,
            target: TargetBinding,
            region: [f64; 4],
            frame: [u32; 2],
        ) -> Result<Vec<UiaElement>, String> {
            self.store.clear();
            // The target must still be the same instance: fail closed on exit
            // or pid reuse.
            if crate::winlist::win32::start_time(target.pid) != Some(target.start_time) {
                return Err("uia: the target app exited".into());
            }
            let windows = crate::winlist::win32::windows();
            let classes: Vec<(isize, String)> = crate::winlist::paint_order(&windows, target)
                .into_iter()
                .rev()
                .map(|(hwnd, _)| {
                    (
                        hwnd,
                        crate::winlist::win32::class_name(crate::winlist::win32::hwnd(hwnd)),
                    )
                })
                .collect();
            let classes: Vec<(isize, &str)> = classes.iter().map(|(h, c)| (*h, c.as_str())).collect();
            let mut roots = Vec::new();
            for hwnd in crate::winlist::ax_windows(&classes) {
                // A Store app is read from its CoreWindow: the frame around it
                // belongs to the frame host, and to_ax drops other processes' nodes.
                let (pid, root) = crate::winlist::win32::owner_of(crate::winlist::win32::hwnd(hwnd));
                if pid != target.pid {
                    continue; // changed owner between the list and the read
                }
                // SAFETY: a window of the target, checked just above.
                let root = match unsafe {
                    self.uia
                        .ElementFromHandleBuildCache(crate::winlist::win32::hwnd(root), &self.cache)
                } {
                    Ok(r) => r,
                    Err(_) => continue, // closed between the list and the read
                };
                let mut e = self.read(&root, false, 0)?;
                map_rects(&mut e, region, frame);
                roots.push(e);
            }
            Ok(roots)
        }

        /// The control patterns an element supports, asked at act time.
        fn patterns(e: &IUIAutomationElement) -> Patterns {
            // SAFETY: pattern queries on a live element; failures mean "not supported".
            unsafe {
                Patterns {
                    invoke: e
                        .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                        .is_ok(),
                    toggle: e
                        .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                        .is_ok(),
                    selection_item: e
                        .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                            UIA_SelectionItemPatternId,
                        )
                        .is_ok(),
                    expand_collapse: e
                        .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                            UIA_ExpandCollapsePatternId,
                        )
                        .is_ok(),
                    value: e
                        .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                        .is_ok(),
                    default_action: e
                        .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                            UIA_LegacyIAccessiblePatternId,
                        )
                        .and_then(|p| p.CurrentDefaultAction())
                        .is_ok_and(|a| !a.is_empty()),
                }
            }
        }
    }

    /// The element tree of the bound target as AxNodes.
    pub fn tree(
        target: TargetBinding,
        region: [f64; 4],
        frame: [u32; 2],
    ) -> Result<Vec<AxNode>, String> {
        let mut reader = UiaReader::new()?;
        let roots = reader.read_roots(target, region, frame)?;
        let start = crate::winlist::win32::memo_start_time();
        Ok(roots.iter().map(|e| to_ax(e, &start)).collect())
    }

    /// Execute one element action through UI Automation patterns — never the
    /// pointer (upstream `win/ax.rs` act + `session.rs` run_element): locate
    /// the live element (password subtrees and other processes skipped, rect
    /// within a pixel), re-read the field value for Insert (never a password
    /// field), plan the pattern, execute it. `background` refuses
    /// focus-stealing actions (#747). Returns the `observed.via`.
    pub fn act_element(
        binding: TargetBinding,
        el: &AxElement,
        action: AxAction,
        region: [f64; 4],
        frame: [u32; 2],
    ) -> Result<String, String> {
        let mut reader = UiaReader::new()?;
        let roots = reader.read_roots(binding, region, frame)?;
        let start = crate::winlist::win32::memo_start_time();
        let found = locate(&roots, el, &start, binding).ok_or("stale_target")?;
        let handle = found.handle;
        let mut e = found.clone();
        // The live patterns, asked at act time.
        if let Some(live) = reader.store.get(handle) {
            e.patterns = UiaReader::patterns(live);
        }
        // The current text, to append to (never read for a password field:
        // plan_act refuses those before anything is read or written).
        let current = if matches!(action, AxAction::Insert(_)) && !e.is_password {
            reader.store.get(handle).and_then(|live| {
                // SAFETY: ValuePattern on a live, non-password element.
                unsafe {
                    live.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).ok()
                }
                .and_then(|p| {
                    // SAFETY: a valid pattern on a live element.
                    unsafe { p.CurrentValue().ok() }.map(|v| v.to_string())
                })
            })
        } else {
            None
        };
        let act = plan_act(&e, &action, current.as_deref(), true)?;
        let live = reader.store.get(handle).ok_or("stale_target")?;
        // SAFETY: pattern calls on a live element of the bound target.
        unsafe {
            match &act {
                UiaAct::Invoke => live
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                    .and_then(|p| p.Invoke()),
                UiaAct::Toggle => live
                    .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    .and_then(|p| p.Toggle()),
                UiaAct::Select => live
                    .GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                    .and_then(|p| p.Select()),
                UiaAct::Expand => live
                    .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                    .and_then(|p| p.Expand()),
                UiaAct::DefaultAction => live
                    .GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                        UIA_LegacyIAccessiblePatternId,
                    )
                    .and_then(|p| p.DoDefaultAction()),
                UiaAct::Focus => live.SetFocus(),
                UiaAct::SetValue(v) => live
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|p| p.SetValue(&BSTR::from(v.as_str()))),
            }
        }
        .map_err(err("act"))?;
        Ok(act.via().to_string())
    }

    /// The numbered element table of a bound target (ax.elements payload).
    pub fn collect_table(
        target: TargetBinding,
        region: [f64; 4],
        frame: [u32; 2],
    ) -> Result<(Vec<AxElement>, bool), String> {
        let nodes = tree(target, region, frame)?;
        Ok(element_table(&nodes, target, frame))
    }

    /// The answer to `ax.query`: the bound target's elements, or the
    /// frontmost app's own in a session without a target (protocol 3.13).
    /// Another app's NAME never goes to the brain — only its elements.
    pub fn collect_for_query(
        bound: Option<TargetBinding>,
        frame: Option<[u32; 2]>,
    ) -> Result<(Vec<AxElement>, Option<[u32; 2]>), String> {
        let region = crate::winlist::win32::primary_bounds();
        let frame_dims = frame.unwrap_or([region[2] as u32, region[3] as u32]);
        let binding = match bound {
            Some(b) => b,
            None => {
                let pid = crate::winlist::win32::foreground_pid().ok_or("no frontmost app")?;
                let start = crate::winlist::win32::start_time(pid)
                    .ok_or("frontmost process unreadable")?;
                TargetBinding {
                    pid,
                    start_time: start,
                }
            }
        };
        let nodes = tree(binding, region, frame_dims)?;
        let (elements, _) = element_table(&nodes, binding, frame_dims);
        Ok((elements, Some(frame_dims)))
    }
}

// ── tests (ported from upstream uia.rs + privacy.rs + new envelope tests) ──

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::AxElement;

    fn el(control_type: i32, name: &str, pid: u32, rect: [i64; 4]) -> UiaElement {
        UiaElement {
            control_type,
            name: name.into(),
            is_enabled: true,
            process_id: pid,
            rect,
            ..Default::default()
        }
    }

    fn node(role: &str, title: &str, owner: TargetBinding, rect: [i64; 4]) -> AxNode {
        AxNode {
            role: role.into(),
            title: Some(title.into()),
            enabled: true,
            secure: false,
            owner: Some(owner),
            rect,
            ..Default::default()
        }
    }

    const APP: TargetBinding = TargetBinding {
        pid: 42,
        start_time: 1000,
    };

    #[test]
    fn role_maps_control_types() {
        // The brain treats "field" as a text field that keeps focus; a
        // Document is a whole web page or document.
        assert_eq!(role(control::DOCUMENT), "document");
        assert_eq!(role(control::EDIT), "field");
        assert_eq!(role(control::BUTTON), "button");
        assert_eq!(role(control::SPLIT_BUTTON), "button");
        assert_eq!(role(control::HYPERLINK), "link");
        assert_eq!(role(control::LIST_ITEM), "row");
        assert_eq!(role(control::WINDOW), "window");
        assert_eq!(role(12345), "group", "unknown controls are groups, never listed as controls");
    }

    #[test]
    fn password_fields_and_their_subtrees_never_enter_the_table() {
        let me = TargetBinding {
            pid: 10,
            start_time: 99,
        };
        let mut pw = el(control::EDIT, "Password", 10, [0, 40, 100, 20]);
        pw.is_password = true;
        pw.value = Some("hunter2".into());
        pw.children = vec![el(control::BUTTON, "Under password", 10, [0, 70, 50, 20])];
        let mut window = el(control::WINDOW, "Sign in", 10, [0, 0, 400, 300]);
        window.children = vec![
            el(control::EDIT, "User", 10, [0, 10, 100, 20]),
            pw,
            el(control::BUTTON, "OK", 10, [0, 80, 50, 20]),
            el(control::BUTTON, "Injected", 11, [0, 120, 50, 20]),
        ];
        let start = |pid: u32| Some(if pid == 10 { 99 } else { 1 });
        let node = to_ax(&window, &start);
        // The password field keeps no value, and its subtree is dropped at
        // the mapping itself.
        assert_eq!(node.children[1].value, None);
        assert!(node.children[1].secure);
        assert!(node.children[1].children.is_empty(), "nothing under a password field");
        // The table lists only the target's own enabled controls.
        let (table, _) = element_table(&[node], me, [400, 300]);
        let names: Vec<_> = table
            .iter()
            .map(|e| (e.role.as_str(), e.title.clone().unwrap()))
            .collect();
        assert_eq!(
            names,
            vec![("field", "User".to_string()), ("button", "OK".to_string())],
            "password, its children and other processes are out"
        );
    }

    #[test]
    fn to_ax_never_reports_a_password_value_or_children() {
        let start = |pid: u32| Some(pid as u64);
        let mut field = el(control::EDIT, "Name", 10, [10, 20, 200, 24]);
        field.value = Some("Jev".into());
        let mut pw = el(control::EDIT, "Secret", 10, [10, 60, 200, 24]);
        pw.is_password = true;
        pw.value = Some("hunter2".into());
        pw.children = vec![el(control::TEXT, "hint", 10, [10, 90, 50, 10])];
        let (mapped_field, mapped_pw) = (to_ax(&field, &start), to_ax(&pw, &start));
        assert_eq!(mapped_field.value.as_deref(), Some("Jev"), "plain fields keep their value");
        assert_eq!(mapped_pw.value, None, "a password field never reports a value");
        assert!(mapped_pw.children.is_empty(), "nor does anything under it");
    }

    #[test]
    fn table_is_capped_at_150_with_truncated_flag() {
        let many: Vec<AxNode> = (0..200)
            .map(|i| node("button", "b", APP, [i as i64, 0, 1, 1]))
            .collect();
        let (table, truncated) = element_table(&many, APP, [400, 300]);
        assert_eq!((table.len(), truncated), (MAX_ELEMENTS, true));
        // Numbering is 1-based and contiguous.
        assert_eq!(table[0].n, Some(1));
        assert_eq!(table[MAX_ELEMENTS - 1].n, Some(MAX_ELEMENTS as u32));

        let few: Vec<AxNode> = (0..3)
            .map(|i| node("button", "b", APP, [i as i64, 0, 1, 1]))
            .collect();
        let (table, truncated) = element_table(&few, APP, [400, 300]);
        assert_eq!((table.len(), truncated), (3, false));
    }

    #[test]
    fn reading_order_is_enabled_controls_then_disabled_then_content() {
        let window = AxNode {
            role: "window".into(),
            rect: [0, 0, 400, 300],
            owner: Some(APP),
            children: vec![
                {
                    let mut n = node("button", "disabled", APP, [100, 50, 20, 10]);
                    n.enabled = false;
                    n
                },
                node("button", "enabled", APP, [100, 10, 20, 10]),
                node("text", "para", APP, [10, 5, 100, 10]),
                node("image", "pic", APP, [10, 1, 100, 10]),
            ],
            ..Default::default()
        };
        let (table, _) = element_table(&[window], APP, [400, 300]);
        let titles: Vec<&str> = table.iter().map(|e| e.title.as_deref().unwrap()).collect();
        assert_eq!(
            titles,
            ["enabled", "disabled", "pic", "para"],
            "enabled controls, then disabled, then content by reading order"
        );
        // Disabled elements carry enabled: Some(false); enabled ones omit it.
        assert_eq!(table[1].enabled, Some(false));
        assert_eq!(table[0].enabled, None);
    }

    #[test]
    fn a_button_in_a_dialog_carries_its_text() {
        // The fixture's app instance: pid 10, start time 99 (as upstream).
        let me = TargetBinding {
            pid: 10,
            start_time: 99,
        };
        let start = |pid: u32| (pid == 10).then_some(99);
        let el10 = |control_type: i32, name: &str, rect: [i64; 4]| {
            UiaElement {
                control_type,
                name: name.into(),
                is_enabled: true,
                process_id: 10,
                rect,
                ..Default::default()
            }
        };
        type Mark = fn(&mut UiaElement);
        let dialogs: [(&str, Mark); 4] = [
            ("IsDialog", |d| d.is_dialog = true),
            ("modal window", |d| d.is_modal = true),
            ("Win32 dialog box", |d| d.class_name = DIALOG_CLASS.into()),
            ("pane with IsDialog (a web dialog)", |d| {
                d.control_type = 50033; // Pane
                d.is_dialog = true;
            }),
        ];
        for (what, mark) in dialogs {
            let mut d = el10(control::WINDOW, "Delete report?", [50, 50, 300, 200]);
            mark(&mut d);
            d.children = vec![
                el10(control::TEXT, "This cannot be undone.", [60, 60, 200, 20]),
                el10(control::BUTTON, "OK", [60, 150, 50, 20]),
            ];
            let mut main = el10(control::WINDOW, "Reports", [0, 0, 400, 300]);
            main.children = vec![el10(control::BUTTON, "New", [10, 10, 50, 20]), d];
            let (table, _) = element_table(&[to_ax(&main, &start)], me, [400, 300]);
            let dialog = |t: &str| {
                table
                    .iter()
                    .find(|e| e.title.as_deref() == Some(t))
                    .unwrap()
                    .dialog
                    .clone()
            };
            assert_eq!(
                dialog("OK").as_deref(),
                Some("Delete report? This cannot be undone."),
                "{what}"
            );
            assert_eq!(dialog("New"), None, "{what}: outside the dialog");
        }
        // An ordinary window, and a pane that only has the dialog class name,
        // are not dialogs.
        let mut pane = el10(50033, "x", [0, 0, 1, 1]);
        pane.class_name = DIALOG_CLASS.into();
        assert!(
            !is_dialog(&el10(control::WINDOW, "Reports", [0, 0, 1, 1])) && !is_dialog(&pane)
        );
    }

    #[test]
    fn rects_map_into_the_frame() {
        // A 2560-wide region shown in a 1280-wide frame, offset by its origin.
        assert_eq!(
            frame_rect([300.0, 200.0, 100.0, 40.0], [100.0, 100.0, 2560.0, 1600.0], [1280, 800]),
            [100, 50, 50, 20]
        );
        assert_eq!(
            frame_rect([0.0, 0.0, 10.0, 10.0], [0.0, 0.0, 100.0, 100.0], [100, 100]),
            [0, 0, 10, 10]
        );
    }

    #[test]
    fn values_are_read_for_plain_fields_only() {
        assert!(reads_value(control::EDIT, false, false));
        assert!(!reads_value(control::EDIT, true, false), "password field");
        assert!(!reads_value(control::EDIT, false, true), "under a password field");
        assert!(!reads_value(control::BUTTON, false, false));
        assert!(!reads_value(control::DOCUMENT, false, false), "documents can be huge");
        assert_eq!(clip_value(&"x".repeat(500)).len(), MAX_VALUE_CHARS);
        assert_eq!(clip_value("hi"), "hi");
        assert!(
            !property::CACHED.contains(&30045) && !property::DIALOG.contains(&30045),
            "the value is never in the cache request"
        );
    }

    #[test]
    fn ax_elements_envelope_serializes_to_the_protocol_shape() {
        let element = AxElement {
            n: Some(1),
            role: "button".into(),
            title: Some("OK".into()),
            x: 10,
            y: 20,
            w: 50,
            h: 20,
            ..Default::default()
        };
        let env = ax_elements_envelope("t1", 17, [1280, 800], vec![element], true);
        assert_eq!(env.kind, "ax.elements");
        let json = serde_json::to_value(&env).unwrap();
        assert_eq!(json["data"]["table"], "t1");
        assert_eq!(json["data"]["frame_seq"], 17);
        assert_eq!(json["data"]["frame"], serde_json::json!([1280, 800]));
        assert_eq!(json["data"]["truncated"], true);
        let elements = json["data"]["elements"].as_array().unwrap();
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["n"], 1);
        assert_eq!(elements[0]["role"], "button");
        assert_eq!(elements[0]["title"], "OK");
        assert_eq!(elements[0]["x"], 10);
        assert!(
            elements[0].get("enabled").is_none(),
            "enabled is omitted when the element is enabled"
        );
    }

    #[test]
    fn ax_result_envelope_serializes_for_ax_query() {
        let element = AxElement {
            role: "field".into(),
            title: Some("Search".into()),
            enabled: Some(false),
            x: 700,
            y: 130,
            w: 68,
            h: 28,
            ..Default::default()
        };
        let env = ax_result_envelope("ax_1", Some("FixtureApp"), &[element], Some([1280, 800]));
        assert_eq!(env.kind, "ax.result");
        let json = serde_json::to_value(&env).unwrap();
        assert_eq!(json["data"]["query_id"], "ax_1");
        assert_eq!(json["data"]["app"], "FixtureApp");
        assert_eq!(json["data"]["frame"], serde_json::json!([1280, 800]));
        let elements = json["data"]["elements"].as_array().unwrap();
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["enabled"], false, "a disabled element says so");

        // Without an app and a frame, both fields are absent.
        let bare = ax_result_envelope("ax_2", None, &[], None);
        let json = serde_json::to_value(&bare).unwrap();
        assert!(json["data"].get("app").is_none());
        assert!(json["data"].get("frame").is_none());
        assert_eq!(json["data"]["query_id"], "ax_2");
    }

    // ── background element actions (ported from upstream uia.rs tests) ─────

    fn fixture() -> (UiaElement, TargetBinding) {
        let me = TargetBinding {
            pid: 10,
            start_time: 99,
        };
        let mut field = UiaElement {
            handle: 1,
            control_type: control::EDIT,
            name: "Name".into(),
            is_enabled: true,
            process_id: 10,
            rect: [10, 20, 200, 24],
            ..Default::default()
        };
        field.patterns.value = true;
        let mut button = UiaElement {
            handle: 2,
            control_type: control::BUTTON,
            name: "Press me".into(),
            is_enabled: true,
            process_id: 10,
            rect: [10, 100, 90, 30],
            ..Default::default()
        };
        button.patterns.invoke = true;
        let mut pw = UiaElement {
            handle: 3,
            control_type: control::EDIT,
            name: "Press me".into(),
            is_password: true,
            is_enabled: true,
            process_id: 10,
            rect: [10, 100, 90, 30],
            ..Default::default()
        };
        pw.patterns = Patterns {
            invoke: true,
            value: true,
            ..Default::default()
        };
        let window = UiaElement {
            handle: 0,
            control_type: control::WINDOW,
            name: "Fixture".into(),
            is_enabled: true,
            process_id: 10,
            rect: [0, 0, 400, 300],
            children: vec![pw, field, button],
            ..Default::default()
        };
        (window, me)
    }

    #[test]
    fn actions_pick_a_pattern_without_the_pointer() {
        let (window, _) = fixture();
        let [pw, field, button] = [&window.children[0], &window.children[1], &window.children[2]];
        assert_eq!(plan_act(button, &AxAction::Press, None, false).unwrap(), UiaAct::Invoke);
        assert_eq!(
            plan_act(button, &AxAction::Focus, None, false).unwrap().via(),
            "ax-focus"
        );
        assert!(plan_act(button, &AxAction::Insert("x".into()), None, false).is_err());
        assert_eq!(plan_act(field, &AxAction::Press, None, false).unwrap(), UiaAct::Focus);
        let insert = AxAction::Insert("lo".into());
        let set = plan_act(field, &insert, Some("hel"), false).unwrap();
        assert_eq!((set.via(), set), ("ax-value", UiaAct::SetValue("hello".into())));
        let empty = plan_act(field, &insert, Some(""), false).unwrap();
        assert_eq!(empty, UiaAct::SetValue("lo".into()));
        assert!(plan_act(field, &insert, None, false).is_err());
        // Never a password field, for anything.
        assert!(plan_act(pw, &AxAction::Insert("secret".into()), None, false).is_err());
        assert!(plan_act(pw, &AxAction::Press, None, false).is_err());
        let mut check = UiaElement {
            control_type: control::CHECK_BOX,
            ..Default::default()
        };
        check.patterns.toggle = true;
        assert_eq!(plan_act(&check, &AxAction::Press, None, false).unwrap(), UiaAct::Toggle);
        let text = UiaElement {
            control_type: control::TEXT,
            ..Default::default()
        };
        assert!(plan_act(&text, &AxAction::Press, None, false).is_err());
    }

    #[test]
    fn default_action_is_the_last_press_fallback_and_never_for_passwords() {
        // A classic Win32 control with only LegacyIAccessible: pressable without the pointer.
        let mut legacy = UiaElement {
            control_type: control::BUTTON,
            ..Default::default()
        };
        legacy.patterns.default_action = true;
        let act = plan_act(&legacy, &AxAction::Press, None, false).unwrap();
        assert_eq!((act.via(), act), ("ax-press", UiaAct::DefaultAction));
        // A modern pattern always wins; a text field is still focused, not "pressed".
        legacy.patterns.invoke = true;
        assert_eq!(
            plan_act(&legacy, &AxAction::Press, None, false).unwrap(),
            UiaAct::Invoke
        );
        let mut field = UiaElement {
            control_type: control::EDIT,
            ..Default::default()
        };
        field.patterns.default_action = true;
        assert_eq!(plan_act(&field, &AxAction::Press, None, false).unwrap(), UiaAct::Focus);
        // Never on a password field, and never for typing.
        let mut pw = UiaElement {
            control_type: control::EDIT,
            is_password: true,
            ..Default::default()
        };
        pw.patterns.default_action = true;
        assert!(plan_act(&pw, &AxAction::Press, None, false).is_err());
        let mut other = UiaElement {
            control_type: control::BUTTON,
            ..Default::default()
        };
        other.patterns.default_action = true;
        assert!(plan_act(&other, &AxAction::Insert("x".into()), None, false).is_err());
    }

    #[test]
    fn background_refuses_focus_stealing_actions() {
        // #747: in Background mode, Focus and Press-on-a-field (which plans
        // to Focus) would steal the foreground window. Refuse recoverably.
        let button = UiaElement {
            control_type: control::BUTTON,
            patterns: Patterns {
                invoke: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let field = UiaElement {
            control_type: control::EDIT,
            patterns: Patterns {
                value: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let err = plan_act(&button, &AxAction::Focus, None, true).unwrap_err();
        assert!(err.starts_with("background_focus"), "{err}");
        let err = plan_act(&field, &AxAction::Press, None, true).unwrap_err();
        assert!(err.starts_with("background_focus"), "{err}");
        // Invoke and SetValue still run in Background.
        assert_eq!(plan_act(&button, &AxAction::Press, None, true).unwrap(), UiaAct::Invoke);
        assert!(matches!(
            plan_act(&field, &AxAction::Insert("x".into()), Some(""), true).unwrap(),
            UiaAct::SetValue(_)
        ));
        // Drive mode (background=false) keeps Focus.
        assert_eq!(plan_act(&button, &AxAction::Focus, None, false).unwrap(), UiaAct::Focus);
    }

    #[test]
    fn locate_finds_the_table_element_and_never_a_password_field() {
        let (window, me) = fixture();
        let start = |pid: u32| (pid == 10).then_some(99);
        let (table, _) = element_table(&[to_ax(&window, &start)], me, [400, 300]);
        let button = table.iter().find(|e| e.role == "button").unwrap();
        // The password field has the same name and rect; it is skipped, the button found.
        assert_eq!(
            locate(std::slice::from_ref(&window), button, &start, me)
                .unwrap()
                .handle,
            2
        );
        let mut moved = button.clone();
        moved.y += 5;
        assert!(locate(std::slice::from_ref(&window), &moved, &start, me).is_none());
        let reused = TargetBinding { pid: 10, start_time: 1 };
        assert!(
            locate(std::slice::from_ref(&window), button, &start, reused).is_none(),
            "pid reused"
        );
    }

    #[test]
    fn ax_elements_unchanged_envelope_carries_the_id_and_no_elements() {
        let env = ax_elements_unchanged_envelope("t3", 17, [1280, 800]);
        assert_eq!(env.kind, "ax.elements");
        let json = serde_json::to_value(&env).unwrap();
        assert_eq!(json["data"]["table"], "t3");
        assert_eq!(json["data"]["frame_seq"], 17);
        assert_eq!(json["data"]["frame"], serde_json::json!([1280, 800]));
        assert_eq!(json["data"]["unchanged"], true);
        assert!(json["data"].get("elements").is_none(), "no elements when unchanged");
        assert!(json["data"].get("truncated").is_none());
    }

    #[test]
    fn frontmost_app_name_only_for_the_target() {
        let target = TargetBinding {
            pid: 42,
            start_time: 1000,
        };
        assert_eq!(
            frontmost_app_name(Some(target), target, "notepad"),
            Some("notepad".to_string())
        );
        assert_eq!(frontmost_app_name(None, target, "notepad"), None);
        let other = TargetBinding { pid: 7, start_time: 5 };
        assert_eq!(
            frontmost_app_name(Some(other), target, "notepad"),
            None,
            "another app's name never leaves the client"
        );
        // A reused pid: the frontmost instance is not the bound one.
        let reused = TargetBinding {
            pid: 42,
            start_time: 2000,
        };
        assert_eq!(frontmost_app_name(Some(reused), target, "notepad"), None);
    }
}
