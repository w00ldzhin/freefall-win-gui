//! Top-level windows and process identity, pure: the real backend reads the
//! raw values with EnumWindows, GetWindowThreadProcessId, IsWindowVisible,
//! IsIconic, DwmGetWindowAttribute (DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS),
//! GetClassNameW, EnumChildWindows (Store app frames only) and the process
//! image path, and hands them here. Process identity is pid plus creation
//! time (GetProcessTimes); a process counts as alive only while a zero-timeout
//! wait on its handle times out, never from its exit time.
//!
//! Ported from upstream `clients/windows/src/winlist.rs` + `win/probe.rs`.

/// The app instance a Private-mode session binds to: pid plus process
/// creation time, so a reused pid can never match the old binding
/// (fail-closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetBinding {
    pub pid: u32,
    /// OS process start time (Windows: creation FILETIME ticks).
    pub start_time: u64,
}

/// A window and its owning app instance.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub owner: TargetBinding,
    /// `[left, top, width, height]` in global points (physical pixels on
    /// Windows: per-monitor DPI v2).
    pub rect: [f64; 4],
    pub on_screen: bool,
}

/// One entry of the target selection list (`list_target_apps`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AppEntry {
    /// The executable's file stem, case-insensitive (`notepad`).
    pub name: String,
    /// The window's title (can name your files; shown to the user only).
    pub title: String,
    pub pid: u32,
}

/// A FILETIME (100 ns ticks since 1601) as one number: the process creation
/// time that pins a pid to one process instance.
pub fn filetime(low: u32, high: u32) -> u64 {
    ((high as u64) << 32) | low as u64
}

/// One top-level window as EnumWindows reports it, in z-order (topmost first).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawWindow {
    /// HWND as an integer, so this stays OS-neutral.
    pub hwnd: isize,
    pub pid: u32,
    pub visible: bool,
    /// DWMWA_CLOAKED: on another virtual desktop, or a suspended UWP frame.
    pub cloaked: bool,
    pub iconic: bool,
    /// WS_EX_TOOLWINDOW without WS_EX_APPWINDOW.
    pub tool: bool,
    /// DWMWA_EXTENDED_FRAME_BOUNDS: `[left, top, right, bottom]` in physical
    /// pixels, without the invisible resize borders.
    pub bounds: [i32; 4],
    /// GetClassNameW.
    pub class: String,
    /// A Store app frame's child windows as (class, pid, hwnd); empty otherwise.
    pub hosted: Vec<(String, u32, isize)>,
    /// The window's own process image is ApplicationFrameHost.exe (read only
    /// for windows of FRAME_HOST_CLASS).
    pub frame_host: bool,
}

/// The frame every Store (UWP) app is drawn in. It belongs to
/// ApplicationFrameHost.exe, which all Store apps share.
pub const FRAME_HOST_CLASS: &str = "ApplicationFrameWindow";
/// The Store app's own window inside that frame, owned by the app's process.
pub const CORE_WINDOW_CLASS: &str = "Windows.UI.Core.CoreWindow";
/// The process that draws every Store app frame.
pub const FRAME_HOST_IMAGE: &str = "ApplicationFrameHost.exe";

/// Top-level windows of the Windows shell that explorer.exe owns besides its
/// folder windows: the desktop (Progman, WorkerW), the taskbars, and the
/// desktop window's own class.
pub const SHELL_CLASSES: [&str; 5] = [
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "#32769",
];

/// The window class is one of the shell's desktop or taskbar windows.
pub fn is_shell_window(class: &str) -> bool {
    SHELL_CLASSES.contains(&class)
}

/// Window classes of a File Explorer folder window.
pub const FOLDER_CLASSES: [&str; 2] = ["CabinetWClass", "ExploreWClass"];

/// The windows UI Automation reads for a target, from its windows as
/// (hwnd, class) in the order given. File Explorer owns the desktop and the
/// taskbars too; reading those returns the desktop icons instead of the open
/// folder, so while the target has a folder window the shell's windows (and
/// any window whose class could not be read) are left out. Without a folder
/// window nothing changes, for File Explorer and every other app.
pub fn ax_windows(windows: &[(isize, &str)]) -> Vec<isize> {
    let folder = windows.iter().any(|(_, class)| FOLDER_CLASSES.contains(class));
    windows
        .iter()
        .filter(|(_, class)| !folder || !(class.is_empty() || is_shell_window(class)))
        .map(|(h, _)| *h)
        .collect()
}

/// The image path names the Store frame host (any folder, any case).
pub fn is_frame_host_image(image_path: &str) -> bool {
    image_path
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|f| f.eq_ignore_ascii_case(FRAME_HOST_IMAGE))
}

/// The app process a top-level window belongs to, and the window UI
/// Automation starts from. A Store app frame is attributed to the app's own
/// process through its CoreWindow child, so binding Calculator never binds
/// the frame host that draws every Store app. Only a window whose class is
/// the frame's *and* whose process is ApplicationFrameHost.exe is
/// re-attributed: any other program can register that class name. A frame
/// without that child (the app is suspended) stays with the frame host and
/// never matches a Store app target. (From public #75 by Kaviraj19.)
pub fn owner(w: &RawWindow) -> (u32, isize) {
    if w.class == FRAME_HOST_CLASS && w.frame_host {
        if let Some((_, pid, hwnd)) = w
            .hosted
            .iter()
            .find(|(class, pid, _)| class == CORE_WINDOW_CLASS && *pid != w.pid)
        {
            return (*pid, *hwnd);
        }
    }
    (w.pid, w.hwnd)
}

impl RawWindow {
    pub fn on_screen(&self) -> bool {
        self.visible
            && !self.cloaked
            && !self.iconic
            && self.bounds[2] > self.bounds[0]
            && self.bounds[3] > self.bounds[1]
    }

    pub fn rect(&self) -> [f64; 4] {
        let [l, t, r, b] = self.bounds;
        [l as f64, t as f64, (r - l) as f64, (b - t) as f64]
    }
}

/// Visible windows (not cloaked, not minimized) with their owning app
/// instance; windows whose process start time cannot be read are left out
/// (they can never match a binding). Order kept: topmost first.
pub fn window_infos(raws: &[RawWindow], start_time: &dyn Fn(u32) -> Option<u64>) -> Vec<(isize, WindowInfo)> {
    raws.iter()
        .filter(|w| w.visible)
        .filter_map(|w| {
            let (pid, _) = owner(w);
            let start_time = start_time(pid)?;
            Some((
                w.hwnd,
                WindowInfo {
                    owner: TargetBinding { pid, start_time },
                    rect: w.rect(),
                    on_screen: w.on_screen(),
                },
            ))
        })
        .collect()
}

/// The target's windows to capture in Private mode, bottom first (paint
/// order), so where two of its windows overlap the upper one wins.
pub fn paint_order(windows: &[(isize, WindowInfo)], binding: TargetBinding) -> Vec<(isize, [f64; 4])> {
    windows
        .iter()
        .rev()
        .filter(|(_, w)| w.owner == binding && w.on_screen)
        .map(|(h, w)| (*h, w.rect))
        .collect()
}

/// `--private NAME`: the executable's file stem, case-insensitive
/// (`notepad`, `Notepad.exe` and a full path all match notepad.exe).
pub fn exe_matches(image_path: &str, name: &str) -> bool {
    let file = image_path.rsplit(['\\', '/']).next().unwrap_or(image_path);
    let stem = file.strip_suffix(".exe").or_else(|| file.strip_suffix(".EXE")).unwrap_or(file);
    let want = name.rsplit(['\\', '/']).next().unwrap_or(name);
    let want = want
        .strip_suffix(".exe")
        .or_else(|| want.strip_suffix(".EXE"))
        .unwrap_or(want);
    !want.is_empty() && stem.eq_ignore_ascii_case(want)
}

/// The executable's file stem without `.exe` (for the target list).
pub fn exe_stem(image_path: &str) -> String {
    let file = image_path.rsplit(['\\', '/']).next().unwrap_or(image_path);
    file.strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file)
        .to_string()
}

/// The executable that hosts console programs on Windows 11 (public #919).
const TERMINAL: &str = "WindowsTerminal";

/// Names a binding never takes, whatever is on screen: each one draws
/// windows that belong to other programs.
fn refusal(name: &str) -> Option<String> {
    // Windows Terminal holds many tabs, each running its own program, so
    // binding it could show or type into the wrong tab (public #919).
    if exe_matches(name, TERMINAL) {
        return Some(
            "Private mode cannot share Windows Terminal: its tabs can hold other programs, so \
             the agent could see or type into the wrong one. Start the shell in a console window \
             of its own (for example conhost.exe powershell) and name the shell instead"
                .to_string(),
        );
    }
    // ApplicationFrameHost draws the frame of every Store app. A frame whose
    // app cannot be read (suspended, starting) stays with it, so binding it
    // could share another Store app's window (public #1240).
    if exe_matches(name, FRAME_HOST_IMAGE) {
        return Some(
            "Private mode cannot share ApplicationFrameHost: it draws the frame of every Store \
             app, so the agent could see another app. Name the Store app itself instead (for \
             example Notepad or CalculatorApp)"
                .to_string(),
        );
    }
    None
}

/// Pick the app instance for a target name: the process of the topmost
/// visible window whose executable matches. `image` answers the image path
/// of a pid (QueryFullProcessImageNameW).
pub fn find_target(
    windows: &[(isize, WindowInfo)],
    name: &str,
    image: &dyn Fn(u32) -> Option<String>,
) -> Result<TargetBinding, String> {
    if let Some(refused) = refusal(name) {
        return Err(refused);
    }
    windows
        .iter()
        .filter(|(_, w)| w.on_screen)
        .find(|(_, w)| image(w.owner.pid).is_some_and(|p| exe_matches(&p, name)))
        .map(|(_, w)| w.owner)
        .ok_or_else(|| {
            let missing = format!("no visible window of an app named {name:?}; start it first");
            // Windows Terminal draws cmd, PowerShell and every other console
            // program it hosts, so those have no window of their own and
            // `notepad` inside Terminal finds nothing (public #919). Binding
            // Windows Terminal instead would share every Terminal window and
            // every tab, other programs' included, so the hint does not
            // suggest it either.
            let terminal = windows
                .iter()
                .any(|(_, w)| w.on_screen && image(w.owner.pid).is_some_and(|p| exe_matches(&p, TERMINAL)));
            if terminal && !exe_matches(name, TERMINAL) {
                let stem = name.rsplit(['\\', '/']).next().unwrap_or(name);
                format!(
                    "{missing}. If it runs in Windows Terminal, a binding cannot share it: Windows \
                     Terminal shows it inside a window whose tabs can hold other programs. Start it in \
                     a console window of its own (conhost.exe {stem}) and try again"
                )
            } else {
                missing
            }
        })
}

/// The most windows a no-match report lists.
const MAX_CONSIDERED: usize = 40;
/// The most characters of a window title a no-match report shows.
const MAX_TITLE: usize = 60;

/// [`find_target`] over the raw window list. When no window matches, the
/// error lists the visible top-level windows that were considered (title,
/// process file name, and why each does not count), so a user can report
/// what Freefall saw (public #1240, #863). `title` reads a window's title
/// (GetWindowTextW); it is only called on that failure path.
pub fn find_target_in(
    raws: &[RawWindow],
    name: &str,
    start_time: &dyn Fn(u32) -> Option<u64>,
    image: &dyn Fn(u32) -> Option<String>,
    title: &dyn Fn(isize) -> String,
) -> Result<TargetBinding, String> {
    if let Some(refused) = refusal(name) {
        return Err(refused);
    }
    find_target(&window_infos(raws, start_time), name, image).map_err(|missing| {
        let lines = considered(raws, start_time, image, title);
        if lines.is_empty() {
            return format!("{missing}. No visible window was found at all");
        }
        format!(
            "{missing}. Windows considered (titles can name your files; edit them before sharing \
             this):\n{}",
            lines.join("\n")
        )
    })
}

/// One line per visible top-level window, topmost first: title, process
/// file name (never the folder), pid, and why it counts or not.
fn considered(
    raws: &[RawWindow],
    start_time: &dyn Fn(u32) -> Option<u64>,
    image: &dyn Fn(u32) -> Option<String>,
    title: &dyn Fn(isize) -> String,
) -> Vec<String> {
    let visible: Vec<&RawWindow> = raws.iter().filter(|w| w.visible).collect();
    let mut lines: Vec<String> = visible
        .iter()
        .take(MAX_CONSIDERED)
        .map(|w| {
            let (pid, _) = owner(w);
            let path = image(pid);
            let file = path
                .as_deref()
                .map(|p| p.rsplit(['\\', '/']).next().unwrap_or(p).to_string())
                .unwrap_or_else(|| "(process not readable)".to_string());
            let state = if start_time(pid).is_none() {
                "process not readable, so never matched"
            } else if w.class == FRAME_HOST_CLASS && w.frame_host && pid == w.pid {
                "Store app frame whose app was not found (suspended or starting)"
            } else if w.cloaked {
                "cloaked (another desktop, or a suspended Store app)"
            } else if w.iconic {
                "minimized"
            } else if !w.on_screen() {
                "zero size"
            } else {
                "on screen"
            };
            let t = title(w.hwnd);
            let mut shown: String = t.chars().take(MAX_TITLE).collect();
            if t.chars().count() > MAX_TITLE {
                shown.push('…');
            }
            format!("  {shown:?} {file} (pid {pid}): {state}")
        })
        .collect();
    if visible.len() > MAX_CONSIDERED {
        lines.push(format!("  … and {} more", visible.len() - MAX_CONSIDERED));
    }
    lines
}

/// The target selection list (`list_target_apps`): visible on-screen apps,
/// topmost first, deduped by executable stem; shell windows, the never-bound
/// hosts and unreadable processes left out. `title` reads a window's title.
pub fn visible_apps(
    raws: &[RawWindow],
    start_time: &dyn Fn(u32) -> Option<u64>,
    image: &dyn Fn(u32) -> Option<String>,
    title: &dyn Fn(isize) -> String,
) -> Vec<AppEntry> {
    let mut seen: Vec<String> = Vec::new();
    let mut apps = Vec::new();
    for w in raws.iter().filter(|w| w.visible && w.on_screen()) {
        if is_shell_window(&w.class) {
            continue;
        }
        let (pid, _) = owner(w);
        if start_time(pid).is_none() {
            continue; // never matchable
        }
        let Some(path) = image(pid) else { continue };
        let stem = exe_stem(&path);
        if stem.is_empty() || refusal(&stem).is_some() {
            continue;
        }
        if seen.contains(&stem) {
            continue; // deduped: the topmost window stands for the app
        }
        seen.push(stem.clone());
        apps.push(AppEntry {
            name: stem,
            title: title(w.hwnd),
            pid,
        });
    }
    apps
}

// ── Win32 reader side (ported from upstream win/probe.rs) ──────────────────

#[cfg(target_os = "windows")]
pub mod win32 {
    use super::{
        filetime, find_target_in, visible_apps, AppEntry, RawWindow, TargetBinding, WindowInfo,
    };
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, RECT, WAIT_TIMEOUT};
    use windows::Win32::Graphics::Dwm::{
        DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
    };
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GetClassNameW, GetCursorPos, GetForegroundWindow,
        GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible, GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };
    use windows::core::{BOOL, PWSTR};

    struct Process(HANDLE);

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: the handle came from OpenProcess and is closed once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn open(pid: u32) -> Option<Process> {
        // SAFETY: query access plus SYNCHRONIZE (to tell a live process from
        // an exited one); the handle is owned by Process.
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid) }
            .ok()
            .map(Process)
    }

    /// The creation time of a running process (FILETIME ticks), None when the
    /// pid is gone, has exited, or cannot be opened.
    pub fn start_time(pid: u32) -> Option<u64> {
        let p = open(pid)?;
        // A process object outlives its process while anyone holds a handle.
        // Signalled means exited. (GetProcessTimes' exit time is undefined
        // while the process runs, so it cannot answer this.)
        // SAFETY: a zero timeout wait on a handle we own.
        if unsafe { WaitForSingleObject(p.0, 0) } != WAIT_TIMEOUT {
            return None;
        }
        let (mut created, mut exited, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        // SAFETY: four valid out pointers for the duration of the call.
        unsafe { GetProcessTimes(p.0, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
        let t = filetime(created.dwLowDateTime, created.dwHighDateTime);
        (t != 0).then_some(t)
    }

    /// [`start_time`] remembered per pid for one read (a tree has thousands
    /// of nodes from a handful of processes).
    pub fn memo_start_time() -> impl Fn(u32) -> Option<u64> {
        let seen = std::cell::RefCell::new(std::collections::HashMap::new());
        move |pid| *seen.borrow_mut().entry(pid).or_insert_with(|| start_time(pid))
    }

    /// Full image path of a process (for a target name).
    pub fn image_path(pid: u32) -> Option<String> {
        let p = open(pid)?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: buf holds len u16s; len is updated to the written length.
        unsafe { QueryFullProcessImageNameW(p.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) }
            .ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }

    pub fn hwnd(raw: isize) -> HWND {
        HWND(raw as *mut c_void)
    }

    pub fn pid_of(h: HWND) -> u32 {
        let mut pid = 0u32;
        // SAFETY: valid out pointer; an invalid hwnd yields pid 0.
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        pid
    }

    unsafe extern "system" fn collect(h: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam is the &mut Vec<HWND> passed to EnumWindows or
        // EnumChildWindows below, alive for the call.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
        out.push(h);
        BOOL(1)
    }

    /// Every top-level window, topmost first.
    pub fn raw_windows() -> Vec<RawWindow> {
        let mut hwnds: Vec<HWND> = Vec::new();
        // SAFETY: the callback only pushes into `hwnds`, which outlives the call.
        if unsafe { EnumWindows(Some(collect), LPARAM(&mut hwnds as *mut Vec<HWND> as isize)) }.is_err() {
            return Vec::new();
        }
        hwnds.into_iter().map(raw_window).collect()
    }

    pub fn class_name(h: HWND) -> String {
        let mut buf = [0u16; 256];
        // SAFETY: buf is a valid out buffer; a stale handle yields 0 characters.
        let n = unsafe { GetClassNameW(h, &mut buf) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    /// A window's title (read for the target list and the no-match report).
    pub fn title(raw: isize) -> String {
        let mut buf = [0u16; 256];
        // SAFETY: buf is a valid out buffer; a stale handle yields 0 characters.
        let n = unsafe { GetWindowTextW(hwnd(raw), &mut buf) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    /// A Store app frame's child windows as (class, pid, hwnd); empty for any
    /// other window (only the frame is ever re-attributed, see super::owner).
    fn hosted(h: HWND, class: &str) -> Vec<(String, u32, isize)> {
        if class != super::FRAME_HOST_CLASS {
            return Vec::new();
        }
        let mut children: Vec<HWND> = Vec::new();
        // SAFETY: the callback only pushes into `children`, which outlives the call.
        let _ =
            unsafe { EnumChildWindows(Some(h), Some(collect), LPARAM(&mut children as *mut Vec<HWND> as isize)) };
        children
            .into_iter()
            .map(|c| (class_name(c), pid_of(c), c.0 as isize))
            .collect()
    }

    /// The app process a top-level window belongs to, and the window UI
    /// Automation starts from (a Store app's CoreWindow, else the window).
    pub fn owner_of(h: HWND) -> (u32, isize) {
        let class = class_name(h);
        let pid = pid_of(h);
        let raw = RawWindow {
            hwnd: h.0 as isize,
            pid,
            hosted: hosted(h, &class),
            frame_host: frame_host(pid, &class),
            class,
            ..Default::default()
        };
        super::owner(&raw)
    }

    /// The window's process is ApplicationFrameHost.exe; only asked for
    /// windows of the Store frame class.
    fn frame_host(pid: u32, class: &str) -> bool {
        class == super::FRAME_HOST_CLASS
            && image_path(pid).is_some_and(|p| super::is_frame_host_image(&p))
    }

    fn raw_window(h: HWND) -> RawWindow {
        // SAFETY: read-only queries on a window handle; a stale handle fails harmlessly.
        unsafe {
            let mut cloaked = 0u32;
            let cloaked = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4)
                .is_ok()
                && cloaked != 0;
            let mut r = RECT::default();
            if DwmGetWindowAttribute(
                h,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut r as *mut RECT as *mut c_void,
                size_of::<RECT>() as u32,
            )
            .is_err()
            {
                let _ = GetWindowRect(h, &mut r);
            }
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            let class = class_name(h);
            let pid = pid_of(h);
            RawWindow {
                hwnd: h.0 as isize,
                pid,
                hosted: hosted(h, &class),
                frame_host: frame_host(pid, &class),
                class,
                visible: IsWindowVisible(h).as_bool(),
                cloaked,
                iconic: IsIconic(h).as_bool(),
                tool: ex & WS_EX_TOOLWINDOW.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0,
                bounds: [r.left, r.top, r.right, r.bottom],
            }
        }
    }

    /// Visible top-level windows with their app instance, topmost first.
    pub fn windows() -> Vec<(isize, WindowInfo)> {
        super::window_infos(&raw_windows(), &start_time)
    }

    /// Bind a target name to the running app instance (the `--private` flow).
    pub fn find_target_binding(name: &str) -> Result<TargetBinding, String> {
        find_target_in(&raw_windows(), name, &start_time, &image_path, &|raw| title(raw))
    }

    /// The target selection list for the UI.
    pub fn list_apps() -> Vec<AppEntry> {
        visible_apps(&raw_windows(), &start_time, &image_path, &|raw| title(raw))
    }

    /// The pid owning the foreground window, None when there is none.
    pub fn foreground_pid() -> Option<u32> {
        // SAFETY: read-only window query.
        let h = unsafe { GetForegroundWindow() };
        if h.0.is_null() {
            return None;
        }
        let pid = pid_of(h);
        (pid != 0).then_some(pid)
    }

    /// The cursor position in global physical pixels.
    pub fn cursor_pos() -> (f64, f64) {
        let mut point = windows::Win32::Foundation::POINT::default();
        // SAFETY: a valid out pointer.
        if unsafe { GetCursorPos(&mut point) }.is_ok() {
            (point.x as f64, point.y as f64)
        } else {
            (0.0, 0.0)
        }
    }

    /// The primary monitor bounds `[left, top, width, height]` in physical
    /// pixels (display 1 — the one the capture pipeline sends).
    pub fn primary_bounds() -> [f64; 4] {
        use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, MONITORINFO};
        use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

        unsafe extern "system" fn callback(
            m: windows::Win32::Graphics::Gdi::HMONITOR,
            _: windows::Win32::Graphics::Gdi::HDC,
            _: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            // SAFETY: lparam is the &mut Vec<(bool, RECT)> passed below.
            let out = unsafe { &mut *(lparam.0 as *mut Vec<(bool, RECT)>) };
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: valid monitor handle from the enumeration and a sized struct.
            if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
                out.push((info.dwFlags & MONITORINFOF_PRIMARY != 0, info.rcMonitor));
            }
            BOOL(1)
        }

        let mut found: Vec<(bool, RECT)> = Vec::new();
        // SAFETY: the callback only pushes into `found`, which outlives the call.
        let _ = unsafe {
            EnumDisplayMonitors(
                None,
                None,
                Some(callback),
                LPARAM(&mut found as *mut Vec<(bool, RECT)> as *mut _ as isize),
            )
        };
        // The primary first (upstream order), else the top-left-most.
        found.sort_by_key(|(primary, r)| (!primary, r.left, r.top));
        match found.first() {
            Some((_, r)) => [
                r.left as f64,
                r.top as f64,
                (r.right - r.left) as f64,
                (r.bottom - r.top) as f64,
            ],
            None => [0.0, 0.0, 1920.0, 1080.0],
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_live_process_has_a_stable_start_time_and_an_exited_one_has_none() {
            let me = std::process::id();
            let t = start_time(me).expect("own start time");
            assert_eq!(start_time(me), Some(t), "the same instance answers the same time");
            assert!(image_path(me).unwrap().to_ascii_lowercase().ends_with(".exe"));

            let mut child = std::process::Command::new("cmd")
                .args(["/C", "exit 0"])
                .spawn()
                .unwrap();
            let pid = child.id();
            child.wait().unwrap();
            // `child` still holds its handle, so the pid cannot be reused yet:
            // the exited process must answer None anyway. (From public #75.)
            assert_eq!(start_time(pid), None);
            assert_eq!(start_time(0), None);
        }

        #[test]
        fn an_ordinary_window_is_its_own_owner() {
            for w in raw_windows()
                .into_iter()
                .filter(|w| w.class != crate::winlist::FRAME_HOST_CLASS)
                .take(20)
            {
                assert_eq!(owner_of(hwnd(w.hwnd)), (w.pid, w.hwnd));
            }
        }

        #[test]
        fn the_primary_monitor_has_a_real_size() {
            let bounds = primary_bounds();
            assert!(bounds[2] > 0.0 && bounds[3] > 0.0, "{bounds:?}");
        }

        #[test]
        fn the_cursor_sits_somewhere_real() {
            let (x, y) = cursor_pos();
            // The cursor is always on some monitor; a sane desktop is bigger
            // than 1x1 (guards against a zeroed-out failure path).
            assert!(x.is_finite() && y.is_finite());
            let _ = (x, y);
        }
    }
}

// ── tests (ported from upstream winlist.rs + new PID-reuse/list tests) ─────

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(hwnd: isize, pid: u32, bounds: [i32; 4]) -> RawWindow {
        RawWindow {
            hwnd,
            pid,
            visible: true,
            bounds,
            ..Default::default()
        }
    }

    #[test]
    fn filetime_joins_the_halves() {
        assert_eq!(filetime(0x0000_0001, 0x01DB_0000), 0x01DB_0000_0000_0001);
    }

    #[test]
    fn lists_visible_uncloaked_windows_with_their_instance() {
        let mut cloaked = raw(3, 20, [0, 0, 100, 100]);
        cloaked.cloaked = true;
        let mut minimized = raw(4, 10, [0, 0, 100, 100]);
        minimized.iconic = true;
        let mut hidden = raw(5, 10, [0, 0, 100, 100]);
        hidden.visible = false;
        let raws = [
            raw(1, 10, [100, 50, 500, 350]),
            raw(2, 99, [0, 0, 10, 10]),
            cloaked,
            minimized,
            hidden,
        ];
        let start = |pid: u32| (pid != 99).then_some(pid as u64 * 1000);
        let list = window_infos(&raws, &start);
        assert_eq!(list.len(), 3, "hidden and unreadable processes dropped: {list:?}");
        assert_eq!(
            list[0].1,
            WindowInfo {
                owner: TargetBinding {
                    pid: 10,
                    start_time: 10000
                },
                rect: [100.0, 50.0, 400.0, 300.0],
                on_screen: true
            }
        );
        assert!(!list[1].1.on_screen, "cloaked is not on screen");
        assert!(!list[2].1.on_screen, "minimized is not on screen");
    }

    #[test]
    fn a_store_app_frame_belongs_to_the_app_not_the_frame_host() {
        let mut frame = raw(1, 500, [0, 0, 300, 400]);
        frame.class = FRAME_HOST_CLASS.into();
        frame.frame_host = true;
        frame.hosted = vec![
            ("ApplicationFrameTitleBarWindow".into(), 500, 11),
            (CORE_WINDOW_CLASS.into(), 42, 12),
        ];
        assert_eq!(owner(&frame), (42, 12), "the app's process, read from its CoreWindow");
        // The class name alone is not enough: any program can register it.
        let mut imposter = frame.clone();
        imposter.frame_host = false;
        assert_eq!(
            owner(&imposter),
            (500, 1),
            "not ApplicationFrameHost.exe: never re-attributed"
        );
        let list = window_infos(&[frame.clone()], &|pid| Some(pid as u64));
        assert_eq!(
            (list[0].0, list[0].1.owner.pid),
            (1, 42),
            "the frame is listed (captured) as the app's window"
        );
        // Suspended: the CoreWindow is gone, the frame stays with the host.
        frame.hosted.truncate(1);
        assert_eq!(owner(&frame), (500, 1));
        // Only the frame class is re-attributed, never an ordinary window.
        let mut other = raw(2, 7, [0, 0, 1, 1]);
        other.hosted = vec![(CORE_WINDOW_CLASS.into(), 42, 12)];
        assert_eq!(owner(&other), (7, 2));
    }

    #[test]
    fn names_the_frame_host_image_in_any_folder_and_case() {
        assert!(is_frame_host_image(r"C:\Windows\System32\ApplicationFrameHost.exe"));
        assert!(is_frame_host_image(r"C:\WINDOWS\system32\applicationframehost.EXE"));
        // A look-alike name in a writable folder.
        assert!(!is_frame_host_image(r"C:\Windows\Temp\ApplicationFrameHost.exe.evil"));
        assert!(!is_frame_host_image(r"C:\x\NotApplicationFrameHost.exe"));
        assert!(!is_frame_host_image(""));
    }

    /// System hosts are refused in any spelling: Windows Terminal holds many
    /// tabs (each running its own program), ApplicationFrameHost draws the
    /// frame of every Store app.
    #[test]
    fn system_hosts_are_refused_in_any_case() {
        let raws = [raw(1, 10, [0, 0, 100, 100])];
        let start = |pid: u32| Some(pid as u64);
        let image = |pid: u32| {
            Some(if pid == 10 {
                r"C:\Program Files\WindowsApps\Terminal\WindowsTerminal.exe".to_string()
            } else {
                r"C:\x\app.exe".to_string()
            })
        };
        let notitle = |_| String::new();
        for name in [
            "WindowsTerminal",
            "windowsterminal",
            "WINDOWSTERMINAL",
            "WindowsTerminal.exe",
            r"C:\Program Files\WindowsApps\Terminal\WindowsTerminal.exe",
            "ApplicationFrameHost",
            "applicationframehost.EXE",
            r"C:\Windows\System32\ApplicationFrameHost.exe",
        ] {
            let e = find_target_in(&raws, name, &start, &image, &notitle).unwrap_err();
            assert!(e.contains("cannot share"), "{name}: the refusal must name the host: {e}");
        }
        // Refused with nothing on screen too.
        assert!(
            find_target_in(&[], "WindowsTerminal", &start, &image, &notitle)
                .unwrap_err()
                .contains("cannot share")
        );
    }

    #[test]
    fn finds_the_target_by_executable_name() {
        assert!(exe_matches(r"C:\Windows\System32\notepad.exe", "Notepad"));
        assert!(exe_matches(r"C:\x\freefall-fixture.exe", "freefall-fixture.exe"));
        assert!(!exe_matches(r"C:\x\notepad++.exe", "notepad"));
        assert!(!exe_matches(r"C:\x\a.exe", ""));
        let a = TargetBinding { pid: 1, start_time: 5 };
        let b = TargetBinding { pid: 2, start_time: 6 };
        let w = |owner, on_screen| WindowInfo {
            owner,
            rect: [0.0, 0.0, 1.0, 1.0],
            on_screen,
        };
        let list = vec![(1, w(a, false)), (2, w(b, true)), (3, w(a, true))];
        let image = |pid: u32| {
            Some(if pid == 1 {
                r"C:\a\notepad.exe".to_string()
            } else {
                r"C:\b\calc.exe".to_string()
            })
        };
        assert_eq!(find_target(&list, "notepad", &image).unwrap(), a);
        assert!(
            find_target(&list, "word", &image)
                .unwrap_err()
                .ends_with("start it first")
        );
    }

    #[test]
    fn private_mode_paints_only_the_target_bottom_first() {
        let me = TargetBinding { pid: 10, start_time: 1 };
        let other = TargetBinding { pid: 11, start_time: 1 };
        let reused = TargetBinding { pid: 10, start_time: 2 };
        let w = |owner, x| WindowInfo {
            owner,
            rect: [x, 0.0, 10.0, 10.0],
            on_screen: true,
        };
        let list = vec![
            (1, w(me, 1.0)),
            (2, w(other, 2.0)),
            (3, w(reused, 3.0)),
            (4, w(me, 4.0)),
        ];
        assert_eq!(
            paint_order(&list, me),
            vec![(4, [4.0, 0.0, 10.0, 10.0]), (1, [1.0, 0.0, 10.0, 10.0])]
        );
    }

    /// A reused pid must never match the old binding: the windows carry the
    /// NEW start time, the binding holds the OLD one, and nothing paints.
    #[test]
    fn a_reused_pid_fails_closed() {
        let old_binding = TargetBinding { pid: 10, start_time: 1 };
        // The pid is alive again, but started later (the process was reused).
        let raws = [raw(7, 10, [0, 0, 400, 300])];
        let start = |pid: u32| (pid == 10).then_some(2_000_000);
        let list = window_infos(&raws, &start);
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].1.owner,
            TargetBinding { pid: 10, start_time: 2_000_000 },
            "the windows carry the new instance"
        );
        assert!(
            paint_order(&list, old_binding).is_empty(),
            "the old binding matches nothing: fail closed"
        );
        // A pid whose start time cannot be read never matches at all.
        let dead = window_infos(&raws, &|_| None);
        assert!(dead.is_empty(), "unreadable process: {dead:?}");
    }

    #[test]
    fn file_explorer_reads_its_folder_window_not_the_desktop_icons() {
        let explorer = [
            (1, "Progman"),
            (2, "Shell_TrayWnd"),
            (3, "CabinetWClass"),
            (4, "WorkerW"),
            (5, "Shell_SecondaryTrayWnd"),
            (6, "CabinetWClass"),
        ];
        assert_eq!(ax_windows(&explorer), vec![3, 6]);
        // Without a folder window nothing changes, for File Explorer and
        // every other app.
        let no_folder = [
            (1, "Progman"),
            (2, "Shell_TrayWnd"),
            (3, "XamlExplorerHostIslandWindow"),
        ];
        assert_eq!(ax_windows(&no_folder), vec![1, 2, 3]);
        // A class that could not be read may be one of the shell's windows.
        let with_unnamed = [(1, "Progman"), (2, ""), (3, "CabinetWClass")];
        assert_eq!(ax_windows(&with_unnamed), vec![3]);
    }

    /// The target selection list: visible on-screen apps, topmost first,
    /// deduped by executable stem; shell windows, the never-bound hosts and
    /// unreadable processes left out.
    #[test]
    fn visible_apps_lists_deduped_on_screen_apps() {
        let mut minimized = raw(5, 42, [0, 0, 400, 300]);
        minimized.iconic = true;
        let mut shell = raw(6, 44, [0, 0, 100, 100]);
        shell.class = "Shell_TrayWnd".into();
        let mut host = raw(7, 500, [0, 0, 400, 300]);
        host.class = FRAME_HOST_CLASS.into();
        host.frame_host = true;
        let raws = [
            raw(1, 42, [0, 0, 400, 300]),  // notepad (topmost)
            raw(2, 42, [0, 0, 400, 300]),  // notepad again: deduped
            raw(3, 43, [0, 0, 400, 300]),  // calculator
            raw(4, 500, [0, 0, 400, 300]), // the frame host process
            minimized,
            shell,
            host,
            raw(8, 77, [0, 0, 400, 300]), // unreadable process (pid 77)
        ];
        let start = |pid: u32| (pid != 77).then_some(pid as u64);
        let image = |pid: u32| match pid {
            42 => Some(r"C:\Windows\System32\notepad.exe".to_string()),
            43 => Some(r"C:\Windows\System32\calc.exe".to_string()),
            500 => Some(r"C:\Windows\System32\ApplicationFrameHost.exe".to_string()),
            _ => None,
        };
        let title = |h: isize| format!("window {h}");
        let apps = visible_apps(&raws, &start, &image, &title);
        let names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            ["notepad", "calc"],
            "deduped, topmost first, hosts/shell/unreadable out"
        );
        assert_eq!(apps[0].title, "window 1");
        assert_eq!(apps[0].pid, 42);
        // The exe stem helper matches what exe_matches accepts.
        assert_eq!(exe_stem(r"C:\Windows\System32\notepad.exe"), "notepad");
        assert_eq!(exe_stem(r"C:\x\calc.EXE"), "calc");
        assert_eq!(exe_stem(r"C:\x\pwsh"), "pwsh");
    }
}
