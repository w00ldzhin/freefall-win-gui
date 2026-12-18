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
