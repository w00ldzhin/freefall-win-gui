//! Windows system layer: DPI awareness and monitor metrics.
//!
//! The client is per-monitor DPI aware (v2), so global points are physical
//! pixels and every display reports scale 1 (clients/windows/README.md).
//! The session sends the resulting displays in session.create; the capture
//! pipeline (Windows.Graphics.Capture, D3D11 readback, WIC JPEG) lands in
//! sprint-1 and reuses clients/windows/src/frame.rs.

/// Per-monitor DPI awareness v2. Returns false when the system refused
/// (for example, the process was already DPI-aware).
#[cfg(target_os = "windows")]
pub fn init_dpi_awareness() -> bool {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    // SAFETY: a process-wide setting, called once at startup before windows.
    // windows-rs maps the BOOL return to Result<()>; it fails when the context
    // was already set (by a manifest) — fine either way (as in upstream win::init).
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_ok() }
}

/// Primary monitor size in physical pixels.
#[cfg(target_os = "windows")]
pub fn primary_monitor_size() -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    // SAFETY: read-only system metrics.
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

#[cfg(not(target_os = "windows"))]
pub fn init_dpi_awareness() -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn primary_monitor_size() -> (i32, i32) {
    (0, 0)
}

/// COM apartment for this thread (WIC needs one; S_FALSE — already
/// initialized — is not an error). Upstream `win::init`, COM half.
#[cfg(target_os = "windows")]
pub fn init_com() -> Result<(), String> {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    // SAFETY: thread COM initialization, before any COM object on this thread.
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() {
            return Err(format!("COM: {}", windows::core::Error::from(hr)));
        }
    }
    Ok(())
}

/// Once per thread that runs the session: per-monitor DPI awareness and a
/// COM apartment (upstream `win::init`). The DPI call fails when a manifest
/// already set the context — fine either way.
#[cfg(target_os = "windows")]
pub fn init() -> Result<(), String> {
    init_dpi_awareness();
    init_com()
}

/// A COM apartment guard for a thread that may not have one yet (the UIA
/// reader runs on the blocking pool). Any non-error answer from
/// CoInitializeEx counts as "the guard owns the apartment" — the blocking
/// pool thread initializes only through this guard — and is undone on drop.
/// (Upstream `win::init` treats the result the same way.)
#[cfg(target_os = "windows")]
pub struct ComGuard;

#[cfg(target_os = "windows")]
impl ComGuard {
    pub fn new() -> Result<Self, String> {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        // SAFETY: thread COM initialization on this thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() {
            return Err(format!("COM: {}", windows::core::Error::from(hr)));
        }
        Ok(Self)
    }
}

#[cfg(target_os = "windows")]
impl Drop for ComGuard {
    fn drop(&mut self) {
        use windows::Win32::System::Com::CoUninitialize;
        // SAFETY: this guard initialized the apartment on this thread.
        unsafe { CoUninitialize() };
    }
}

/// Keep a window out of every screen capture (the overlay's markers stay
/// invisible to the model). WDA_EXCLUDEFROMCAPTURE = 0x11, Windows 10 2004+;
/// an older system refuses it and the call fails — harmless.
#[cfg(target_os = "windows")]
pub fn set_window_excluded_from_capture(hwnd_raw: isize) -> bool {
    use std::ffi::c_void;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE,
    };
    let hwnd = windows::Win32::Foundation::HWND(hwnd_raw as *mut c_void);
    // SAFETY: the handle comes from a live window; the call only sets affinity.
    unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_monitor_size_returns_positive_dimensions() {
        let (width, height) = primary_monitor_size();
        if cfg!(target_os = "windows") {
            assert!(width > 0 && height > 0, "expected a real monitor size");
        }
    }
}
