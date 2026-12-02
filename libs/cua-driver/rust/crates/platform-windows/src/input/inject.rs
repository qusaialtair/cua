// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Universal background mouse actuator: coordinate-routed pointer/touch
//! injection that delivers a click to whatever window sits under a screen
//! point **without** `SetForegroundWindow` and **without** moving the user's
//! mouse cursor.
//!
//! Why this exists: the PostMessage path (`mouse::post_click`) is invisible and
//! never raises, but Chromium/Electron/GTK/WPF content silently ignore posted
//! synthetic `WM_*BUTTON` messages — their input arrives through the *system
//! input queue*, not the per-window message queue. The historical fallback for
//! those was `send_click_synthesized` (SendInput + a `SetForegroundWindow`
//! swap), which is exactly the visible "flash" we want to eliminate.
//!
//! Touch injection routes by coordinate through the system input queue (so
//! Chromium et al. accept it; the OS promotes it to `WM_*BUTTON` for legacy
//! Win32 windows that don't consume `WM_POINTER`), and — per the RE in
//! `docs/windows-background-input-re-plan.md` §4.4 — the kernel injection path
//! (`NtUserInjectMouseInput`/`NtUserInjectTouchInput`) gates only on a
//! per-process injection-enable, NOT on the target being foreground. The one
//! residual is that a tap on an *inactive* top-level window can still trigger
//! click-activation; we contain that with `NoActivateGuard` (WS_EX_NOACTIVATE)
//! plus a `force_foreground_attached(prev_fg)` re-assertion of the USER's
//! foreground afterward. Per the macOS-aligned contract a background actuation
//! never raises/restacks the target: when coordinate-routed input can't reach
//! it (occluded at the point), the caller returns `background_unavailable`
//! rather than raising it (see `target_visible_at_point`).
//!
//! Scope: left-button taps (single/double/triple). Right/middle have no clean
//! touch mapping; callers fall back to their existing routing for those.

use anyhow::{Result, bail};
use core::ffi::c_void;
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::Foundation::{HANDLE, HWND, POINT, RECT};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Controls::{
    CreateSyntheticPointerDevice, DestroySyntheticPointerDevice, HSYNTHETICPOINTERDEVICE,
    POINTER_FEEDBACK_DEFAULT, POINTER_TYPE_INFO, POINTER_TYPE_INFO_0,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, keybd_event,
};
use windows::Win32::UI::Input::Pointer::{
    InjectSyntheticPointerInput, POINTER_FLAG_DOWN, POINTER_FLAG_INCONTACT, POINTER_FLAG_INRANGE,
    POINTER_FLAG_UP, POINTER_FLAG_UPDATE, POINTER_INFO, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GWL_EXSTYLE, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId, IsWindow, LSFW_LOCK, LSFW_UNLOCK,
    LockSetForegroundWindow, PT_PEN, PT_TOUCH, SetForegroundWindow, SetWindowLongPtrW, WS_EX_NOACTIVATE,
    WindowFromPoint,
};

#[derive(Default)]
struct ForegroundLockState {
    holders: usize,
    locked: bool,
}

static FOREGROUND_LOCK_STATE: Mutex<ForegroundLockState> = Mutex::new(ForegroundLockState {
    holders: 0,
    locked: false,
});

/// Prevent other processes from taking the foreground during a background
/// launch. Windows automatically clears this lock on genuine user input; Drop
/// still balances the documented unlock call and overlapping driver launches.
pub struct ForegroundLockGuard {
    held: bool,
}

impl ForegroundLockGuard {
    pub fn acquire() -> Self {
        let mut state = FOREGROUND_LOCK_STATE.lock().unwrap();
        if state.holders == 0 {
            state.locked = unsafe { LockSetForegroundWindow(LSFW_LOCK) }.is_ok();
            if state.locked {
                tracing::debug!(target: "launch_app.focus_lock", "locked foreground changes during background launch");
            } else {
                tracing::warn!(target: "launch_app.focus_lock", "could not lock foreground changes during background launch");
            }
        }
        if state.locked {
            state.holders += 1;
        }
        Self { held: state.locked }
    }

    pub fn acquired(&self) -> bool {
        self.held
    }
}

impl Drop for ForegroundLockGuard {
    fn drop(&mut self) {
        if !self.held {
            return;
        }
        let mut state = FOREGROUND_LOCK_STATE.lock().unwrap();
        state.holders = state.holders.saturating_sub(1);
        if state.holders == 0 {
            let _ = unsafe { LockSetForegroundWindow(LSFW_UNLOCK) };
            state.locked = false;
            tracing::debug!(target: "launch_app.focus_lock", "unlocked foreground changes after background launch");
        }
    }
}

/// Bring `target` to the foreground using the AttachThreadInput trick, which
/// inherits the current foreground thread's FG-lock token so the swap is
/// honored even on a foreground-locked session without UIAccess (mirrors the
/// `bring_to_front` tool). Single attach, no retry loop — bounded. Returns
/// whether `target` actually became foreground.
pub(crate) unsafe fn force_foreground_attached(target: HWND) -> bool {
    let cur = GetForegroundWindow();
    if cur == target {
        return true;
    }
    let my_tid = GetCurrentThreadId();
    let mut pid = 0u32;
    let cur_tid = GetWindowThreadProcessId(cur, Some(&mut pid));
    let attached = cur_tid != 0 && cur_tid != my_tid;
    if attached {
        let _ = AttachThreadInput(my_tid, cur_tid, true);
    }
    let _ = SetForegroundWindow(target);
    if attached {
        let _ = AttachThreadInput(my_tid, cur_tid, false);
    }
    GetForegroundWindow() == target
}

/// Retry an explicit visible foreground transition after a reserved no-name
/// key grants this process the most-recent-input token. The key has no
/// application meaning; the retry count keeps the transition bounded.
pub(crate) unsafe fn force_foreground_assisted(target: HWND) -> (bool, bool) {
    if unsafe { force_foreground_attached(target) } {
        return (true, false);
    }

    const VK_NONAME: u8 = 0xFC;
    unsafe {
        keybd_event(VK_NONAME, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(VK_NONAME, 0, KEYEVENTF_KEYUP, 0);
    }
    for _ in 0..3 {
        if unsafe { force_foreground_attached(target) } {
            return (true, true);
        }
        sleep(Duration::from_millis(25));
    }
    (false, true)
}

/// Preserve the user's foreground after coordinate-routed background input.
///
/// Click activation for legacy windows promoted from pen/touch input is
/// asynchronous: the target can become foreground tens of milliseconds after
/// the injection call returns (measured on TkTopLevel). Call this while the
/// target's `NoActivateGuard` is still armed so the no-activate style covers
/// that asynchronous processing window. If activation nevertheless lands,
/// restore the previous foreground only when the *target* won it; a different
/// foreground owner means the user or another application intentionally took
/// control and must not be overridden.
unsafe fn settle_background_foreground(prev_fg: HWND, target: HWND) {
    if prev_fg.0.is_null() {
        return;
    }
    let target_root = {
        let root = GetAncestor(target, GA_ROOT);
        if root.0.is_null() { target } else { root }
    };
    if prev_fg == target_root {
        return;
    }
    let target_owns_foreground = |current: HWND| {
        if current.0.is_null() {
            return false;
        }
        let root = GetAncestor(current, GA_ROOT);
        let root = if root.0.is_null() { current } else { root };
        root == target_root
    };
    let mut current = GetForegroundWindow();
    if !target_owns_foreground(current) {
        // The legacy pen→mouse promotion path applies activation after the
        // injector returns. Sixty-five milliseconds covers the measured
        // asynchronous activation window while keeping click latency bounded.
        sleep(Duration::from_millis(65));
        current = GetForegroundWindow();
    }
    if !target_owns_foreground(current) {
        return;
    }
    let _ = force_foreground_assisted(prev_fg);
    sleep(Duration::from_millis(12));
    if target_owns_foreground(GetForegroundWindow()) {
        let _ = force_foreground_assisted(prev_fg);
    }
}

/// RAII guard that makes a specific target window **unable to become the
/// foreground/active window** for the duration of an actuation, by adding the
/// `WS_EX_NOACTIVATE` extended style to its top-level window.
///
/// Why this and not a global foreground-lock: our own injected/posted input
/// (or a UIA-Invoke) legitimizes the target's foreground claim, so even a
/// maxed `SPI_*FOREGROUNDLOCKTIMEOUT` won't stop the steal. `WS_EX_NOACTIVATE`
/// is categorical — Windows refuses to activate the window *at all* (clicks,
/// `SetForegroundWindow(self)` from WPF/XAML/Tauri handlers, mouse-activate) —
/// while the window still RECEIVES the click/key. It is per-window (no session
/// side effects) and reversed on drop. Covers the self-activation that the
/// EnableWindow/UWP bypass cannot (WPF `UIElement.Focus()`→SetForegroundWindow).
///
/// Not armed on a window parked on another Task View desktop (Win+Ctrl+D):
/// toggling the style re-registers its taskbar button, and the shell files it
/// under the desktop the user is viewing, so it lands there still cloaked
/// (#5711).
pub struct NoActivateGuard {
    // Store the handle as an integer so the guard is `Send` and can be held
    // across `.await` in the async tools.
    root_addr: isize,
    applied: bool,
}

impl NoActivateGuard {
    /// Arm on the top-level (GA_ROOT) ancestor of `hwnd`.
    pub fn arm(hwnd: HWND) -> Self {
        unsafe {
            let root = {
                let r = GetAncestor(hwnd, GA_ROOT);
                if r.0.is_null() { hwnd } else { r }
            };
            let prev = GetWindowLongPtrW(root, GWL_EXSTYLE);
            let want = WS_EX_NOACTIVATE.0 as isize;
            // Apply WS_EX_NOACTIVATE if not already set (prev can be 0, so don't
            // gate on it — we just need to check the bit and set it if absent).
            let applied = (prev & want) == 0 && on_current_task_view_desktop(root) && {
                SetWindowLongPtrW(root, GWL_EXSTYLE, prev | want);
                // Confirm it took (cross-process SetWindowLongPtr can be denied
                // by UIPI on higher-integrity targets).
                (GetWindowLongPtrW(root, GWL_EXSTYLE) & want) != 0
            };
            Self {
                root_addr: root.0 as isize,
                applied,
            }
        }
    }
}

impl Drop for NoActivateGuard {
    fn drop(&mut self) {
        if self.applied {
            unsafe {
                let root = HWND(self.root_addr as *mut _);
                let current = GetWindowLongPtrW(root, GWL_EXSTYLE);
                let noactivate = WS_EX_NOACTIVATE.0 as isize;
                // Clear only the bit this guard added. Restoring the full
                // captured value can clobber unrelated style changes the app
                // made while the background action was in flight.
                SetWindowLongPtrW(root, GWL_EXSTYLE, current & !noactivate);
            }
        }
    }
}

/// True when top-level `root` belongs to the Task View desktop the user is
/// viewing. Fails open (`true`) when the shell can't answer, e.g. no Explorer
/// in the session, so `NoActivateGuard` keeps its usual behavior there.
fn on_current_task_view_desktop(root: HWND) -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let manager: IVirtualDesktopManager =
            match CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL) {
                Ok(manager) => manager,
                Err(_) => return true,
            };
        manager
            .IsWindowOnCurrentVirtualDesktop(root)
            .map_or(true, |on| on.as_bool())
    }
}

/// PEN_FLAG_BARREL (winuser.h) — pen barrel button held == secondary (right)
/// button. `penFlags` is a raw u32 in the bindings, so use the literal.
const PEN_FLAG_BARREL: u32 = 0x00000001;

// (Removed ZorderGuard.) The macOS-aligned contract forbids a `background`
// actuation from raising/restacking the target: coordinate-routed pen/touch
// only lands on the topmost VISIBLE window, so an occluded target is reported
// as `background_unavailable` (see `target_visible_at_point`) and the agent
// escalates to `delivery_mode:"foreground"` instead of the driver raising it.

/// An `InjectSyntheticPointerInput` call failed partway through a stroke, so
/// part of the stroke may already have reached the target. A refusal built
/// from it reports the effect as `unverifiable` rather than `refused`.
#[derive(Debug)]
pub struct StrokeInterrupted(pub(crate) String);

impl std::fmt::Display for StrokeInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StrokeInterrupted {}

/// Successful coordinate injection plus any post-delivery uncertainty the
/// caller must surface. Synthetic pen input can move the system cursor even
/// though it is coordinate-routed; the actuator restores movement it still
/// owns and reports cases where that restoration is uncertain.
#[derive(Debug, Default)]
pub struct InjectClickOutcome {
    pub cursor_restore_uncertainty: Option<String>,
}

impl InjectClickOutcome {
    pub fn cursor_restore_suffix(&self) -> String {
        self.cursor_restore_uncertainty
            .as_deref()
            .map(|message| format!(" {message}."))
            .unwrap_or_default()
    }
}

/// Result metadata for a synthetic drag whose input completed the injection stream.
pub struct InjectDragOutcome {
    pub cursor_restore_uncertainty: Option<String>,
}

fn drag_cursor_restore_uncertainty(
    outcome: &Option<crate::input::mouse::CursorRestoreOutcome>,
) -> Option<String> {
    use crate::input::mouse::CursorRestoreOutcome;
    match outcome {
        Some(CursorRestoreOutcome::PositionUnavailable) => Some(
            "the original cursor position was unavailable; the cursor may remain on the injected drag path"
                .to_string(),
        ),
        Some(CursorRestoreOutcome::RestoreFailed(error)) => Some(format!(
            "cursor restoration after synthetic drag input failed ({error}); the cursor may              remain on the injected drag path"
        )),
        _ => None,
    }
}

/// `InjectSyntheticPointerInput` measures `ptPixelLocation` from the top-left
/// corner of the virtual desktop, not from the primary monitor's origin like
/// ordinary Win32 screen coordinates. On a layout with a monitor left of (or
/// above) the primary, passing screen coordinates through unchanged lands the
/// input `SM_XVIRTUALSCREEN`/`SM_YVIRTUALSCREEN` pixels away, often on another
/// monitor. See upstream #1981; this is the same virtual-desktop correction,
/// preserved separately from cursor-ownership screen coordinates.
fn screen_to_injection_point(sx: i32, sy: i32, virtual_left: i32, virtual_top: i32) -> (i32, i32) {
    (
        sx.saturating_sub(virtual_left),
        sy.saturating_sub(virtual_top),
    )
}

/// [`screen_to_injection_point`] against the live virtual-desktop origin.
fn injection_point(sx: i32, sy: i32) -> (i32, i32) {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };
    let (left, top) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    };
    screen_to_injection_point(sx, sy, left, top)
}

fn screen_path_to_injection_path(screen_path: &[(i32, i32)]) -> Vec<(i32, i32)> {
    screen_path
        .iter()
        .map(|&(x, y)| injection_point(x, y))
        .collect()
}

/// One down→up **pen** tap at screen `(sx, sy)`. When `barrel` is set the pen's
/// barrel button is held for the contact, which the system maps to a secondary
/// (right) click — both for `WM_POINTER`-aware apps (Chromium/WPF/UWP) and via
/// pen→mouse promotion for legacy Win32. A fresh synthetic pen device is
/// created and destroyed per tap. Pen input is reserved for secondary clicks:
/// primary taps use touch so Windows does not activate Shell Handwriting.
fn pen_taps(sx: i32, sy: i32, barrel: bool, count: usize) -> Result<()> {
    let (sx, sy) = injection_point(sx, sy);
    unsafe {
        let dev = CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT)
            .map_err(|e| anyhow::anyhow!("CreateSyntheticPointerDevice(PEN): {e}"))?;
        let pen_flags = if barrel { PEN_FLAG_BARREL } else { 0 };
        let mk = |flags| POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 {
                penInfo: POINTER_PEN_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_PEN,
                        pointerId: 0,
                        pointerFlags: flags,
                        sourceDevice: HANDLE::default(),
                        hwndTarget: HWND::default(),
                        ptPixelLocation: POINT { x: sx, y: sy },
                        ..Default::default()
                    },
                    penFlags: pen_flags,
                    penMask: 0,
                    pressure: 512,
                    rotation: 0,
                    tiltX: 0,
                    tiltY: 0,
                },
            },
        };
        let down = mk(POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT);
        let up = mk(POINTER_FLAG_UP);
        // Reuse the SAME synthetic device for every tap. A double/triple click
        // is two/three down-up cycles from one digitizer; creating a fresh
        // device per tap (the old loop) fails the next
        // CreateSyntheticPointerDevice in quick succession — which is exactly
        // why background double_click on Chromium errored. See #1984.
        let mut result: Result<()> = Ok(());
        let n = count.max(1);
        for i in 0..n {
            let r1 = InjectSyntheticPointerInput(dev, &[down]);
            sleep(Duration::from_millis(25));
            let r2 = InjectSyntheticPointerInput(dev, &[up]);
            if let Err(e) = r1.and(r2) {
                result =
                    Err(StrokeInterrupted(format!("InjectSyntheticPointerInput(pen): {e}")).into());
                break;
            }
            if i + 1 < n {
                sleep(Duration::from_millis(70));
            }
        }
        DestroySyntheticPointerDevice(dev);
        result?;
    }
    Ok(())
}

/// Inject a click at **screen** coordinates `(sx, sy)`, routed by the system to
/// whatever window is under that point — without a foreground swap and without
/// moving the user's cursor. The target is cloaked for the duration so any
/// click-activation raise stays invisible, then the user's foreground is
/// restored.
///
/// - `left`  → synthetic-touch primary tap (avoids Shell Handwriting; promoted
///   to a left click for non-pointer-aware apps, and accepted directly by
///   Chromium/WPF/UWP).
/// - `right` → synthetic-pen tap with the barrel button held (secondary click).
/// - `middle`→ unsupported (no clean pointer mapping); returns `Err` so the
///   caller can fall back to its existing routing / structured error.
///
/// Both device types use `CreateSyntheticPointerDevice`/`InjectSyntheticPointerInput`.
/// This is not the legacy `InjectTouchInput` API, which proved unreliable for
/// left-clicks on Chromium content; synthetic pointer-device input lands reliably
/// and routes by coordinate with no foreground dependency.
pub fn inject_click_screen(
    target: u64,
    sx: i32,
    sy: i32,
    count: usize,
    button: &str,
) -> Result<InjectClickOutcome> {
    if target == 0 {
        bail!("inject_click_screen: null target window");
    }
    let target_h = HWND(target as *mut _);
    unsafe {
        if !IsWindow(Some(target_h)).as_bool() {
            bail!("inject_click_screen: invalid or stale target HWND");
        }
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target) {
        // Higher-integrity target: injection into its queue is blocked too.
        bail!(msg);
    }

    let barrel = match button {
        "left" => false,
        "right" => true,
        other => bail!("background injection supports left/right buttons only (got {other:?})"),
    };

    // macOS-aligned contract: a `background` actuation NEVER fronts or raises
    // (mirrors macOS CGEvent-to-pid, which never touches z-order/focus). Synthetic
    // pen/touch is coordinate-routed to the TOP-MOST VISIBLE window at the point,
    // so if the target is occluded there we'd silently click the occluder. We do
    // NOT raise to win the hit-test (that's the foreground rung's job, which the
    // agent opts into). Instead bail — the caller surfaces `background_unavailable`
    // and the agent escalates to `delivery_mode:"foreground"`.
    if unsafe { !target_visible_after_shell_handwriting_settle(target_h, sx, sy) } {
        let occluder = unsafe { occluder_description_at_point(target_h, sx, sy) };
        bail!(
            "background coordinate injection cannot reach this target at ({sx},{sy}) \
             — it is occluded by another window ({occluder}; raising it would break the \
             no-foreground contract). Escalate to delivery_mode:\"foreground\"."
        );
    }
    // Remember who the user had in front so we can re-assert it below.
    let prev_fg = unsafe { GetForegroundWindow() };
    // Synthetic pen input is absolute-pointer evidence: Windows can move the
    // physical cursor to the contact even though no mouse input was injected.
    // Capture ownership evidence before the stroke so only movement still
    // attributable to this call is restored afterward.
    let mut prev_cursor = POINT::default();
    let prev_cursor_valid = unsafe { GetCursorPos(&mut prev_cursor) }.is_ok();
    // Make the target non-activatable for the click so click-activation can't
    // steal foreground. Keep the guard alive through the asynchronous input-
    // processing settle below; dropping it immediately after injection re-opens
    // the activation race for legacy pen→mouse promotion.
    let _noact = NoActivateGuard::arm(target_h);
    // One synthetic device does all `count` taps (single/double/triple click).
    // Primary taps use touch so they do not activate Shell Handwriting; barrel
    // taps have no touch equivalent and remain on the pen path. The persistent
    // touch digitizer is shared with the drag actuator and serialized by its mutex.
    let result = if barrel {
        pen_taps(sx, sy, barrel, count)
    } else {
        touch_taps(sx, sy, count)
    };
    unsafe {
        settle_background_foreground(prev_fg, target_h);
    }
    let input_reached_stream = result.is_ok()
        || result
            .as_ref()
            .err()
            .is_some_and(|error| error.is::<StrokeInterrupted>());
    let restore_outcome = input_reached_stream.then(|| {
        if prev_cursor_valid {
            crate::input::mouse::restore_cursor_if_still_at_injected_point(prev_cursor, sx, sy)
        } else {
            crate::input::mouse::CursorRestoreOutcome::PositionUnavailable
        }
    });
    let cursor_restore_uncertainty = crate::input::mouse::cursor_restore_uncertainty(
        &restore_outcome,
        sx,
        sy,
    );
    result.map(|_| InjectClickOutcome {
        cursor_restore_uncertainty,
    })
}

/// True when `target`'s top-level root is the window actually visible at screen
/// point `(sx, sy)` — i.e. coordinate-routed pen/touch there would land on it
/// rather than an occluder. Used to enforce the macOS-aligned rule that a
/// `background` actuation never raises: when this is false the injection bails
/// and the tool returns `background_unavailable` (escalate to foreground).
/// The foreground SendInput drag uses the same check before its button-down.
pub(crate) unsafe fn target_visible_at_point(target: HWND, sx: i32, sy: i32) -> bool {
    let top = WindowFromPoint(POINT { x: sx, y: sy });
    if top.0.is_null() {
        return false;
    }
    let top_root = GetAncestor(top, GA_ROOT);
    let target_root = GetAncestor(target, GA_ROOT);
    !top_root.0.is_null() && top_root == target_root
}

fn is_shell_handwriting_canvas_class(class_name: &str) -> bool {
    class_name.starts_with("ShellHandwritingCanvas")
}

unsafe fn shell_handwriting_canvas_hit_at_point(sx: i32, sy: i32) -> bool {
    let top = WindowFromPoint(POINT { x: sx, y: sy });
    if top.0.is_null() {
        return false;
    }
    let top_root = GetAncestor(top, GA_ROOT);
    let root = if top_root.0.is_null() { top } else { top_root };
    let mut class_buf = [0u16; 128];
    let class_len = GetClassNameW(root, &mut class_buf).max(0) as usize;
    let class = String::from_utf16_lossy(&class_buf[..class_len]);
    is_shell_handwriting_canvas_class(&class)
}

/// Visibility check for coordinate-routed injection. Windows Shell Handwriting
/// can briefly promote its fullscreen canvas after pen input while it decides
/// whether a stroke is handwriting; while that canvas is hit-test active it
/// consumes pen input instead of forwarding it. Because that state is normally
/// transient, wait for it to settle before treating the target as occluded. A
/// persistent canvas or any other occluder still refuses honestly.
unsafe fn target_visible_after_shell_handwriting_settle(target: HWND, sx: i32, sy: i32) -> bool {
    if target_visible_at_point(target, sx, sy) {
        return true;
    }
    if !shell_handwriting_canvas_hit_at_point(sx, sy) {
        return false;
    }
    // Measured Windows 11 Shell Handwriting activation is about 1.3–1.5 s.
    // Use a bounded grace window above that; a genuinely active handwriting
    // session remains an occlusion/refusal rather than being interrupted.
    for _ in 0..22 {
        sleep(Duration::from_millis(100));
        if target_visible_at_point(target, sx, sy) {
            return true;
        }
        if !shell_handwriting_canvas_hit_at_point(sx, sy) {
            return false;
        }
    }
    false
}

fn compact_window_title(raw: &str) -> String {
    let compact = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_CHARS: usize = 80;
    if compact.chars().count() <= MAX_CHARS {
        compact
    } else {
        let mut out = compact.chars().take(MAX_CHARS).collect::<String>();
        out.push('…');
        out
    }
}

/// Human/actionable identity of the root window that currently wins the hit
/// test at a refused coordinate. This deliberately stays inside the existing
/// `cause` string: `background_occluded` responses already carry `cause` in
/// structured output, so agents can decide whether to move/close the occluder
/// or explicitly choose foreground delivery without parsing prose heuristically.
pub(crate) unsafe fn occluder_description_at_point(target: HWND, sx: i32, sy: i32) -> String {
    let top = WindowFromPoint(POINT { x: sx, y: sy });
    if top.0.is_null() {
        return "no window is hit-testable at that point".to_owned();
    }
    let top_root = GetAncestor(top, GA_ROOT);
    let target_root = GetAncestor(target, GA_ROOT);
    if !top_root.0.is_null() && top_root == target_root {
        return "hit test now reaches the target; visibility changed during preflight".to_owned();
    }
    let root = if top_root.0.is_null() { top } else { top_root };
    let mut pid = 0u32;
    let _ = GetWindowThreadProcessId(root, Some(&mut pid));
    let mut class_buf = [0u16; 128];
    let class_len = GetClassNameW(root, &mut class_buf).max(0) as usize;
    let class = String::from_utf16_lossy(&class_buf[..class_len]);
    let mut title_buf = [0u16; 256];
    let title_len = GetWindowTextW(root, &mut title_buf).max(0) as usize;
    let title = compact_window_title(&String::from_utf16_lossy(&title_buf[..title_len]));
    format!(
        "occluder hwnd=0x{:x} pid={pid} class='{class}' title='{title}'",
        root.0 as usize
    )
}

/// True when screen point `(x, y)` lies within `hwnd`'s window rectangle.
///
/// Guards **element_index** clicks: an element's cached center can fall outside
/// its own window when the element is scrolled out of a ScrollViewer or pushed
/// off-screen (e.g. a tall form on a small display). Tapping the raw coordinate
/// then lands on whatever is actually there — the taskbar, the desktop, another
/// window — instead of the intended element. The click tool turns a `false`
/// here into a clear error rather than clicking the wrong target. Returns `true`
/// (fail-open) when the rect can't be read, so legitimate clicks are never
/// blocked by a transient query failure.
pub fn point_in_window_bounds(hwnd: u64, x: i32, y: i32) -> bool {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    if hwnd == 0 {
        return true;
    }
    let mut r = RECT::default();
    let ok = unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut r).is_ok() };
    if !ok {
        return true;
    }
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn point_in_rect(x: i32, y: i32, left: i32, top: i32, width: i32, height: i32) -> bool {
    if width <= 0 || height <= 0 {
        return false;
    }
    let (x, y, left, top, width, height) = (
        i64::from(x),
        i64::from(y),
        i64::from(left),
        i64::from(top),
        i64::from(width),
        i64::from(height),
    );
    x >= left && x < left + width && y >= top && y < top + height
}

/// True when `(x, y)` belongs to the live Windows virtual desktop.
///
/// Unlike a fixed negative-coordinate threshold, this admits every layout the
/// OS actually reports. It also rejects the iconic `(-32000, -32000)` region
/// when a transient `IsIconic` query races with UIA/GetWindowRect state.
pub fn point_on_virtual_desktop(x: i32, y: i32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    unsafe {
        point_in_rect(
            x,
            y,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

/// True when `hwnd` is minimized (iconic).
///
/// Authoritative counterpart to [`is_iconic_sentinel_point`]: the capture path
/// already refuses iconic windows outright (see `capture.rs`), and the input
/// path needs the same signal so an element action can fail loudly instead of
/// posting into the off-screen iconic region.
pub fn window_is_iconic(hwnd: u64) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::IsIconic;
    if hwnd == 0 {
        return false;
    }
    unsafe { IsIconic(HWND(hwnd as *mut _)).as_bool() }
}

#[cfg(test)]
mod task_view_desktop_tests {
    use super::*;
    use std::time::Instant;
    use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_BINARY, RegGetValueW};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE,
        PeekMessageW, RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, UnregisterClassW,
        WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::{GUID, w};

    /// How long Explorer gets to act on a style change before we look.
    const SETTLE: Duration = Duration::from_millis(1500);
    /// Roughly how long a posted click burst keeps the guard armed.
    const HOLD: Duration = Duration::from_millis(100);

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// Pump this thread's messages until `done` holds or `timeout` passes.
    fn pump_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            unsafe {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            if done() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(20));
        }
    }

    /// Task View desktop ids as Explorer persists them (16-byte GUIDs).
    fn task_view_desktop_ids() -> Vec<GUID> {
        let mut bytes = vec![0u8; 16 * 64];
        let mut len = bytes.len() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops"),
                w!("VirtualDesktopIDs"),
                RRF_RT_REG_BINARY,
                None,
                Some(bytes.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        if status != ERROR_SUCCESS {
            return Vec::new();
        }
        bytes[..len as usize]
            .chunks_exact(16)
            .map(|b| {
                GUID::from_values(
                    u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                    u16::from_le_bytes([b[4], b[5]]),
                    u16::from_le_bytes([b[6], b[7]]),
                    [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]],
                )
            })
            .collect()
    }

    /// #5711. No public API creates a Task View desktop, so make a second one
    /// first (Win+Ctrl+D, then Win+Ctrl+Left to return):
    /// `cargo test -p platform-windows --lib task_view_desktop -- --ignored`
    #[test]
    #[ignore = "needs an interactive session with a second Task View desktop; shows a window"]
    fn guard_leaves_a_window_on_another_task_view_desktop_where_it_is() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let manager: IVirtualDesktopManager =
                CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL)
                    .expect("virtual desktop manager");
            let desktop_of = |hwnd: HWND| manager.GetWindowDesktopId(hwnd).unwrap_or_default();
            let instance = GetModuleHandleW(None).expect("module handle");
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: w!("CuaNoActivateTaskViewDesktop"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0, "register window class");
            // A plain unowned top-level window has a taskbar button that
            // WS_EX_NOACTIVATE takes away. WS_EX_APPWINDOW would pin it and hide
            // the bug.
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                w!("cua NoActivateGuard Task View desktop test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                320,
                200,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create window");
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let registered = pump_until(Duration::from_secs(3), || {
                desktop_of(hwnd) != GUID::zeroed()
            });
            assert!(
                registered,
                "the shell assigned the window a Task View desktop"
            );
            let current = desktop_of(hwnd);
            let other = task_view_desktop_ids()
                .into_iter()
                .find(|id| *id != current)
                .expect("a second Task View desktop (Win+Ctrl+D, then Win+Ctrl+Left)");

            manager
                .MoveWindowToDesktop(hwnd, &other)
                .expect("move the test's own window to the other desktop");
            assert!(
                pump_until(Duration::from_secs(3), || desktop_of(hwnd) == other),
                "the window reached the other desktop"
            );
            // Explorer reports the new desktop before it finishes the move; a
            // style change in that window doesn't reproduce the bug.
            pump_until(SETTLE, || false);
            // Hold the guard across a pumped interval, as an actuation does, so
            // Explorer observes the style while it is set.
            let guard = NoActivateGuard::arm(hwnd);
            pump_until(HOLD, || false);
            drop(guard);
            pump_until(SETTLE, || false);
            let landed = desktop_of(hwnd);

            // Back on the user's desktop, the guard still applies.
            manager
                .MoveWindowToDesktop(hwnd, &current)
                .expect("move the window back to the user's desktop");
            assert!(
                pump_until(Duration::from_secs(3), || desktop_of(hwnd) == current),
                "the window returned to the user's desktop"
            );
            let guard = NoActivateGuard::arm(hwnd);
            let armed = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_NOACTIVATE.0 as isize;
            drop(guard);

            DestroyWindow(hwnd).expect("destroy window");
            UnregisterClassW(class.lpszClassName, Some(instance.into())).expect("unregister class");
            assert_eq!(landed, other, "the guard took the window off its desktop");
            assert_ne!(armed, 0, "on the user's desktop the guard still applies");
        }
    }
}

/// Restore a cursor displaced by an absolute-pointer drag only while the
/// current position is still owned by that stroke. Synthetic pen/touch input
/// can be promoted asynchronously, so probe a second time after a successful
/// restore; a later user/application move is deliberately left alone.
fn restore_owned_cursor_after_drag(
    prev_cursor: POINT,
    injected_path: &[(i32, i32)],
) -> crate::input::mouse::CursorRestoreOutcome {
    let first = crate::input::mouse::restore_cursor_if_still_on_injected_path(
        prev_cursor,
        injected_path,
    );
    if matches!(
        first,
        crate::input::mouse::CursorRestoreOutcome::Restored
    ) {
        sleep(Duration::from_millis(12));
        let second = crate::input::mouse::restore_cursor_if_still_on_injected_path(
            prev_cursor,
            injected_path,
        );
        if matches!(
            second,
            crate::input::mouse::CursorRestoreOutcome::PositionUnavailable
                | crate::input::mouse::CursorRestoreOutcome::RestoreFailed(_)
        ) {
            return second;
        }
    }
    first
}

/// One polyline pen press-drag-release. The path is complete screen-space
/// input including its start and end; arc-length sampling preserves interior
/// vertices exactly. A single synthetic pen device is created for the whole
/// stroke. The barrel button is held when `barrel` is set (secondary drag).
fn pen_drag_path(
    screen_path: &[(i32, i32)],
    steps: usize,
    barrel: bool,
) -> Result<InjectDragOutcome> {
    if screen_path.len() < 2 {
        bail!("pen drag path requires at least two points");
    }
    let injected_points = screen_path_to_injection_path(screen_path);
    let (sx0, sy0) = injected_points[0];
    let (sx1, sy1) = *injected_points.last().expect("non-empty pen injection path");
    let mut prev_cursor = POINT::default();
    let prev_cursor_valid = unsafe { GetCursorPos(&mut prev_cursor) }.is_ok();
    let cursor_restore_uncertainty;
    unsafe {
        let dev = CreateSyntheticPointerDevice(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT)
            .map_err(|e| anyhow::anyhow!("CreateSyntheticPointerDevice(PEN): {e}"))?;
        let pen_flags = if barrel { PEN_FLAG_BARREL } else { 0 };
        let mk = |flags, x: i32, y: i32| POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 {
                penInfo: POINTER_PEN_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_PEN,
                        pointerId: 0,
                        pointerFlags: flags,
                        sourceDevice: HANDLE::default(),
                        hwndTarget: HWND::default(),
                        ptPixelLocation: POINT { x, y },
                        ..Default::default()
                    },
                    penFlags: pen_flags,
                    penMask: 0,
                    pressure: 512,
                    rotation: 0,
                    tiltX: 0,
                    tiltY: 0,
                },
            },
        };
        // Press at the start.
        let down = mk(
            POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
            sx0,
            sy0,
        );
        let mut res = InjectSyntheticPointerInput(dev, &[down]);
        // Interpolated in-contact moves so frameworks that gate drag-tracking on
        // motion (rather than a single down→up) see a continuous stroke.
        let injection_samples = crate::input::path::sample_polyline(&injected_points, steps);
        let ownership_samples = crate::input::path::sample_polyline(screen_path, steps);
        let mut ownership_path = Vec::with_capacity(ownership_samples.len() + 1);
        ownership_path.push(screen_path[0]);
        ownership_path.extend(ownership_samples.iter().copied());
        for &(x, y) in &injection_samples {
            sleep(Duration::from_millis(8));
            let mv = mk(
                POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                x,
                y,
            );
            res = res.and(InjectSyntheticPointerInput(dev, &[mv]));
        }
        // Release at the end.
        sleep(Duration::from_millis(8));
        let up = mk(POINTER_FLAG_UP, sx1, sy1);
        res = res.and(InjectSyntheticPointerInput(dev, &[up]));
        DestroySyntheticPointerDevice(dev);
        let restore_outcome = if prev_cursor_valid {
            Some(restore_owned_cursor_after_drag(prev_cursor, &ownership_path))
        } else {
            Some(crate::input::mouse::CursorRestoreOutcome::PositionUnavailable)
        };
        cursor_restore_uncertainty = drag_cursor_restore_uncertainty(&restore_outcome);
        if let Err(error) = res {
            let mut message = format!("InjectSyntheticPointerInput(pen drag): {error}");
            if let Some(restore_message) = &cursor_restore_uncertainty {
                message.push_str("; ");
                message.push_str(restore_message);
            }
            return Err(StrokeInterrupted(message).into());
        }
    }
    Ok(InjectDragOutcome {
        cursor_restore_uncertainty,
    })
}

/// A **persistent** synthetic touch digitizer, created once and never
/// destroyed. This is load-bearing: a transient (per-stroke) device is gone
/// before WPF's WISP stylus stack can bind to it, so the OS falls back to
/// legacy touch→mouse promotion — which drags the user's cursor to the
/// contact. A *standing* digitizer is enumerated as a real tablet, so WPF (and
/// other stylus/pointer-aware frameworks) consume the contact as touch/stylus
/// and promote it to mouse INTERNALLY, without the OS moving the system cursor.
static TOUCH_DEV: Mutex<isize> = Mutex::new(0);

/// One or more primary touch taps at a fixed screen point through the
/// persistent synthetic touch digitizer. Unlike pen input, touch does not
/// activate the Shell Handwriting hit-test canvas. The standing device is
/// required for reliable touch/stylus processing; do not destroy it per tap.
fn touch_taps(sx: i32, sy: i32, count: usize) -> Result<()> {
    let (sx, sy) = injection_point(sx, sy);
    let mut dev_guard = TOUCH_DEV.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let dev = if *dev_guard != 0 {
            HSYNTHETICPOINTERDEVICE(*dev_guard as *mut c_void)
        } else {
            let d = CreateSyntheticPointerDevice(PT_TOUCH, 1, POINTER_FEEDBACK_DEFAULT)
                .map_err(|e| anyhow::anyhow!("CreateSyntheticPointerDevice(TOUCH): {e}"))?;
            *dev_guard = d.0 as isize;
            d
        };
        let mk = |flags| POINTER_TYPE_INFO {
            r#type: PT_TOUCH,
            Anonymous: POINTER_TYPE_INFO_0 {
                touchInfo: POINTER_TOUCH_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_TOUCH,
                        pointerId: 0,
                        pointerFlags: flags,
                        sourceDevice: HANDLE::default(),
                        hwndTarget: HWND::default(),
                        ptPixelLocation: POINT { x: sx, y: sy },
                        ..Default::default()
                    },
                    touchFlags: 0,
                    touchMask: 0,
                    rcContact: RECT {
                        left: sx - 2,
                        top: sy - 2,
                        right: sx + 2,
                        bottom: sy + 2,
                    },
                    rcContactRaw: RECT {
                        left: sx - 2,
                        top: sy - 2,
                        right: sx + 2,
                        bottom: sy + 2,
                    },
                    orientation: 0,
                    pressure: 512,
                },
            },
        };
        let mut result: Result<()> = Ok(());
        let n = count.max(1);
        for i in 0..n {
            let down = mk(POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT);
            let r1 = InjectSyntheticPointerInput(dev, &[down]);
            sleep(Duration::from_millis(25));
            let up = mk(POINTER_FLAG_UP);
            let r2 = InjectSyntheticPointerInput(dev, &[up]);
            if let Err(e) = r1.and(r2) {
                result = Err(
                    StrokeInterrupted(format!("InjectSyntheticPointerInput(touch): {e}")).into(),
                );
                break;
            }
            if i + 1 < n {
                sleep(Duration::from_millis(70));
            }
        }
        result?;
    }
    Ok(())
}

/// One polyline **touch** press-drag-release via the persistent [`TOUCH_DEV`].
/// Unlike a pen (an absolute *cursor* device — injecting one drags the user's
/// mouse pointer along), a touch contact from a standing digitizer is consumed
/// as touch/stylus and does NOT move the user's cursor. Serialized on the
/// single shared device (one stroke at a time across all sessions). Straight
/// two-point strokes keep the historical very
/// small sample budget to minimize cursor excursion on promoted-touch targets;
/// polylines get a bounded but larger budget so corners are not erased.
fn touch_drag_path(
    screen_path: &[(i32, i32)],
    steps: usize,
) -> Result<InjectDragOutcome> {
    if screen_path.len() < 2 {
        bail!("touch drag path requires at least two points");
    }
    let injected_points = screen_path_to_injection_path(screen_path);
    let (sx0, sy0) = injected_points[0];
    let (sx1, sy1) = *injected_points
        .last()
        .expect("non-empty touch injection path");
    let mut dev_guard = TOUCH_DEV.lock().unwrap_or_else(|e| e.into_inner());
    let cursor_restore_uncertainty;
    unsafe {
        // A non-pointer-aware window (WPF) makes the OS promote the PRIMARY touch
        // contact to a mouse event, which drags the system cursor to the contact
        // — and the OS gates delivery on the cursor actually reaching it, so the
        // move can't be prevented from a background process (pinning/clipping the
        // cursor just drops the input). What we CAN do is snap the cursor back to
        // exactly where the user left it the instant the stroke ends, so the net
        // displacement is zero and (with a fast, few-step stroke) the excursion
        // is a brief flick rather than a sustained drag. Pointer-aware targets
        // (Chromium) never promote, so the cursor never moves and this restore is
        // a harmless no-op.
        let mut cpos = POINT::default();
        let have_cpos = GetCursorPos(&mut cpos).is_ok();
        let dev = if *dev_guard != 0 {
            HSYNTHETICPOINTERDEVICE(*dev_guard as *mut c_void)
        } else {
            let d = CreateSyntheticPointerDevice(PT_TOUCH, 1, POINTER_FEEDBACK_DEFAULT)
                .map_err(|e| anyhow::anyhow!("CreateSyntheticPointerDevice(TOUCH): {e}"))?;
            *dev_guard = d.0 as isize;
            d
        };
        let mk = |flags, x: i32, y: i32| POINTER_TYPE_INFO {
            r#type: PT_TOUCH,
            Anonymous: POINTER_TYPE_INFO_0 {
                touchInfo: POINTER_TOUCH_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_TOUCH,
                        pointerId: 0,
                        pointerFlags: flags,
                        sourceDevice: HANDLE::default(),
                        hwndTarget: HWND::default(),
                        ptPixelLocation: POINT { x, y },
                        ..Default::default()
                    },
                    touchFlags: 0,
                    touchMask: 0,
                    rcContact: RECT {
                        left: x - 2,
                        top: y - 2,
                        right: x + 2,
                        bottom: y + 2,
                    },
                    rcContactRaw: RECT {
                        left: x - 2,
                        top: y - 2,
                        right: x + 2,
                        bottom: y + 2,
                    },
                    orientation: 0,
                    pressure: 512,
                },
            },
        };
        // Fast stroke: line-tool canvases only need down→up (the segment is the
        // straight line between them), so a few in-contact frames with a tiny
        // dwell is plenty — and the shorter the stroke, the briefer the cursor
        // excursion before we snap it back.
        let down = mk(
            POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
            sx0,
            sy0,
        );
        let mut res = InjectSyntheticPointerInput(dev, &[down]);
        let effective_steps = if screen_path.len() > 2 {
            steps.clamp(1, 12)
        } else {
            steps.clamp(1, 3)
        };
        let injection_samples =
            crate::input::path::sample_polyline(&injected_points, effective_steps);
        let ownership_samples = crate::input::path::sample_polyline(screen_path, effective_steps);
        let mut ownership_path = Vec::with_capacity(ownership_samples.len() + 1);
        ownership_path.push(screen_path[0]);
        ownership_path.extend(ownership_samples.iter().copied());
        for &(x, y) in &injection_samples {
            sleep(Duration::from_millis(2));
            let mv = mk(
                POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                x,
                y,
            );
            res = res.and(InjectSyntheticPointerInput(dev, &[mv]));
        }
        sleep(Duration::from_millis(2));
        let up = mk(POINTER_FLAG_UP, sx1, sy1);
        res = res.and(InjectSyntheticPointerInput(dev, &[up]));
        // Restore only cursor movement still owned by this stroke. The OS can
        // process promoted mouse messages slightly after injection, so a first
        // restore can be overrun by that late move; probe once more after a
        // restored stroke. A later user/application move is deliberately left
        // alone. Pointer-aware targets (Chromium) never move the cursor, making
        // this a no-op.
        let restore_outcome = if have_cpos {
            Some(restore_owned_cursor_after_drag(cpos, &ownership_path))
        } else {
            Some(crate::input::mouse::CursorRestoreOutcome::PositionUnavailable)
        };
        cursor_restore_uncertainty = drag_cursor_restore_uncertainty(&restore_outcome);
        // device intentionally NOT destroyed — see TOUCH_DEV.
        if let Err(error) = res {
            let mut message = format!("InjectSyntheticPointerInput(touch drag): {error}");
            if let Some(restore_message) = &cursor_restore_uncertainty {
                message.push_str("; ");
                message.push_str(restore_message);
            }
            return Err(StrokeInterrupted(message).into());
        }
    }
    Ok(InjectDragOutcome {
        cursor_restore_uncertainty,
    })
}

/// Inject a press-drag-release at **screen** coordinates, routed by the system
/// to whatever window is under the path — without a foreground swap. Promoted
/// input can briefly move the user's cursor, but driver-owned movement is
/// restored afterward and restoration uncertainty is returned. This is the
/// background fallback for canvases whose content (Chromium/WPF/GTK) silently
/// drops a PostMessage drag: synthetic pen/touch input arrives through the
/// system input queue and is accepted directly or promoted to mouse for legacy
/// Win32. `left` → primary
/// stroke, `right` → barrel-held secondary stroke; the target is held
/// non-activatable + cloaked so any transient raise stays invisible.
pub fn inject_drag_screen(
    target: u64,
    sx0: i32,
    sy0: i32,
    sx1: i32,
    sy1: i32,
    steps: usize,
    button: &str,
) -> Result<InjectDragOutcome> {
    inject_drag_path_screen(target, &[(sx0, sy0), (sx1, sy1)], steps, button)
}

/// Polyline variant of [`inject_drag_screen`]. The complete screen-space path
/// includes its start and end points.
pub fn inject_drag_path_screen(
    target: u64,
    screen_path: &[(i32, i32)],
    steps: usize,
    button: &str,
) -> Result<InjectDragOutcome> {
    if screen_path.len() < 2 {
        bail!("inject drag path requires at least two points");
    }
    let (sx0, sy0) = screen_path[0];
    if target == 0 {
        bail!("inject_drag_screen: null target window");
    }
    let target_h = HWND(target as *mut _);
    unsafe {
        if !IsWindow(Some(target_h)).as_bool() {
            bail!("inject_drag_screen: invalid or stale target HWND");
        }
    }
    if let Some(msg) = crate::input::post_message_blocked_by_uipi(target) {
        bail!(msg);
    }
    let barrel = match button {
        "left" => false,
        "right" => true,
        other => bail!("background injection supports left/right buttons only (got {other:?})"),
    };
    // macOS-aligned contract: a `background` drag NEVER fronts/raises. WPF's
    // Wisp stylus stack only PROCESSES injected input while the window is the
    // ACTIVE foreground (verified by RE) — and background is not allowed to
    // force that — so a WPF drag is simply undeliverable in background. Bail so
    // the tool returns background_unavailable (escalate to foreground).
    if crate::input::delivery::is_wpf_target_window(target) {
        bail!(
            "background drag is not deliverable to a WPF target — its Wisp stylus \
             stack only processes injected input while the window is foreground, \
             which background must not force. Escalate to delivery_mode:\"foreground\"."
        );
    }
    // Coordinate-routed touch/pen lands on the topmost VISIBLE window at the
    // start point. If the target is occluded there, bail rather than raise it.
    if unsafe { !target_visible_after_shell_handwriting_settle(target_h, sx0, sy0) } {
        let occluder = unsafe { occluder_description_at_point(target_h, sx0, sy0) };
        bail!(
            "background drag cannot reach this target at the start point ({sx0},{sy0}) \
             — it is occluded by another window ({occluder}). Escalate to delivery_mode:\"foreground\"."
        );
    }
    let prev_fg = unsafe { GetForegroundWindow() };
    // Left drag → touch contact (coordinate-routed). Right/barrel drag has no
    // touch equivalent, so fall back to a pen (rare).
    let stroke = |()| {
        if barrel {
            pen_drag_path(screen_path, steps, true)
        } else {
            touch_drag_path(screen_path, steps)
        }
    };
    // Chromium/GTK/Tk: pointer-aware or pen-promoted input can process in the
    // background. Keep the no-activate style armed through the asynchronous
    // activation settle, then restore only if this target actually won foreground.
    let _noact = NoActivateGuard::arm(target_h);
    let r = stroke(());
    unsafe {
        settle_background_foreground(prev_fg, target_h);
    }
    r
}

#[cfg(test)]
mod injection_point_tests {
    use super::screen_to_injection_point;

    #[test]
    fn primary_at_origin_is_unchanged() {
        assert_eq!(screen_to_injection_point(1000, 700, 0, 0), (1000, 700));
    }

    #[test]
    fn monitor_left_of_primary_shifts_by_its_width() {
        assert_eq!(screen_to_injection_point(1000, 700, -1760, 0), (2760, 700));
        assert_eq!(screen_to_injection_point(-1000, 700, -1760, 0), (760, 700));
        assert_eq!(screen_to_injection_point(-1760, 0, -1760, 0), (0, 0));
    }

    #[test]
    fn monitor_above_primary_shifts_y() {
        assert_eq!(
            screen_to_injection_point(-5, -10, -1920, -1080),
            (1915, 1070)
        );
    }

    #[test]
    fn extreme_values_saturate() {
        assert_eq!(
            screen_to_injection_point(i32::MAX, 0, -1, 0),
            (i32::MAX, 0)
        );
    }
}

#[cfg(test)]
mod iconic_sentinel_tests {
    use super::*;

    #[test]
    fn shell_handwriting_canvas_class_match_is_prefix_based() {
        assert!(is_shell_handwriting_canvas_class(
            "ShellHandwritingCanvas {18E91349-E229-4995-8049-7437243BBCC3}"
        ));
        assert!(!is_shell_handwriting_canvas_class("ShellHandwriting"));
        assert!(!is_shell_handwriting_canvas_class("Chrome_WidgetWin_1"));
    }

    #[test]
    fn drag_cursor_restore_uncertainty_is_exact_and_path_scoped() {
        use crate::input::mouse::CursorRestoreOutcome;

        let unavailable = drag_cursor_restore_uncertainty(&Some(
            CursorRestoreOutcome::PositionUnavailable,
        ))
        .expect("position failure must be disclosed");
        assert!(unavailable.contains("original cursor position was unavailable"));
        assert!(unavailable.contains("injected drag path"));

        let failed = drag_cursor_restore_uncertainty(&Some(CursorRestoreOutcome::RestoreFailed(
            "access denied".to_string(),
        )))
        .expect("restore failure must be disclosed");
        assert!(failed.contains("access denied"));
        assert!(failed.contains("injected drag path"));

        assert!(drag_cursor_restore_uncertainty(&Some(CursorRestoreOutcome::CursorMoved)).is_none());
        assert!(drag_cursor_restore_uncertainty(&Some(CursorRestoreOutcome::Restored)).is_none());
        assert!(drag_cursor_restore_uncertainty(&None).is_none());
    }

    #[test]
    fn compact_window_title_collapses_whitespace_and_bounds_length() {
        assert_eq!(compact_window_title("  alpha\n beta\t gamma  "), "alpha beta gamma");
        let long = "x".repeat(120);
        let compact = compact_window_title(&long);
        assert_eq!(compact.chars().count(), 81);
        assert!(compact.ends_with('…'));
    }

    /// The exact rect Win32 hands back for a minimized window, as documented on
    /// the capture-path guard in `capture.rs`.
    const ICONIC_RECT: (i32, i32, i32, i32) = (-32000, -32000, -31840, -31972);

    #[test]
    fn virtual_desktop_membership_has_no_magic_negative_ceiling() {
        assert!(point_in_rect(-31920, 50, -40000, 0, 50000, 2000));
    }

    #[test]
    fn iconic_center_is_outside_an_ordinary_virtual_desktop() {
        let (left, top, right, bottom) = ICONIC_RECT;
        let (cx, cy) = ((left + right) / 2, (top + bottom) / 2);
        assert!(!point_in_rect(cx, cy, -2560, -1080, 6400, 3240));
    }

    #[test]
    fn iconic_value_on_either_axis_is_outside_the_desktop() {
        assert!(!point_in_rect(640, -32000, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(-32000, 480, -2560, -1080, 6400, 3240));
    }

    #[test]
    fn real_negative_origin_monitor_points_remain_valid() {
        for (x, y) in [
            (-1920, 0),
            (-1795, 383),
            (-2560, 0),
            (0, -1080),
            (-1920, -1080),
            (0, 0),
            (1920, 1080),
        ] {
            assert!(point_in_rect(x, y, -2560, -1080, 6400, 3240));
        }
    }

    #[test]
    fn virtual_desktop_edges_and_invalid_extents_fail_closed() {
        assert!(point_in_rect(-1795, 383, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(-2561, 383, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(3840, 0, -2560, -1080, 6400, 3240));
        assert!(!point_in_rect(0, 0, 0, 0, 0, 1080));
        assert!(!point_in_rect(0, 0, 0, 0, 1920, -1));
    }
}

// (Removed inject_key_cloaked / inject_text_cloaked.) The macOS-aligned
// contract forbids a `background` actuation from grabbing focus — even a
// *cloaked* (hidden) one. Keyboard/text that the target's input stack would
// drop in the background (VCL/classic-Win32 accelerators, Chromium key-combos,
// WPF/terminal text) is now reported as `background_unavailable`; the agent
// escalates to `delivery_mode:"foreground"`, which uses the explicit
// SetForegroundWindow path (send_key_synthesized / send_text_synthesized).
