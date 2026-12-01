// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows.Graphics.Capture (WGC) backend for window screenshots.
//!
//! Used when PrintWindow returns black (UWP / DirectComposition) AND/OR
//! when the target window is occluded by another window. WGC captures
//! the window's own composited frames out of DWM regardless of z-order,
//! which is the only correct way to screenshot UWP apps like Calculator
//! when they're behind the user's terminal.
//!
//! Constraints:
//! - Minimum OS: Windows 10 version 1903 (~April 2019). ~100% of users
//!   today; we surface a structured error on older builds.
//! - Cannot capture **minimized** windows. They have no rendered content.
//!   `get_window_state` still returns the UIA tree for a minimized target
//!   (the screenshot is reported unavailable). We surface this as an
//!   error with the recommended fallback.
//! - First use pays D3D11 device creation unless runtime startup prewarming
//!   has already completed. Devices and capture sessions are then reused.

use anyhow::{bail, Context, Result};
use std::time::Duration;

use windows::{
    core::Interface,
    Graphics::{
        Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct3D::{
                D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
                D3D_FEATURE_LEVEL_11_0,
            },
            Direct3D11::{
                D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
                D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
                D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
            },
            Dxgi::IDXGIDevice,
        },
        System::WinRT::{
            Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
            Graphics::Capture::IGraphicsCaptureItemInterop,
        },
        UI::WindowsAndMessaging::IsIconic,
    },
};

// ── persistent per-window capture sessions ─────────────────────────────────
//
// cua-plus optimization: the upstream implementation built a D3D11 device,
// WinRT frame pool, and capture session from scratch on EVERY screenshot
// (~296ms median on XAML windows, measured), then tore them down. Reads
// dominate agent cost, so this made every screenshot-including read pay a
// flat quarter-second. WGC sessions are designed to be long-lived: the pool
// keeps accumulating frames as DWM composes them, so a warm session answers
// a capture request with zero setup and usually zero wait — frames that
// arrived since the last drain are already queued.
//
// Correctness of frame reuse: WGC produces a frame ONLY when the window's
// composited content changes. Therefore, when the pool queue is empty the
// last copied frame IS the current content — except for the compositor-
// latency race (content changed in the last frame-cycle or two, frame not
// yet queued). We cover that race by waiting up to 48ms (~3 cycles at 60fps)
// for a late frame before falling back to the retained copy, so consumers
// never see content more than one frame-generation stale.
//
// Lifecycle: sessions are keyed by hwnd and driver class, dropped on resize
// (item size mismatch), window destruction, copy failure, or after 120s idle;
// at most 8 live sessions (LRU eviction). Hardware and WARP devices are shared
// process-wide because device creation dominates cold setup. All access is
// serialized through one mutex —
// the D3D11 immediate context is single-threaded, and mutex-serialized use
// from different threads is the documented pattern.

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum WgcDriverKind {
    Hardware,
    Warp,
}

impl WgcDriverKind {
    fn d3d_driver_type(self) -> D3D_DRIVER_TYPE {
        match self {
            Self::Hardware => D3D_DRIVER_TYPE_HARDWARE,
            Self::Warp => D3D_DRIVER_TYPE_WARP,
        }
    }
}

struct WgcDevice {
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    direct3d_device: IDirect3DDevice,
}

struct WgcSession {
    device: std::sync::Arc<WgcDevice>,
    driver_kind: WgcDriverKind,
    pool: Direct3D11CaptureFramePool,
    _session: windows::Graphics::Capture::GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    width: i32,
    height: i32,
    last_bgra: Option<(Vec<u8>, u32, u32)>,
    last_used: std::time::Instant,
}

type WgcSessionKey = (u64, WgcDriverKind);

struct WgcState {
    sessions: std::collections::HashMap<WgcSessionKey, WgcSession>,
    hardware_device: Option<std::sync::Arc<WgcDevice>>,
    warp_device: Option<std::sync::Arc<WgcDevice>>,
    interop_factory: Option<IGraphicsCaptureItemInterop>,
}

impl WgcState {
    fn new() -> Self {
        Self {
            sessions: std::collections::HashMap::new(),
            hardware_device: None,
            warp_device: None,
            interop_factory: None,
        }
    }

    fn device_slot(&mut self, kind: WgcDriverKind) -> &mut Option<std::sync::Arc<WgcDevice>> {
        match kind {
            WgcDriverKind::Hardware => &mut self.hardware_device,
            WgcDriverKind::Warp => &mut self.warp_device,
        }
    }
}

// COM/WinRT interface pointers are not auto-Send, but every access is
// serialized through WGC_STATE: no two threads ever touch a session or device
// concurrently, and moving them across threads under that guarantee is the
// documented usage pattern for the D3D11 immediate context.
unsafe impl Send for WgcDevice {}
unsafe impl Send for WgcSession {}
unsafe impl Send for WgcState {}

static WGC_STATE: std::sync::Mutex<Option<WgcState>> = std::sync::Mutex::new(None);

const WGC_SESSION_IDLE_EVICT: Duration = Duration::from_secs(120);
const WGC_SESSION_MAX: usize = 8;
/// How long a warm session waits for a late frame before reusing the
/// retained copy (covers the compositor-latency race; ~3 cycles at 60fps).
const WGC_LATE_FRAME_WAIT: Duration = Duration::from_millis(48);
const WGC_LATE_FRAME_POLL: Duration = Duration::from_millis(4);
/// First-frame deadline for a freshly created session (unchanged semantics).
const WGC_FIRST_FRAME_DEADLINE: Duration = Duration::from_millis(1500);

fn wgc_state() -> std::sync::MutexGuard<'static, Option<WgcState>> {
    let mut guard = WGC_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(WgcState::new());
    }
    guard
}

fn evict_wgc_sessions(map: &mut std::collections::HashMap<WgcSessionKey, WgcSession>) {
    let now = std::time::Instant::now();
    map.retain(|_, s| now.duration_since(s.last_used) < WGC_SESSION_IDLE_EVICT);
    while map.len() >= WGC_SESSION_MAX {
        if let Some(oldest) = map
            .iter()
            .max_by_key(|(_, s)| now.duration_since(s.last_used))
            .map(|(k, _)| *k)
        {
            map.remove(&oldest);
        } else {
            break;
        }
    }
}

fn invalidate_wgc_driver(state: &mut WgcState, kind: WgcDriverKind) {
    state
        .sessions
        .retain(|_, session| session.driver_kind != kind);
    *state.device_slot(kind) = None;
}

/// Warm the hardware capture device on a worker thread after interactive
/// runtime admission. Device creation is the dominant cold-capture cost
/// (226 ms measured); doing it here hides that cost behind process startup,
/// window launch, and agent planning instead of charging it to the first
/// screenshot/visual-verification action. Failure is deliberately ignored:
/// the real capture path retries synchronously and returns the actionable error.
pub fn prewarm_hardware_device() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| {
            let mut guard = wgc_state();
            let state = guard.as_mut().expect("state initialized");
            if state.interop_factory.is_none() {
                state.interop_factory =
                    windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                        .ok();
            }
            if state.hardware_device.is_none() {
                match unsafe { create_wgc_device(WgcDriverKind::Hardware) } {
                    Ok(device) => {
                        state.hardware_device = Some(std::sync::Arc::new(device));
                    }
                    Err(error) => {
                        tracing::debug!(%error, "hardware WGC startup prewarm unavailable");
                    }
                }
            }
        });
    });
}

/// Copy a WGC frame's texture out to a BGRA Vec (the row-copy logic shared
/// by both the cold and warm paths).
unsafe fn copy_frame_bgra(
    d3d_device: &ID3D11Device,
    d3d_context: &ID3D11DeviceContext,
    frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
) -> Result<(Vec<u8>, u32, u32)> {
    let surface = frame.Surface().context("frame.Surface")?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .context("IDirect3DSurface → IDirect3DDxgiInterfaceAccess cast")?;
    let frame_texture: ID3D11Texture2D = access
        .GetInterface()
        .context("IDirect3DDxgiInterfaceAccess::GetInterface(ID3D11Texture2D)")?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    frame_texture.GetDesc(&mut desc);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
    desc.MiscFlags = 0;
    let mut staging: Option<ID3D11Texture2D> = None;
    d3d_device
        .CreateTexture2D(&desc, None, Some(&mut staging))
        .context("CreateTexture2D(staging)")?;
    let staging = staging.context("CreateTexture2D returned a None texture")?;
    d3d_context.CopyResource(&staging, &frame_texture);
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    d3d_context
        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        .context("ID3D11DeviceContext::Map")?;
    let width = desc.Width as usize;
    let height = desc.Height as usize;
    let stride = mapped.RowPitch as usize;
    let mut bgra = vec![0u8; width * height * 4];
    let src_base = mapped.pData as *const u8;
    for row in 0..height {
        std::ptr::copy_nonoverlapping(
            src_base.add(row * stride),
            bgra.as_mut_ptr().add(row * width * 4),
            width * 4,
        );
    }
    d3d_context.Unmap(&staging, 0);
    Ok((bgra, width as u32, height as u32))
}

/// Build the reusable D3D11/WinRT device objects for one driver class.
/// D3D11 device creation dominates cold WGC setup (226 ms measured on the
/// Windows validation host), so hardware and WARP each keep one process-wide
/// device instead of paying that cost for every target window.
unsafe fn create_wgc_device(kind: WgcDriverKind) -> Result<WgcDevice> {
    let mut d3d_device: Option<ID3D11Device> = None;
    let mut d3d_context: Option<ID3D11DeviceContext> = None;
    let driver_type = kind.d3d_driver_type();
    D3D11CreateDevice(
        None,
        driver_type,
        windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        Some(&[D3D_FEATURE_LEVEL_11_0]),
        D3D11_SDK_VERSION,
        Some(&mut d3d_device),
        None,
        Some(&mut d3d_context),
    )
    .with_context(|| {
        format!("D3D11CreateDevice failed ({driver_type:?}, feature-level 11.0 + BGRA)")
    })?;
    let d3d_device = d3d_device.context("D3D11CreateDevice returned a None device")?;
    let d3d_context = d3d_context.context("D3D11CreateDevice returned a None context")?;

    let dxgi_device: IDXGIDevice = d3d_device
        .cast()
        .context("ID3D11Device → IDXGIDevice cast")?;
    let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
        .context("CreateDirect3D11DeviceFromDXGIDevice failed")?;
    let direct3d_device: IDirect3DDevice = inspectable
        .cast()
        .context("CreateDirect3D11DeviceFromDXGIDevice → IDirect3DDevice cast")?;

    Ok(WgcDevice {
        d3d_device,
        d3d_context,
        direct3d_device,
    })
}

/// Build a fresh persistent capture session for `hwnd` using the shared
/// device for its driver class. Per-window work is now limited to capture-item
/// lookup, frame-pool creation, and starting that window's session.
unsafe fn create_wgc_session(
    state: &mut WgcState,
    hwnd: HWND,
    kind: WgcDriverKind,
) -> Result<WgcSession> {
    if state.interop_factory.is_none() {
        state.interop_factory = Some(
            windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .context("IGraphicsCaptureItemInterop activation factory")?,
        );
    }
    let interop_factory = state
        .interop_factory
        .as_ref()
        .expect("interop factory initialized")
        .clone();
    let item: GraphicsCaptureItem = interop_factory.CreateForWindow(hwnd).context(
        "IGraphicsCaptureItemInterop::CreateForWindow failed — \
         requires Win10 1903+ and the target window must exist",
    )?;
    let item_size = item.Size().context("GraphicsCaptureItem::Size")?;
    if item_size.Width <= 0 || item_size.Height <= 0 {
        bail!(
            "WGC item size is {}x{} — target may be hidden/cloaked. \
             Try restoring the window or use UIA.",
            item_size.Width,
            item_size.Height
        );
    }

    if state.device_slot(kind).is_none() {
        *state.device_slot(kind) = Some(std::sync::Arc::new(create_wgc_device(kind)?));
    }
    let device = state
        .device_slot(kind)
        .as_ref()
        .expect("device initialized")
        .clone();

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &device.direct3d_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        item_size,
    )
    .context("Direct3D11CaptureFramePool::CreateFreeThreaded")?;
    let session = pool
        .CreateCaptureSession(&item)
        .context("Direct3D11CaptureFramePool::CreateCaptureSession")?;
    let _ = session.SetIsBorderRequired(false);
    let _ = session.SetIsCursorCaptureEnabled(false);
    session
        .StartCapture()
        .context("GraphicsCaptureSession::StartCapture")?;

    Ok(WgcSession {
        device,
        driver_kind: kind,
        pool,
        _session: session,
        item,
        width: item_size.Width,
        height: item_size.Height,
        last_bgra: None,
        last_used: std::time::Instant::now(),
    })
}

/// Capture through the persistent-session cache. Warm sessions answer with
/// the newest queued frame (zero wait in the common changed-content case)
/// or the retained copy when nothing was recomposed (after covering the
/// compositor-latency race window).
unsafe fn wgc_capture_cached(hwnd: HWND, kind: WgcDriverKind) -> Result<(Vec<u8>, u32, u32)> {
    use windows::Win32::UI::WindowsAndMessaging::IsWindow;

    let hwnd_raw = hwnd.0 as u64;
    let key = (hwnd_raw, kind);
    let mut guard = wgc_state();
    let state = guard.as_mut().expect("state initialized");
    evict_wgc_sessions(&mut state.sessions);

    // Drop sessions whose window died or resized (item size no longer matches).
    if let Some(existing) = state.sessions.get(&key) {
        let valid_window = IsWindow(Some(hwnd)).as_bool() && !IsIconic(hwnd).as_bool();
        let size_now = existing.item.Size().ok();
        let size_matches = size_now
            .map(|sz| sz.Width == existing.width && sz.Height == existing.height)
            .unwrap_or(false);
        if !valid_window || !size_matches {
            state.sessions.remove(&key);
        }
    }

    if !state.sessions.contains_key(&key) {
        let session = create_wgc_session(state, hwnd, kind)?;
        state.sessions.insert(key, session);
    }

    let session = state.sessions.get_mut(&key).expect("session present");
    session.last_used = std::time::Instant::now();

    // Drain every queued frame; the last one is the newest.
    let mut newest = None;
    while let Ok(frame) = session.pool.TryGetNextFrame() {
        newest = Some(frame);
    }

    if newest.is_none() {
        // Nothing queued. First capture on this session waits the full
        // deadline (initial frame always arrives for a rendered window);
        // warm sessions wait only the compositor-race window before the
        // retained copy is known-current.
        let wait_budget = if session.last_bgra.is_some() {
            WGC_LATE_FRAME_WAIT
        } else {
            WGC_FIRST_FRAME_DEADLINE
        };
        let deadline = std::time::Instant::now() + wait_budget;
        while std::time::Instant::now() < deadline && newest.is_none() {
            if let Ok(frame) = session.pool.TryGetNextFrame() {
                newest = Some(frame);
            } else {
                std::thread::sleep(WGC_LATE_FRAME_POLL);
            }
        }
    }

    match newest {
        Some(frame) => {
            match copy_frame_bgra(
                &session.device.d3d_device,
                &session.device.d3d_context,
                &frame,
            ) {
                Ok(copied) => {
                    session.last_bgra = Some(copied.clone());
                    Ok(copied)
                }
                Err(e) => {
                    // A copy failure usually means the shared device or pool went
                    // stale. Invalidate that driver class so the next call gets a
                    // fresh device rather than reusing a removed-device error.
                    invalidate_wgc_driver(state, kind);
                    Err(e)
                }
            }
        }
        None => {
            if let Some(cached) = &session.last_bgra {
                Ok(cached.clone())
            } else {
                state.sessions.remove(&key);
                bail!(
                    "WGC produced no frame within the deadline — DWM may not be \
                     compositing this window (cloaked / not actually rendered). \
                     Fall through to screen-region BitBlt."
                )
            }
        }
    }
}

/// Capture a window via WGC, returning BGRA pixels + (width, height).
/// Caller is responsible for encoding to PNG (or whatever format) via
/// `cua_driver_core::image_utils::encode_bgra_to_png`.
pub fn screenshot_window_via_wgc(hwnd: u64) -> Result<(Vec<u8>, u32, u32)> {
    unsafe { wgc_capture_impl(HWND(hwnd as *mut _), WgcDriverKind::Hardware) }
}

/// WARP isolates capture/readback from a broken virtual or hardware D3D driver.
/// It still captures the target's own DWM surface, including covered windows.
pub fn screenshot_window_via_wgc_software(hwnd: u64) -> Result<(Vec<u8>, u32, u32)> {
    unsafe { wgc_capture_impl(HWND(hwnd as *mut _), WgcDriverKind::Warp) }
}

unsafe fn wgc_capture_impl(hwnd: HWND, kind: WgcDriverKind) -> Result<(Vec<u8>, u32, u32)> {
    if IsIconic(hwnd).as_bool() {
        bail!(
            "WGC cannot capture a minimized window (no rendered content). \
             Call bring_to_front with this window_id to restore it first. \
             `get_window_state` still returns the \
             UIA tree for a minimized window (the screenshot is reported \
             unavailable)."
        );
    }

    wgc_capture_cached(hwnd, kind)
}
