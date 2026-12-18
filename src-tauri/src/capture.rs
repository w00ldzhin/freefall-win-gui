//! Screen capture pipeline (Sprint 1.1): primary-monitor capture through
//! Windows.Graphics.Capture → BGRA → proportional fit to MAX_EDGE (1920, the
//! upstream long-edge cap) → WIC JPEG → the protocol media frame:
//!
//! - text `media.frame.meta` envelope (`seq`, `width`, `height`, `display`,
//!   `scale`, `changed_rect`, `captured`) carrying the frame `ts`;
//! - binary frame: 13-byte big-endian header `>BdI` (`kind: u8 = 1`,
//!   `ts: f64`, `seq: u32`) followed by the JPEG bytes (protocol x-media).
//!
//! `FrameGate` filters identical buffers so an unchanged screen does not spam
//! the brain. Pure pixel logic and the Windows backend are ported from
//! upstream `clients/windows/src/frame.rs`, `win/capture.rs`, `win/jpeg.rs`
//! (windows crate pinned to the same =0.62.2 as upstream).

// chunks_exact_mut(4) is the upstream port's idiom and reads better than the
// suggested as_chunks_mut::<4>().0; the lint is pedantic here.
#![allow(clippy::chunks_exact_to_as_chunks)]

use crate::protocol::Envelope;
use std::time::Instant;

// ── pixel buffer (ported from upstream frame.rs) ───────────────────────────

/// Packed 8-bit BGRA, `width * 4` bytes per row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bgra {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Limit the longer edge before encoding (upstream `frame::MAX_EDGE`). A
/// second resize by the model can put its pixel coordinates in a different
/// space than the sent frame (and the brain refuses frames over 16 MP).
pub const MAX_EDGE: u32 = 1920;

impl Bgra {
    pub fn black(width: u32, height: u32) -> Bgra {
        let mut data = vec![0u8; width as usize * height as usize * 4];
        for px in data.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Bgra {
            width,
            height,
            data,
        }
    }

    /// Rows of a mapped staging texture (`row_pitch` bytes apart, padded).
    pub fn from_rows(width: u32, height: u32, row_pitch: usize, src: &[u8]) -> Result<Bgra, String> {
        let row = width as usize * 4;
        if row_pitch < row || src.len() < row_pitch * (height as usize).saturating_sub(1) + row {
            return Err("capture: short texture readback".into());
        }
        let mut data = Vec::with_capacity(row * height as usize);
        for y in 0..height as usize {
            data.extend_from_slice(&src[y * row_pitch..y * row_pitch + row]);
        }
        Ok(Bgra { width, height, data })
    }

    fn px(&self, x: u32, y: u32) -> &[u8] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        &self.data[i..i + 4]
    }
}

/// Scale down until neither edge is over `max_edge` (box filter, aspect kept).
pub fn fit(src: Bgra, max_edge: u32) -> Bgra {
    let edge = max_edge.max(1);
    if src.height <= src.width.max(edge) || src.width == 0 {
        return downscale(src, edge);
    }
    // Fix the height directly. A narrow crop may already be one pixel wide.
    let width = ((src.width as u64 * edge as u64) / src.height as u64).max(1) as u32;
    resize(src, width, edge)
}

/// Scale down to at most `max_width` wide (box filter), keeping the aspect.
pub fn downscale(src: Bgra, max_width: u32) -> Bgra {
    if src.width <= max_width {
        return src;
    }
    let w = max_width;
    let h = ((src.height as u64 * w as u64) / src.width as u64).max(1) as u32;
    resize(src, w, h)
}

/// Box filter: every destination pixel averages its source rectangle.
fn resize(src: Bgra, w: u32, h: u32) -> Bgra {
    let mut data = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h {
        let y0 = y as u64 * src.height as u64 / h as u64;
        let y1 = ((y as u64 + 1) * src.height as u64 / h as u64).max(y0 + 1);
        for x in 0..w {
            let x0 = x as u64 * src.width as u64 / w as u64;
            let x1 = ((x as u64 + 1) * src.width as u64 / w as u64).max(x0 + 1);
            let mut acc = [0u64; 4];
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let p = src.px(sx as u32, sy as u32);
                    for c in 0..4 {
                        acc[c] += p[c] as u64;
                    }
                }
            }
            let n = (y1 - y0) * (x1 - x0);
            let i = (y as usize * w as usize + x as usize) * 4;
            for c in 0..4 {
                data[i + c] = (acc[c] / n) as u8;
            }
        }
    }
    Bgra {
        width: w,
        height: h,
        data,
    }
}

/// Whether a captured frame's content size has pixels to read. Windows
/// Graphics Capture sends 0x0 (or negative) sizes while a window is
/// minimized or being resized; such a frame is skipped.
pub fn has_pixels(width: i32, height: i32) -> bool {
    width > 0 && height > 0
}

/// 24-bit BGR rows (GUID_WICPixelFormat24bppBGR), each padded to 4 bytes.
/// Returns the stride and the buffer.
pub fn to_bgr24(src: &Bgra) -> (u32, Vec<u8>) {
    let stride = (src.width as usize * 3).div_ceil(4) * 4;
    let mut out = vec![0u8; stride * src.height as usize];
    for y in 0..src.height as usize {
        for x in 0..src.width as usize {
            let s = (y * src.width as usize + x) * 4;
            let d = y * stride + x * 3;
            out[d..d + 3].copy_from_slice(&src.data[s..s + 3]);
        }
    }
    (stride as u32, out)
}

/// Why Windows.Graphics.Capture cannot start, or None when it can (ported
/// from upstream `frame::capture_unavailable`; the client name is ours).
pub fn capture_unavailable(session: Option<u32>, supported: Result<bool, String>) -> Option<String> {
    if session == Some(0) {
        return Some(
            "capture: this process runs in Windows session 0 (an SSH or service logon), which has no desktop \
             to capture. Run freefall-win-gui from a signed-in desktop session"
                .into(),
        );
    }
    match supported {
        Ok(true) => None,
        Ok(false) => Some(
            "capture: Windows says screen capture (Windows.Graphics.Capture) is not available in this session. \
             It needs Windows 10 1903 or later and a desktop with a display driver: a remote, virtual or \
             locked-down session (no GPU or Basic Display Adapter only, capture blocked by policy) can turn it \
             off. Run freefall-win-gui from the signed-in desktop of this PC"
                .into(),
        ),
        Err(e) => Some(format!(
            "capture: the Windows.Graphics.Capture check failed: {e}. Run freefall-win-gui from the signed-in \
             desktop of this PC, and include this line if you report it"
        )),
    }
}

/// The doctor's screen-capture check (sprint 4): is Windows Graphics
/// Capture supported on this system and is there a monitor to capture? No
/// capture stream is opened — nothing is captured and the system's capture
/// border does not light up.
#[cfg(target_os = "windows")]
pub fn screen_capture_probe() -> Result<String, String> {
    use windows::Graphics::Capture::GraphicsCaptureSession;
    let (width, height) = crate::winapi::primary_monitor_size();
    if width <= 0 || height <= 0 {
        return Err("no monitor".to_string());
    }
    let supported = GraphicsCaptureSession::IsSupported()
        .map_err(|e| format!("GraphicsCaptureSession::IsSupported: {}", e.message()))?;
    if !supported {
        return Err("Windows Graphics Capture is not available in this session".to_string());
    }
    Ok(format!("{width}x{height} (Windows Graphics Capture)"))
}

#[cfg(not(target_os = "windows"))]
pub fn screen_capture_probe() -> Result<String, String> {
    Err("screen capture check is Windows-only for now".to_string())
}

// ── Private-mode composite (ported from upstream frame.rs) ─────────────────

/// One captured window of the target: its pixels and where they sit
/// (global pixels, top-left), and the parts of it the plan keeps.
pub struct Layer<'a> {
    pub image: &'a Bgra,
    pub origin: [f64; 2],
    pub keep: [f64; 4],
}

fn clamp_rect(r: [f64; 4], w: u32, h: u32) -> Option<[u32; 4]> {
    let x0 = r[0].floor().max(0.0) as i64;
    let y0 = r[1].floor().max(0.0) as i64;
    let x1 = ((r[0] + r[2]).ceil() as i64).min(w as i64);
    let y1 = ((r[1] + r[3]).ceil() as i64).min(h as i64);
    (x1 > x0 && y1 > y0).then_some([x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32])
}

/// The part of `src` (whose top-left pixel is at global `origin`) inside
/// `region` (global pixels).
pub fn crop(src: &Bgra, origin: [f64; 2], region: [f64; 4]) -> Result<Bgra, String> {
    let local = [region[0] - origin[0], region[1] - origin[1], region[2], region[3]];
    let [x, y, w, h] =
        clamp_rect(local, src.width, src.height).ok_or("capture: region outside the display")?;
    let mut data = Vec::with_capacity(w as usize * h as usize * 4);
    for row in y..y + h {
        let start = (row as usize * src.width as usize + x as usize) * 4;
        data.extend_from_slice(&src.data[start..start + w as usize * 4]);
    }
    Ok(Bgra {
        width: w,
        height: h,
        data,
    })
}

/// Private mode: a black frame of `region`, with each layer's own pixels
/// painted inside its `keep` rect, bottom layer first. Pixels from anything
/// but these per-window captures never enter it.
pub fn composite(region: [f64; 4], layers: &[Layer]) -> Bgra {
    let w = region[2].round().max(1.0) as u32;
    let h = region[3].round().max(1.0) as u32;
    let mut out = Bgra::black(w, h);
    for l in layers {
        let local = [l.keep[0] - region[0], l.keep[1] - region[1], l.keep[2], l.keep[3]];
        let Some([x, y, kw, kh]) = clamp_rect(local, w, h) else {
            continue;
        };
        // Find contiguous source columns, then reuse each span across rows.
        let src_x = |ox: u32| region[0] + ox as f64 - l.origin[0];
        let mut ox = x;
        while ox < x + kw {
            let gx = src_x(ox);
            if !(0.0..l.image.width as f64).contains(&gx) {
                ox += 1;
                continue;
            }
            let sx = gx as u32;
            // Usually one run. With fractional origins the global-to-window
            // calculation can repeat or skip a column at a rounding boundary.
            let limit = (x + kw - ox).min(l.image.width - sx);
            let len = (1..limit).find(|&i| src_x(ox + i) as u32 != sx + i).unwrap_or(limit);
            let bytes = len as usize * 4;
            for oy in y..y + kh {
                let gy = region[1] + oy as f64 - l.origin[1];
                if !(0.0..l.image.height as f64).contains(&gy) {
                    continue;
                }
                let s = (gy as usize * l.image.width as usize + sx as usize) * 4;
                let d = (oy as usize * w as usize + ox as usize) * 4;
                let src = &l.image.data[s..s + bytes];
                let dst = &mut out.data[d..d + bytes];
                for (to, from) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    to[..3].copy_from_slice(&from[..3]); // keep the frame opaque
                }
            }
            ox += len;
        }
    }
    out
}

/// Private-mode capture decision, fail closed (upstream rule): the bound
/// instance gone or its pid reused stops capture for good (`stale_target`);
/// no window of the target on screen means no frame (`no_target_app`).
pub fn private_capture_check(binding_alive: bool, windows: usize) -> Result<(), String> {
    if !binding_alive {
        return Err("stale_target".into());
    }
    if windows == 0 {
        return Err("no_target_app".into());
    }
    Ok(())
}

// ── media frame packing (protocol x-media) ─────────────────────────────────

/// Binary frame header: `>BdI`, 13 bytes, big endian (same as
/// `protocol::MEDIA_HEADER_LEN`, restated here for the packing side).
pub const MEDIA_HEADER_LEN: usize = 13;
/// kind=1: screen_frame (JPEG), client → brain.
pub const MEDIA_SCREEN_FRAME: u8 = 1;

/// One binary media frame: the 13-byte big-endian header (`kind`, `ts`,
/// `seq`) followed by the JPEG payload.
pub fn pack_screen_frame(seq: u32, ts: f64, jpeg: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(MEDIA_HEADER_LEN + jpeg.len());
    frame.push(MEDIA_SCREEN_FRAME);
    frame.extend_from_slice(&ts.to_be_bytes());
    frame.extend_from_slice(&seq.to_be_bytes());
    frame.extend_from_slice(jpeg);
    frame
}

/// The accompanying text envelope: `media.frame.meta` with the same `seq`
/// and `ts` as the binary frame (protocol 3.6 / FrameMeta). Full-screen
/// capture has no damage rect, so `changed_rect` is empty.
#[allow(clippy::too_many_arguments)]
pub fn frame_meta_envelope(
    seq: u32,
    ts: f64,
    width: u32,
    height: u32,
    display: u32,
    scale: f64,
    captured: f64,
) -> Envelope {
    Envelope {
        kind: "media.frame.meta".to_string(),
        id: None,
        session: None,
        ts: Some(ts),
        data: serde_json::json!({
            "seq": seq,
            "width": width,
            "height": height,
            "display": display,
            "scale": scale,
            "changed_rect": [],
            "captured": captured,
        }),
    }
}

// ── FrameGate ──────────────────────────────────────────────────────────────

/// Filters identical frames so an unchanged screen does not spam the brain.
/// The gate hashes (width, height, pixels); the first frame always passes.
/// FNV-1a over the whole buffer: exact for change detection, not a security
/// hash — a collision only skips one unchanged-looking frame.
#[derive(Debug, Default)]
pub struct FrameGate {
    last_hash: Option<u64>,
}

impl FrameGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// True when this frame differs from the last one passed; records it.
    pub fn should_send(&mut self, frame: &Bgra) -> bool {
        let hash = data_hash(frame);
        if self.last_hash == Some(hash) {
            return false;
        }
        self.last_hash = Some(hash);
        true
    }
}

fn data_hash(frame: &Bgra) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    for &b in frame.data.iter() {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    // Dimensions are part of the state: the same bytes at a different size
    // are a change.
    h ^= frame.width as u64;
    h = h.wrapping_mul(PRIME);
    h ^= frame.height as u64;
    h = h.wrapping_mul(PRIME);
    h
}

// ── capture loop ───────────────────────────────────────────────────────────

/// One captured screen: the fitted pixels (for the gate and the meta dims)
/// and their JPEG encoding (for the binary frame). `region` is set in
/// Private mode (the global rect the frame shows) and travels in
/// `media.frame.meta.region`.
pub struct CapturedScreen {
    pub bgra: Bgra,
    pub jpeg: Vec<u8>,
    pub display: u32,
    pub scale: f64,
    pub region: Option<[f64; 4]>,
}

/// A screen the pipeline can grab from. `Ok(None)`: nothing new since the
/// last grab (Windows only sends a frame when something changed).
pub trait ScreenSource {
    fn grab(&mut self) -> Result<Option<CapturedScreen>, String>;
}

/// One frame ready for the wire: meta text first, then the binary frame.
#[derive(Debug, Clone)]
pub struct SentFrame {
    pub meta: Envelope,
    pub binary: Vec<u8>,
}

/// A static screen still gets a frame every this many seconds, so the brain
/// never waits for a fresh one (its own capture does the same: `ChangeGate`'s
/// heartbeat — "the model never works from a stale view") and the frame a
/// command was grounded on never goes stale while the model thinks.
pub const HEARTBEAT_S: f64 = 2.5;

/// Rebuild the last sent frame as a heartbeat: the same pixels under a new
/// seq and timestamp, so the brain reads it as a fresh frame of a screen that
/// did not change. `captured` keeps the time of the last real grab — the
/// pixels are that old.
pub fn heartbeat_of(last: &SentFrame, seq: u32, ts: f64, captured: f64) -> SentFrame {
    let mut meta = last.meta.clone();
    meta.ts = Some(ts);
    if let Some(obj) = meta.data.as_object_mut() {
        obj.insert("seq".to_string(), serde_json::json!(seq));
        obj.insert("captured".to_string(), serde_json::json!(captured));
    }
    SentFrame {
        meta,
        binary: last.binary.clone(),
    }
}

/// One tick of the capture loop: grab → gate → pack. Advances `seq` only
/// for frames actually sent. `clock` is the session start instant; `ts` is
/// its elapsed seconds (the client clock the protocol asks for). `?Sized`
/// lets the thread pass a `Box<dyn ScreenSource>`.
pub fn capture_tick<S: ScreenSource + ?Sized>(
    source: &mut S,
    gate: &mut FrameGate,
    seq: &mut u32,
    clock: Instant,
) -> Result<Option<SentFrame>, String> {
    match source.grab()? {
        Some(screen) => {
            if !gate.should_send(&screen.bgra) {
                return Ok(None);
            }
            let ts = clock.elapsed().as_secs_f64();
            let mut meta = frame_meta_envelope(
                *seq,
                ts,
                screen.bgra.width,
                screen.bgra.height,
                screen.display,
                screen.scale,
                ts,
            );
            // Private mode: the global rect the frame shows travels in the
            // meta (protocol FrameMeta.region).
            if let Some(region) = screen.region {
                meta.data["region"] = serde_json::json!(region);
            }
            let binary = pack_screen_frame(*seq, ts, &screen.jpeg);
            *seq = seq.wrapping_add(1);
            Ok(Some(SentFrame { meta, binary }))
        }
        None => Ok(None),
    }
}

// ── Windows backend (ported from upstream win/capture.rs, win/jpeg.rs) ─────

#[cfg(target_os = "windows")]
mod win_backend {
    use super::{
        capture_unavailable, composite, fit, has_pixels, private_capture_check, to_bgr24, Bgra,
        CapturedScreen, Layer, MAX_EDGE,
    };
    use crate::winlist::TargetBinding;
    use std::collections::HashMap;
    use std::mem::ManuallyDrop;
    use std::time::{Duration, Instant};
    use windows::core::{BOOL, GUID, Interface, PWSTR, w};
    use windows::Graphics::Capture::{
        Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
    };
    use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
    use windows::Graphics::DirectX::DirectXPixelFormat;
    use windows::Graphics::SizeInt32;
    use windows::Win32::Foundation::{HGLOBAL, HMODULE, LPARAM, RECT};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
        IWICBitmapFrameEncode, IWICImagingFactory, WICBitmapEncoderNoCache,
    };
    use windows::Win32::System::Com::StructuredStorage::{
        CreateStreamOnHGlobal, IPropertyBag2, PROPBAG2,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, CoCreateInstance, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
    };
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_R4};
    use windows::Win32::System::WinRT::Direct3D11::{
        CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
    };
    use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
    use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    use super::ScreenSource;

    const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
    /// How long the first frame may take (a cold capture session starts slow).
    const FIRST_FRAME_WAIT: Duration = Duration::from_secs(2);

    fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
        move |e| format!("capture: {what}: {e}")
    }

    // ── D3D11 device + WinRT bridge ────────────────────────────────────────

    struct D3d {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        winrt: IDirect3DDevice,
    }

    impl D3d {
        fn new() -> Result<D3d, String> {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            // SAFETY: out pointers are valid for the call.
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .map_err(err("D3D11 device"))?;
            let device = device.ok_or("capture: no D3D11 device")?;
            let context = context.ok_or("capture: no D3D11 context")?;
            // The frame pools are free-threaded: Windows uses this device from
            // its capture thread while ours copies and maps on the immediate
            // context. The immediate context is not thread-safe on its own.
            let guard: ID3D11Multithread = context.cast().map_err(err("D3D11 multithread"))?;
            // SAFETY: a valid context; the call only sets a flag.
            let _ = unsafe { guard.SetMultithreadProtected(true) };
            let dxgi: IDXGIDevice = device.cast().map_err(err("DXGI device"))?;
            // SAFETY: a valid DXGI device.
            let winrt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
                .and_then(|i| i.cast())
                .map_err(err("WinRT device"))?;
            Ok(D3d {
                device,
                context,
                winrt,
            })
        }

        /// Staging readback of a capture surface: copy, map, strip row
        /// padding, unmap.
        fn read(&self, texture: &ID3D11Texture2D, size: SizeInt32) -> Result<Bgra, String> {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: valid out pointer; the staging texture is created,
            // copied, mapped and unmapped on this thread, and read only while
            // mapped.
            unsafe {
                texture.GetDesc(&mut desc);
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.MiscFlags = 0;
                let mut staging: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut staging))
                    .map_err(err("staging texture"))?;
                let staging = staging.ok_or("capture: no staging texture")?;
                self.context.CopyResource(&staging, texture);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(err("map"))?;
                let w = (size.Width.max(1) as u32).min(desc.Width);
                let h = (size.Height.max(1) as u32).min(desc.Height);
                let pitch = mapped.RowPitch as usize;
                let row = w as usize * 4;
                // D3D11 guarantees `pitch` bytes per row except the last, which
                // may end right after its pixels: never claim more than that.
                let img = if mapped.pData.is_null() || h == 0 || row == 0 || pitch < row {
                    Err("capture: short texture readback".into())
                } else {
                    let len = pitch * (h as usize - 1) + row;
                    let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, len);
                    Bgra::from_rows(w, h, pitch, bytes)
                };
                self.context.Unmap(&staging, 0);
                img
            }
        }
    }

    // ── one open capture stream (frame pool + session) ─────────────────────

    struct Stream {
        pool: Direct3D11CaptureFramePool,
        session: GraphicsCaptureSession,
        size: SizeInt32,
        last: Option<Bgra>,
    }

    impl Stream {
        fn open(d3d: &D3d, item: GraphicsCaptureItem) -> Result<Stream, String> {
            let size = item.Size().map_err(err("item size"))?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d.winrt, FORMAT, 2, size)
                .map_err(err("frame pool"))?;
            let session = pool.CreateCaptureSession(&item).map_err(err("session"))?;
            session.StartCapture().map_err(err("start"))?;
            Ok(Stream {
                pool,
                session,
                size,
                last: None,
            })
        }

        /// The newest frame, if Windows queued one since the last call.
        /// Waits for the first frame (FIRST_FRAME_WAIT); an unchanged screen
        /// yields None — the caller's gate would skip it anyway.
        fn latest_new(&mut self, d3d: &D3d) -> Result<Option<Bgra>, String> {
            let mut got_new = false;
            let deadline = Instant::now()
                + if self.last.is_none() {
                    FIRST_FRAME_WAIT
                } else {
                    Duration::ZERO
                };
            loop {
                let mut newest = None;
                while let Ok(f) = self.pool.TryGetNextFrame() {
                    if let Some(old) = newest.replace(f) {
                        let _ = old.Close();
                    }
                }
                if let Some(f) = newest {
                    got_new = true;
                    let content = f.ContentSize().map_err(err("content size"))?;
                    if !has_pixels(content.Width, content.Height) {
                        // A minimized or mid-resize window sends an empty frame:
                        // skip it (Recreate would fail with E_INVALIDARG).
                        let _ = f.Close();
                        got_new = false;
                    } else {
                        let surface = f.Surface().map_err(err("surface"))?;
                        let access: IDirect3DDxgiInterfaceAccess =
                            surface.cast().map_err(err("surface access"))?;
                        // SAFETY: the surface wraps a D3D11 texture on our device.
                        let texture: ID3D11Texture2D =
                            unsafe { access.GetInterface() }.map_err(err("texture"))?;
                        let img = d3d.read(&texture, content);
                        let _ = f.Close();
                        if content.Width != self.size.Width || content.Height != self.size.Height {
                            // The monitor changed size: new buffers for the
                            // next frames.
                            self.pool
                                .Recreate(&d3d.winrt, FORMAT, 2, content)
                                .map_err(err("recreate"))?;
                            self.size = content;
                        }
                        self.last = Some(img?);
                    }
                    break;
                }
                if self.last.is_some() || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if !got_new {
                return Ok(None);
            }
            Ok(self.last.clone())
        }

        /// The last known pixels (None before the first frame): the Private
        /// compositor reuses them for windows that did not change.
        fn current(&self) -> Option<&Bgra> {
            self.last.as_ref()
        }
    }

    impl Drop for Stream {
        fn drop(&mut self) {
            let _ = self.session.Close();
            let _ = self.pool.Close();
        }
    }

    // ── monitors ───────────────────────────────────────────────────────────

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Monitor {
        handle: HMONITOR,
        /// `[left, top, right, bottom]`, physical pixels.
        rect: [i32; 4],
    }

    unsafe extern "system" fn collect_monitor(m: HMONITOR, _: HDC, _: *mut RECT, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam is the &mut Vec<(HMONITOR, bool, RECT)> passed below.
        let out = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, bool, RECT)>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: valid monitor handle from the enumeration and a sized struct.
        if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
            out.push((m, info.dwFlags & MONITORINFOF_PRIMARY != 0, info.rcMonitor));
        }
        BOOL(1)
    }

    /// Monitors, the primary first: display 1 is the primary monitor.
    fn monitors() -> Vec<Monitor> {
        let mut found: Vec<(HMONITOR, bool, RECT)> = Vec::new();
        // SAFETY: the callback only pushes into `found`, which outlives the call.
        let _ = unsafe {
            EnumDisplayMonitors(
                None,
                None,
                Some(collect_monitor),
                LPARAM(&mut found as *mut _ as isize),
            )
        };
        found.sort_by_key(|(_, primary, r)| (!primary, r.left, r.top));
        found
            .into_iter()
            .map(|(handle, _, r)| Monitor {
                handle,
                rect: [r.left, r.top, r.right, r.bottom],
            })
            .collect()
    }

    // ── WIC JPEG encoder (ported from upstream win/jpeg.rs) ────────────────

    /// Same quality as the macOS client's frames.
    const JPEG_QUALITY: f32 = 0.7;

    struct Jpeg {
        factory: IWICImagingFactory,
    }

    fn jpeg_err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
        move |e| format!("jpeg: {what}: {e}")
    }

    impl Jpeg {
        fn new() -> Result<Jpeg, String> {
            // SAFETY: COM is initialized on this thread by winapi::init.
            let factory = unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(jpeg_err("factory"))?;
            Ok(Jpeg { factory })
        }

        fn encode(&self, img: &Bgra) -> Result<Vec<u8>, String> {
            let (stride, rows) = to_bgr24(img);
            // SAFETY: every pointer below is valid for its call; COM objects
            // are released when they drop.
            unsafe {
                let stream =
                    CreateStreamOnHGlobal(HGLOBAL::default(), true).map_err(jpeg_err("stream"))?;
                let encoder = self
                    .factory
                    .CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null())
                    .map_err(jpeg_err("encoder"))?;
                encoder
                    .Initialize(&stream, WICBitmapEncoderNoCache)
                    .map_err(jpeg_err("init"))?;
                let mut frame: Option<IWICBitmapFrameEncode> = None;
                let mut props: Option<IPropertyBag2> = None;
                encoder
                    .CreateNewFrame(&mut frame, &mut props)
                    .map_err(jpeg_err("frame"))?;
                let frame = frame.ok_or("jpeg: no frame")?;
                if let Some(props) = &props {
                    let name = w!("ImageQuality");
                    let bag = PROPBAG2 {
                        pstrName: PWSTR(name.as_ptr() as *mut u16),
                        ..Default::default()
                    };
                    let value = VARIANT {
                        Anonymous: VARIANT_0 {
                            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                                vt: VT_R4,
                                Anonymous: VARIANT_0_0_0 {
                                    fltVal: JPEG_QUALITY,
                                },
                                ..Default::default()
                            }),
                        },
                    };
                    props.Write(1, &bag, &value).map_err(jpeg_err("quality"))?;
                }
                frame.Initialize(props.as_ref()).map_err(jpeg_err("frame init"))?;
                frame.SetSize(img.width, img.height).map_err(jpeg_err("size"))?;
                let mut format: GUID = GUID_WICPixelFormat24bppBGR;
                frame
                    .SetPixelFormat(&mut format)
                    .map_err(jpeg_err("format"))?;
                if format != GUID_WICPixelFormat24bppBGR {
                    return Err("jpeg: encoder refused 24-bit BGR".into());
                }
                frame
                    .WritePixels(img.height, stride, &rows)
                    .map_err(jpeg_err("pixels"))?;
                frame.Commit().map_err(jpeg_err("frame commit"))?;
                encoder.Commit().map_err(jpeg_err("commit"))?;

                let mut stat = STATSTG::default();
                stream.Stat(&mut stat, STATFLAG_NONAME).map_err(jpeg_err("stat"))?;
                let len = usize::try_from(stat.cbSize).map_err(|_| "jpeg: too large")?;
                stream.Seek(0, STREAM_SEEK_SET, None).map_err(jpeg_err("seek"))?;
                let mut out = vec![0u8; len];
                let mut read = 0u32;
                stream
                    .Read(out.as_mut_ptr().cast(), len as u32, Some(&mut read))
                    // IStream::Read returns a bare HRESULT in windows 0.62:
                    // .ok() lifts it to Result, then map_err for the message.
                    .ok()
                    .map_err(jpeg_err("read"))?;
                out.truncate(read as usize);
                if out.len() < 4 || out[..2] != [0xFF, 0xD8] {
                    return Err("jpeg: encoder wrote no JPEG".into());
                }
                Ok(out)
            }
        }
    }

    // ── the primary-monitor capturer ───────────────────────────────────────

    /// Capture sessions stay open between frames, so Windows keeps its yellow
    /// capture border around what is being shared for the whole run: the
    /// system's own live indicator, next to the client's disclosure line.
    pub struct WinScreenCapturer {
        d3d: D3d,
        jpeg: Jpeg,
        monitor: Monitor,
        display: u32,
        stream: Option<Stream>,
    }

    impl WinScreenCapturer {
        pub(super) fn new_primary() -> Result<Self, String> {
            let mut session_id = 0u32;
            // SAFETY: a plain out-parameter call on this process's own id.
            let session = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) }
                .ok()
                .map(|_| session_id);
            let supported = GraphicsCaptureSession::IsSupported()
                .map_err(|e| format!("{} ({:#010x})", e.message(), e.code().0));
            if let Some(why) = capture_unavailable(session, supported) {
                return Err(why);
            }
            let mut found = monitors();
            if found.is_empty() {
                return Err("capture: no monitor".into());
            }
            let monitor = found.remove(0); // primary first
            Ok(Self {
                d3d: D3d::new()?,
                jpeg: Jpeg::new()?,
                monitor,
                display: 1,
                stream: None,
            })
        }

        fn ensure_stream(&mut self) -> Result<(), String> {
            if self.stream.is_some() {
                return Ok(());
            }
            // SAFETY: a monitor handle from EnumDisplayMonitors.
            let item: GraphicsCaptureItem = unsafe {
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(err("interop"))?
                    .CreateForMonitor(self.monitor.handle)
            }
            .map_err(err("monitor item"))?;
            self.stream = Some(Stream::open(&self.d3d, item)?);
            Ok(())
        }
    }

    impl ScreenSource for WinScreenCapturer {
        fn grab(&mut self) -> Result<Option<CapturedScreen>, String> {
            self.ensure_stream()?;
            // Disjoint fields: the stream is borrowed mutably, the device
            // immutably.
            let stream = self.stream.as_mut().expect("stream opened above");
            match stream.latest_new(&self.d3d)? {
                Some(img) => {
                    let fitted = fit(img, MAX_EDGE);
                    let jpeg = self.jpeg.encode(&fitted)?;
                    Ok(Some(CapturedScreen {
                        bgra: fitted,
                        jpeg,
                        display: self.display,
                        scale: 1.0, // per-monitor DPI v2: physical pixels
                        region: None, // full screen: no private region
                    }))
                }
                None => Ok(None),
            }
        }
    }

    /// The union of window rects `[left, top, width, height]` (global
    /// physical pixels): what the Private frame shows.
    fn union_rects(rects: &[[f64; 4]]) -> [f64; 4] {
        let mut left = f64::MAX;
        let mut top = f64::MAX;
        let mut right = f64::MIN;
        let mut bottom = f64::MIN;
        for r in rects {
            left = left.min(r[0]);
            top = top.min(r[1]);
            right = right.max(r[0] + r[2]);
            bottom = bottom.max(r[1] + r[3]);
        }
        [left, top, right - left, bottom - top]
    }

    /// Private mode: one capture item per top-level window of the bound
    /// target, composited on black (upstream `WinCapture` private branch).
    /// Pixels from anything but these per-window captures never enter the
    /// frame. Fail closed on every tick: the instance gone or its pid reused
    /// ends the capture (`stale_target`); no window on screen means no frame
    /// (`no_target_app`).
    pub struct WinPrivateCapturer {
        d3d: D3d,
        jpeg: Jpeg,
        binding: TargetBinding,
        /// Open per-window streams, keyed by HWND as an integer.
        streams: HashMap<isize, Stream>,
    }

    impl WinPrivateCapturer {
        pub fn new(binding: TargetBinding) -> Result<Self, String> {
            // The instance must still be the bound one.
            if crate::winlist::win32::start_time(binding.pid) != Some(binding.start_time) {
                return Err("stale_target".into());
            }
            let windows = crate::winlist::win32::windows();
            let order = crate::winlist::paint_order(&windows, binding);
            if order.is_empty() {
                return Err("no_target_app".into());
            }
            Ok(Self {
                d3d: D3d::new()?,
                jpeg: Jpeg::new()?,
                binding,
                streams: HashMap::new(),
            })
        }

        fn window_stream(&mut self, hwnd: isize) -> Result<(), String> {
            if self.streams.contains_key(&hwnd) {
                return Ok(());
            }
            // SAFETY: a top-level window handle of the bound target —
            // paint_order only lists the target's own windows.
            let item: GraphicsCaptureItem = unsafe {
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(err("interop"))?
                    .CreateForWindow(crate::winlist::win32::hwnd(hwnd))
            }
            .map_err(err("window item"))?;
            self.streams
                .insert(hwnd, Stream::open(&self.d3d, item)?);
            Ok(())
        }
    }

    impl ScreenSource for WinPrivateCapturer {
        fn grab(&mut self) -> Result<Option<CapturedScreen>, String> {
            // Fail closed on every tick (upstream: a reused pid or a gone
            // window stops capture for good).
            let alive = crate::winlist::win32::start_time(self.binding.pid)
                == Some(self.binding.start_time);
            let windows = crate::winlist::win32::windows();
            let order = crate::winlist::paint_order(&windows, self.binding);
            private_capture_check(alive, order.len())?;

            // Windows that are gone lose their streams; the rest stay open.
            let live: Vec<isize> = order.iter().map(|(h, _)| *h).collect();
            self.streams.retain(|hwnd, _| live.contains(hwnd));

            let mut any_new = false;
            let mut images: Vec<(Bgra, [f64; 4])> = Vec::new();
            for (hwnd, rect) in &order {
                self.window_stream(*hwnd)?;
                let stream = self.streams.get_mut(hwnd).expect("stream opened above");
                if stream.latest_new(&self.d3d)?.is_some() {
                    any_new = true;
                }
                if let Some(img) = stream.current() {
                    // paint_order rects are already [f64; 4] (global points =
                    // physical pixels on per-monitor DPI v2).
                    images.push((
                        img.clone(),
                        [rect[0], rect[1], rect[2] - rect[0], rect[3] - rect[1]],
                    ));
                }
            }
            if !any_new || images.is_empty() {
                return Ok(None);
            }

            let rects: Vec<[f64; 4]> = images.iter().map(|(_, r)| *r).collect();
            let region = union_rects(&rects);
            let layers: Vec<Layer> = images
                .iter()
                .map(|(image, rect)| Layer {
                    image,
                    origin: [rect[0], rect[1]],
                    keep: *rect,
                })
                .collect();
            let composed = composite(region, &layers);
            let fitted = fit(composed, MAX_EDGE);
            let jpeg = self.jpeg.encode(&fitted)?;
            Ok(Some(CapturedScreen {
                bgra: fitted,
                jpeg,
                display: 1,
                scale: 1.0,
                region: Some(region),
            }))
        }
    }
}

/// Run the capture loop on a dedicated std::thread (WGC/D3D11 objects are
/// not Send; upstream runs capture on its own thread too). COM + DPI are
/// initialized on this thread first (upstream win::init). `private` binds
/// the capture to one app instance (only its windows, composited on black;
/// fail-closed: a gone window or a reused pid ends the thread). Ends when
/// the receiver is dropped (session closed), `shutdown` is set, or capture
/// fails.
#[cfg(target_os = "windows")]
pub fn run_capture_thread(
    out: tokio::sync::mpsc::UnboundedSender<SentFrame>,
    interval: std::time::Duration,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
    private: Option<crate::winlist::TargetBinding>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;

    crate::winapi::init()?;
    let mut capturer: Box<dyn ScreenSource> = match private {
        Some(binding) => Box::new(win_backend::WinPrivateCapturer::new(binding)?),
        None => Box::new(win_backend::WinScreenCapturer::new_primary()?),
    };
    let mut gate = FrameGate::new();
    let mut seq = 0u32;
    let clock = Instant::now();
    // Heartbeat state: a static screen still gets a frame every HEARTBEAT_S,
    // so the brain never hangs on a fresh-frame wait and the frame a command
    // is grounded on never goes stale while the model thinks.
    let mut last_sent: Option<SentFrame> = None;
    let mut last_sent_at: Option<Instant> = None;
    let mut last_captured: f64 = 0.0;
    loop {
        if shutdown.load(Ordering::Relaxed) {
            return Ok(());
        }
        match capture_tick(&mut *capturer, &mut gate, &mut seq, clock) {
            Ok(Some(frame)) => {
                // The receiver is gone: the session is closed.
                if out.send(frame.clone()).is_err() {
                    return Ok(());
                }
                last_captured = frame.meta.data["captured"].as_f64().unwrap_or(0.0);
                last_sent_at = Some(Instant::now());
                last_sent = Some(frame);
            }
            Ok(None) => {
                // Unchanged screen: the heartbeat is due once HEARTBEAT_S has
                // passed since the last frame went out (real or heartbeat).
                let due = last_sent_at.is_some_and(|at| at.elapsed().as_secs_f64() >= HEARTBEAT_S);
                if due {
                    if let Some(last) = &last_sent {
                        let ts = clock.elapsed().as_secs_f64();
                        let beat = heartbeat_of(last, seq, ts, last_captured);
                        seq = seq.wrapping_add(1);
                        if out.send(beat).is_err() {
                            return Ok(());
                        }
                        last_sent_at = Some(Instant::now());
                    }
                }
            }
            Err(e) => return Err(e),
        }
        if interval > std::time::Duration::ZERO {
            std::thread::sleep(interval);
        }
    }
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::MediaHeader;
    use std::collections::VecDeque;

    fn solid(w: u32, h: u32, bgr: [u8; 3]) -> Bgra {
        let mut data = vec![0u8; (w * h * 4) as usize];
        for px in data.chunks_exact_mut(4) {
            px[..3].copy_from_slice(&bgr);
            px[3] = 255;
        }
        Bgra {
            width: w,
            height: h,
            data,
        }
    }

    fn screen(v: u8) -> CapturedScreen {
        CapturedScreen {
            bgra: solid(2, 2, [v, 0, 0]),
            jpeg: vec![0xFF, v],
            display: 1,
            scale: 1.0,
            region: None,
        }
    }

    struct FakeScreenSource {
        frames: VecDeque<CapturedScreen>,
    }

    impl ScreenSource for FakeScreenSource {
        fn grab(&mut self) -> Result<Option<CapturedScreen>, String> {
            Ok(self.frames.pop_front())
        }
    }

    // ── 13-byte header packing (>BdI) ──────────────────────────────────────

    #[test]
    fn packs_screen_frame_header_big_endian_then_jpeg() {
        let jpeg = vec![0xFF, 0xD8, 0xAA, 0x55];
        let frame = pack_screen_frame(17, 12.483, &jpeg);
        assert_eq!(frame.len(), MEDIA_HEADER_LEN + jpeg.len());
        assert_eq!(frame[0], MEDIA_SCREEN_FRAME);
        // ts: float64 big-endian at bytes 1..9.
        let ts = f64::from_be_bytes(frame[1..9].try_into().unwrap());
        assert!((ts - 12.483).abs() < 1e-9, "{ts}");
        // seq: u32 big-endian at bytes 9..13.
        let seq = u32::from_be_bytes(frame[9..13].try_into().unwrap());
        assert_eq!(seq, 17);
        assert_eq!(&frame[MEDIA_HEADER_LEN..], &jpeg);
        // Round-trip through the protocol parser.
        let header = MediaHeader::parse(&frame).unwrap();
        assert_eq!(header.kind, MEDIA_SCREEN_FRAME);
        assert_eq!(header.seq, 17);
        assert!((header.ts - 12.483).abs() < 1e-9);
    }

    #[test]
    fn packs_screen_frame_with_empty_jpeg_is_exactly_13_bytes() {
        let frame = pack_screen_frame(0, 0.0, &[]);
        assert_eq!(frame.len(), MEDIA_HEADER_LEN);
        assert_eq!(frame[0], 1);
    }

    // ── media.frame.meta generation ────────────────────────────────────────

    #[test]
    fn media_frame_meta_envelope_has_protocol_fields_and_same_seq() {
        let env = frame_meta_envelope(17, 12.5, 1280, 800, 1, 1.0, 12.483);
        assert_eq!(env.kind, "media.frame.meta");
        assert_eq!(env.data["seq"].as_u64(), Some(17));
        assert_eq!(env.data["width"].as_u64(), Some(1280));
        assert_eq!(env.data["height"].as_u64(), Some(800));
        assert_eq!(env.data["display"].as_u64(), Some(1));
        assert_eq!(env.data["scale"].as_f64(), Some(1.0));
        assert_eq!(
            env.data["changed_rect"].as_array().map(|a| a.len()),
            Some(0),
            "full-screen capture has no damage rect"
        );
        assert_eq!(env.data["captured"].as_f64(), Some(12.483));
        // The envelope carries the frame ts.
        assert_eq!(env.ts, Some(12.5));
    }

    #[test]
    fn heartbeat_rebuilds_the_last_frame_under_a_new_seq_and_ts() {
        // A static screen: the last frame goes out again under a fresh seq/ts
        // so the brain reads it as a new frame; the pixels and geometry stay,
        // and `captured` keeps the pixels' real age (the last real grab).
        let last = SentFrame {
            meta: frame_meta_envelope(3, 10.0, 640, 480, 1, 1.0, 10.0),
            binary: vec![1, 2, 3],
        };
        let hb = heartbeat_of(&last, 4, 12.5, 10.0);
        assert_eq!(hb.binary, last.binary, "the same pixels go out again");
        assert_eq!(hb.meta.kind, "media.frame.meta");
        assert_eq!(hb.meta.data["seq"], 4, "a fresh seq, or the brain drops it");
        assert_eq!(hb.meta.ts, Some(12.5), "a fresh ts");
        assert_eq!(hb.meta.data["captured"], 10.0, "captured stays the pixels' real age");
        assert_eq!(hb.meta.data["width"], 640);
        assert_eq!(hb.meta.data["height"], 480);
    }

    #[test]
    fn meta_ts_and_seq_match_the_binary_header() {
        let ts = 42.25;
        let env = frame_meta_envelope(3, ts, 640, 480, 1, 1.0, ts);
        let binary = pack_screen_frame(3, ts, &[1, 2, 3]);
        let header = MediaHeader::parse(&binary).unwrap();
        assert_eq!(env.ts, Some(header.ts), "same ts in meta and binary");
        assert_eq!(env.data["seq"].as_u64(), Some(header.seq as u64), "same seq");
        // Serialized JSON keeps the protocol field names.
        let json = serde_json::to_value(&env).unwrap();
        assert_eq!(json["type"].as_str(), Some("media.frame.meta"));
        assert!(json["data"]["seq"].is_number());
        assert!(json["data"]["captured"].is_number());
    }

    // ── FrameGate ──────────────────────────────────────────────────────────

    #[test]
    fn gate_sends_first_frame_and_skips_identical() {
        let mut gate = FrameGate::new();
        let f = solid(4, 4, [7, 7, 7]);
        assert!(gate.should_send(&f), "the first frame always sends");
        assert!(!gate.should_send(&f), "an identical buffer is filtered");
        assert!(!gate.should_send(&f.clone()), "a clone is identical");
    }

    #[test]
    fn gate_sends_changed_frames_in_sequence() {
        let mut gate = FrameGate::new();
        let a = solid(2, 2, [1, 0, 0]);
        let b = solid(2, 2, [2, 0, 0]);
        assert!(gate.should_send(&a));
        assert!(!gate.should_send(&a));
        assert!(gate.should_send(&b), "changed content sends");
        assert!(gate.should_send(&a), "back to a: differs from b, sends");
        assert!(!gate.should_send(&a));
    }

    #[test]
    fn gate_detects_size_change_as_difference() {
        let mut gate = FrameGate::new();
        let same_data = vec![5u8; 16];
        let f1 = Bgra {
            width: 4,
            height: 4,
            data: same_data.clone(),
        };
        let f2 = Bgra {
            width: 2,
            height: 8,
            data: same_data,
        };
        assert!(gate.should_send(&f1));
        assert!(!gate.should_send(&f1.clone()));
        assert!(
            gate.should_send(&f2),
            "a different size is a change even with equal bytes"
        );
    }

    // ── resize calculation (>1920 long edge) ───────────────────────────────

    #[test]
    fn fit_caps_the_long_edge_of_landscape_frames() {
        for ((w, h), want) in [
            ((3840, 2160), (1920, 1080)),
            ((3440, 1440), (1920, 803)),
            ((1920, 1080), (1920, 1080)),
            ((1080, 1920), (1080, 1920)),
        ] {
            let out = fit(Bgra::black(w, h), MAX_EDGE);
            assert_eq!((out.width, out.height), want, "{w}x{h}");
        }
    }

    #[test]
    fn fit_caps_the_height_of_portrait_frames() {
        // Capping only the width left the longer edge over the limit.
        for ((w, h), want) in [
            ((2160, 3840), (1080, 1920)),
            ((1600, 2560), (1200, 1920)),
            ((1920, 2880), (1280, 1920)),
            ((1, 2160), (1, 1920)),
            ((2, 4096), (1, 1920)),
            ((1001, 3000), (640, 1920)),
        ] {
            let out = fit(Bgra::black(w, h), MAX_EDGE);
            assert_eq!((out.width, out.height), want, "{w}x{h}");
        }
    }

    #[test]
    fn fit_leaves_frames_at_or_below_the_cap_untouched() {
        for (w, h) in [(1920, 1080), (1080, 1920), (800, 600), (1920, 1920)] {
            let src = solid(w, h, [3, 4, 5]);
            assert_eq!(fit(src.clone(), MAX_EDGE), src, "{w}x{h}");
        }
    }

    #[test]
    fn downscale_keeps_aspect_and_averages() {
        let mut b = solid(4, 2, [0, 0, 0]);
        b.data[0] = 200; // (0,0) blue 200
        let d = downscale(b.clone(), 2);
        assert_eq!((d.width, d.height), (2, 1));
        assert_eq!(d.data[0], 50, "four pixels averaged");
        assert_eq!(downscale(b.clone(), 1920), b, "small frames untouched");
    }

    #[test]
    fn fit_averages_rows_even_when_the_width_cannot_shrink() {
        let mut strip = Bgra::black(1, 4);
        for (i, px) in strip.data.chunks_exact_mut(4).enumerate() {
            px[0] = 20 * i as u8;
        }
        let out = fit(strip, 2);
        assert_eq!((out.width, out.height), (1, 2));
        assert_eq!(out.data, [10, 0, 0, 255, 50, 0, 0, 255]);
    }

    #[test]
    fn fit_keeps_both_edges_within_the_cap_and_the_aspect() {
        for w in 1..=40 {
            for h in 1..=40 {
                let src = Bgra::black(w, h);
                let out = fit(src.clone(), 16);
                let got = format!("{w}x{h} -> {}x{}", out.width, out.height);
                if w.max(h) <= 16 {
                    assert_eq!(out, src, "{got}");
                    continue;
                }
                if h <= w {
                    assert_eq!(out, downscale(src, 16), "{got}");
                }
                assert_eq!(out.width.max(out.height), 16, "{got}");
                assert!(out.width.min(out.height) >= 1, "{got}");
                let skew = (out.width * h).abs_diff(out.height * w);
                assert!(skew <= w.max(h), "{got}");
            }
        }
    }

    // ── supporting pure logic ──────────────────────────────────────────────

    #[test]
    fn has_pixels_rejects_empty_and_negative_sizes() {
        assert!(!has_pixels(0, 720));
        assert!(!has_pixels(1280, 0));
        assert!(!has_pixels(-1, -1));
        assert!(has_pixels(1280, 720));
    }

    #[test]
    fn bgr24_rows_are_padded_to_four_bytes() {
        let (stride, buf) = to_bgr24(&solid(3, 2, [1, 2, 3]));
        assert_eq!(stride, 12);
        assert_eq!(&buf[..9], &[1, 2, 3, 1, 2, 3, 1, 2, 3]);
        assert_eq!(buf.len(), 24);
    }

    #[test]
    fn readback_strips_row_padding() {
        let mut rows = vec![0u8; 2 * 16];
        rows[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        rows[16..24].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
        let b = Bgra::from_rows(2, 2, 16, &rows).unwrap();
        assert_eq!(b.data, (1..=16).collect::<Vec<u8>>());
        assert!(Bgra::from_rows(2, 2, 4, &rows).is_err());
        assert!(Bgra::from_rows(2, 3, 16, &rows).is_err());
    }

    #[test]
    fn capture_unavailable_explains_session_zero_and_unsupported_sessions() {
        let why =
            capture_unavailable(Some(0), Err("the specified service is not installed".into())).unwrap();
        assert!(why.contains("session 0"), "{why}");
        assert!(!why.contains("1903"), "{why}");
        assert_eq!(capture_unavailable(Some(7), Ok(true)), None);
        assert_eq!(capture_unavailable(None, Ok(true)), None);
        let off = capture_unavailable(Some(7), Ok(false)).unwrap();
        assert!(off.contains("not available in this session"), "{off}");
        let why = capture_unavailable(Some(7), Err("Class not registered (0x80040154)".into())).unwrap();
        assert!(why.contains("0x80040154") && why.contains("check failed"), "{why}");
        // A session id that cannot be read does not count as session 0.
        assert!(capture_unavailable(None, Ok(false)).unwrap().contains("not available"));
    }

    // ── capture tick (loop core, fake source) ──────────────────────────────

    #[test]
    fn capture_tick_sends_only_changed_frames_with_increasing_seq() {
        let mut source = FakeScreenSource {
            frames: vec![screen(1), screen(1), screen(2)].into(),
        };
        let mut gate = FrameGate::new();
        let mut seq = 0u32;
        let clock = Instant::now();

        let first = capture_tick(&mut source, &mut gate, &mut seq, clock)
            .unwrap()
            .expect("the first frame sends");
        assert_eq!(first.meta.kind, "media.frame.meta");
        assert_eq!(first.meta.data["seq"].as_u64(), Some(0));
        // Binary: 13-byte header + the JPEG bytes, same seq and ts as meta.
        assert_eq!(first.binary.len(), MEDIA_HEADER_LEN + 2);
        let header = MediaHeader::parse(&first.binary).unwrap();
        assert_eq!(header.kind, MEDIA_SCREEN_FRAME);
        assert_eq!(header.seq, 0);
        assert_eq!(first.meta.ts, Some(header.ts), "meta ts == binary ts");
        assert_eq!(&first.binary[MEDIA_HEADER_LEN..], &[0xFF, 1]);

        let second = capture_tick(&mut source, &mut gate, &mut seq, clock).unwrap();
        assert!(second.is_none(), "an identical frame is filtered");
        assert_eq!(seq, 1, "seq advances only for sent frames");

        let third = capture_tick(&mut source, &mut gate, &mut seq, clock)
            .unwrap()
            .expect("the changed frame sends");
        let header3 = MediaHeader::parse(&third.binary).unwrap();
        assert_eq!(header3.seq, 1);
        assert_eq!(third.meta.data["seq"].as_u64(), Some(1));
        assert_eq!(&third.binary[MEDIA_HEADER_LEN..], &[0xFF, 2]);
    }

    #[test]
    fn capture_tick_propagates_source_errors() {
        struct Failing;
        impl ScreenSource for Failing {
            fn grab(&mut self) -> Result<Option<CapturedScreen>, String> {
                Err("device lost".into())
            }
        }
        let mut gate = FrameGate::new();
        let mut seq = 0u32;
        let err = capture_tick(&mut Failing, &mut gate, &mut seq, Instant::now()).unwrap_err();
        assert!(err.contains("device lost"), "{err}");
    }

    // ── private-mode composite (ported from upstream frame.rs tests) ───────

    #[test]
    fn composite_holds_only_the_target_windows_on_black() {
        let red = solid(4, 4, [0, 0, 255]);
        let blue = solid(4, 4, [255, 0, 0]);
        // Region 10x6 at (100, 100). Red window at (101, 101), blue at (104, 102) on top of it.
        let layers = [
            Layer {
                image: &red,
                origin: [101.0, 101.0],
                keep: [101.0, 101.0, 4.0, 4.0],
            },
            Layer {
                image: &blue,
                origin: [104.0, 102.0],
                keep: [104.0, 102.0, 4.0, 4.0],
            },
        ];
        let out = composite([100.0, 100.0, 10.0, 6.0], &layers);
        let at = |x: usize, y: usize| out.data[(y * 10 + x) * 4..(y * 10 + x) * 4 + 3].to_vec();
        assert_eq!((out.width, out.height), (10, 6));
        assert_eq!(at(0, 0), vec![0, 0, 0], "padding is black");
        assert_eq!(at(1, 1), vec![0, 0, 255]);
        assert_eq!(at(4, 2), vec![255, 0, 0], "upper window wins");
        assert_eq!(at(9, 0), vec![0, 0, 0]);
        // A keep rect larger than the capture: the uncaptured part stays black.
        let small = solid(1, 1, [9, 9, 9]);
        let out = composite(
            [0.0, 0.0, 3.0, 1.0],
            &[Layer {
                image: &small,
                origin: [0.0, 0.0],
                keep: [0.0, 0.0, 3.0, 1.0],
            }],
        );
        assert_eq!(&out.data[..3], &[9, 9, 9]);
        assert_eq!(&out.data[4..7], &[0, 0, 0]);
    }

    #[test]
    fn composite_keeps_lower_pixels_outside_the_upper_capture() {
        let region = [-3.0, -1.0, 5.0, 3.0];
        let lower = solid(5, 3, [9, 7, 8]);
        let mut upper = solid(3, 2, [0, 7, 8]);
        for (i, pixel) in upper.data.chunks_exact_mut(4).enumerate() {
            pixel[0] = i as u8 + 1;
            pixel[3] = 0;
        }
        // The upper window's keep rect is larger than its captured pixels.
        let layers = [
            Layer {
                image: &lower,
                origin: [-3.0, -1.0],
                keep: region,
            },
            Layer {
                image: &upper,
                origin: [-2.0, -1.0],
                keep: region,
            },
        ];
        let out = composite(region, &layers);
        let expected = [9, 1, 2, 3, 9, 9, 4, 5, 6, 9, 9, 9, 9, 9, 9];
        let pixels: Vec<_> = expected.into_iter().flat_map(|blue| [blue, 7, 8, 255]).collect();
        assert_eq!(out.data, pixels);
    }

    #[test]
    fn composite_keeps_the_pixel_mapping_at_fractional_origins() {
        let mut image = solid(7, 1, [0, 0, 0]);
        for (i, pixel) in image.data.chunks_exact_mut(4).enumerate() {
            pixel[0] = i as u8 + 1;
        }
        let layer = Layer {
            image: &image,
            origin: [0.1, 0.0],
            keep: [1.1, 0.0, 5.0, 1.0],
        };
        // At x=4, (0.1 + 4) - 0.1 rounds just below 4, repeating column 3.
        let out = composite([0.1, 0.0, 7.0, 1.0], &[layer]);
        let blue: Vec<_> = out.data.chunks_exact(4).map(|p| p[0]).collect();
        assert_eq!(blue, [0, 2, 3, 4, 4, 6, 0]);
    }

    /// The per-pixel compositor `composite` replaced: one window lookup per
    /// pixel. The column runs must give the same bytes.
    fn composite_per_pixel(region: [f64; 4], layers: &[Layer]) -> Bgra {
        let w = region[2].round().max(1.0) as u32;
        let h = region[3].round().max(1.0) as u32;
        let mut out = Bgra::black(w, h);
        for l in layers {
            let local = [l.keep[0] - region[0], l.keep[1] - region[1], l.keep[2], l.keep[3]];
            let Some([x, y, kw, kh]) = super::clamp_rect(local, w, h) else {
                continue;
            };
            for oy in y..y + kh {
                for ox in x..x + kw {
                    let gx = region[0] + ox as f64 - l.origin[0];
                    let gy = region[1] + oy as f64 - l.origin[1];
                    if gx < 0.0 || gy < 0.0 || gx >= l.image.width as f64 || gy >= l.image.height as f64 {
                        continue;
                    }
                    let src = l.image.px(gx as u32, gy as u32);
                    let i = (oy as usize * w as usize + ox as usize) * 4;
                    out.data[i..i + 3].copy_from_slice(&src[..3]);
                }
            }
        }
        out
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// A whole number in [-span, span] plus a fraction. Region and
        /// origins share these fractions, so global-to-window positions land
        /// just below or above whole columns as often as they do on screen.
        fn coord(&mut self, span: u64) -> f64 {
            const FRACTIONS: [f64; 8] = [0.0, 0.0, 0.1, 0.2, 0.25, 0.3, 0.7, 0.9];
            let whole = (self.next() % (2 * span + 1)) as f64 - span as f64;
            whole + FRACTIONS[(self.next() % 8) as usize]
        }
    }

    #[test]
    fn composite_matches_the_per_pixel_mapping_on_random_layouts() {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..2_000 {
            let region = [
                r.coord(50),
                r.coord(50),
                r.coord(30).abs() + 1.0,
                r.coord(20).abs() + 1.0,
            ];
            let images: Vec<Bgra> = (0..1 + r.next() % 3)
                .map(|_| {
                    let (w, h) = (1 + r.next() % 40, 1 + r.next() % 30);
                    let data = (0..w * h * 4).map(|_| r.next() as u8).collect();
                    Bgra {
                        width: w as u32,
                        height: h as u32,
                        data,
                    }
                })
                .collect();
            let layers: Vec<Layer> = images
                .iter()
                .map(|image| Layer {
                    image,
                    origin: [r.coord(60), r.coord(60)],
                    keep: [r.coord(60), r.coord(60), r.coord(45).abs(), r.coord(45).abs()],
                })
                .collect();
            assert_eq!(
                composite(region, &layers).data,
                composite_per_pixel(region, &layers).data,
                "region {region:?}"
            );
        }
    }

    #[test]
    fn crop_takes_the_region_from_a_display_with_an_origin() {
        let mut d = solid(4, 2, [0, 0, 0]);
        let (x, y, width) = (3, 1, 4);
        d.data[(y * width + x) * 4] = 77; // pixel (3, 1)
        let c = crop(&d, [-4.0, 0.0], [-1.0, 1.0, 1.0, 1.0]).unwrap();
        assert_eq!((c.width, c.height, c.data[0]), (1, 1, 77));
        assert!(crop(&d, [0.0, 0.0], [10.0, 10.0, 5.0, 5.0]).is_err());
    }

    #[test]
    fn private_capture_fails_closed() {
        // The bound instance alive and its windows on screen: capture runs.
        assert!(private_capture_check(true, 2).is_ok());
        // The pid is gone or reused: stop for good with stale_target.
        assert_eq!(private_capture_check(false, 3).unwrap_err(), "stale_target");
        // Alive but no window of the target: no frame, no_target_app.
        assert_eq!(private_capture_check(true, 0).unwrap_err(), "no_target_app");
    }
}
