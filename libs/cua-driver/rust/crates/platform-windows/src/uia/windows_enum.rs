// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Bounded UI Automation calls: the process-wide single-flight gate, the
//! desktop health probe, point/accelerator invocation and the pointer-shape
//! hit-test. Window listing does not use UIA (see `crate::win32::windows`).

// We pattern-match against `UIA_*ControlTypeId` constants from the `windows`
// crate, which use mixed case we can't rename. The lint's suggested rewrite
// (UIA_BUTTON_CONTROL_TYPE_ID) would silently shadow the external constant
// with a fresh local binding and break the match. Mirrors overlay.rs:12.
#![allow(non_upper_case_globals)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::Duration;

use cua_driver_core::single_flight::{SingleFlight, SingleFlightPermit};

use anyhow::Context;
use windows::core::Interface;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VT_BSTR;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, ExpandCollapseState_Collapsed, IUIAutomation, IUIAutomationElement,
    IUIAutomationElementArray, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationScrollPattern, IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
    TreeScope_Children, TreeScope_Subtree, UIA_AcceleratorKeyPropertyId,
    UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId, UIA_CheckBoxControlTypeId,
    UIA_DocumentControlTypeId, UIA_HyperlinkControlTypeId, UIA_InvokePatternId,
    UIA_ListItemControlTypeId, UIA_MenuItemControlTypeId, UIA_RadioButtonControlTypeId,
    UIA_ScrollPatternId, UIA_SelectionItemPatternId, UIA_SplitButtonControlTypeId,
    UIA_TabItemControlTypeId, UIA_TogglePatternId, UIA_TreeItemControlTypeId, UIA_CONTROLTYPE_ID,
    UIA_PROPERTY_ID,
};

/// HRESULT for "COM already initialized in another mode on this thread."
/// Returned by `CoInitializeEx` when something else (a previous call in the
/// same task, or a library on the same OS thread) picked a different
/// apartment. Safe to ignore — COM is up either way.
const RPC_E_CHANGED_MODE: i32 = -2147417850; // 0x80010106
/// Subtree scans: keep the pre-existing interactive operation budget.
const SUBTREE_OP_TIMEOUT: Duration = Duration::from_secs(4);
/// Health probes can tolerate the same budget without delaying window listing.
const HEALTH_PROBE_TIMEOUT: Duration = SUBTREE_OP_TIMEOUT;

pub(crate) enum UiaDeadlineError {
    Timeout,
    Busy,
    Unavailable,
}

/// Process-wide gate for blocking UIA calls.
///
/// Windows offers no safe way to cancel a COM provider call in another thread.
/// The gate therefore remains owned by a timed-out worker until that worker
/// actually returns. Retries fail fast instead of stranding more threads, then
/// resume as soon as the provider call returns (no cooldown).
fn uia_single_flight() -> &'static Arc<SingleFlight> {
    static GATE: OnceLock<Arc<SingleFlight>> = OnceLock::new();
    GATE.get_or_init(|| Arc::new(SingleFlight::new(Duration::ZERO)))
}

/// Run `f` on a dedicated thread under `gate`. `f` receives the flag that is
/// set when the caller's deadline fires, so it can skip side effects the
/// caller will no longer observe.
fn run_uia_single_flight<T, F>(
    gate: &Arc<SingleFlight>,
    stage: &'static str,
    timeout: Duration,
    fallback: &'static str,
    f: F,
) -> Result<T, UiaDeadlineError>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
{
    let Some(permit) = gate.try_acquire() else {
        tracing::debug!(
            target: "uia_windows_enum",
            "UIA {stage} skipped while another provider call is in flight"
        );
        return Err(UiaDeadlineError::Busy);
    };
    run_uia_admitted(permit, stage, timeout, fallback, f)
}

/// Run `f` on a dedicated thread that holds `permit` until `f` returns.
fn run_uia_admitted<T, F>(
    permit: SingleFlightPermit,
    stage: &'static str,
    timeout: Duration,
    fallback: &'static str,
    f: F,
) -> Result<T, UiaDeadlineError>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let deadline = permit.deadline();
    let worker_cancelled = permit.timeout_flag();
    let spawn = thread::Builder::new()
        .name(format!("cua-uia-{stage}"))
        .spawn(crate::dpi::owned_thread(move || {
            let result = f(worker_cancelled);
            drop(permit);
            let _ = tx.send(result);
        }));

    if let Err(e) = spawn {
        // The unspawned closure, and with it the permit, is already dropped,
        // which reopened the gate.
        tracing::warn!(target: "uia_windows_enum", "failed to spawn UIA {stage} thread: {e}");
        return Err(UiaDeadlineError::Unavailable);
    }

    match rx.recv_timeout(timeout) {
        Ok(result) => Ok(result),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            deadline.expire();
            tracing::warn!(
                target: "uia_windows_enum",
                "UIA {stage} exceeded {}ms; falling back to {fallback}; no other UIA worker will start until this provider call returns",
                timeout.as_millis()
            );
            Err(UiaDeadlineError::Timeout)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            tracing::warn!(target: "uia_windows_enum", "UIA {stage} thread exited without a result");
            Err(UiaDeadlineError::Unavailable)
        }
    }
}

fn run_uia_with_deadline<T, F>(
    stage: &'static str,
    timeout: Duration,
    fallback: &'static str,
    f: F,
) -> Result<T, UiaDeadlineError>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    run_uia_with_deadline_cancelable(stage, timeout, fallback, |_| f())
}

fn run_uia_with_deadline_cancelable<T, F>(
    stage: &'static str,
    timeout: Duration,
    fallback: &'static str,
    f: F,
) -> Result<T, UiaDeadlineError>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
{
    run_uia_single_flight(uia_single_flight(), stage, timeout, fallback, f)
}

/// Run a focused-document probe for `target`. The error carries whether the
/// probe it concerns is for `target`: always for a timeout, and for `Busy`
/// only when the probe still holding the gate was admitted for that window.
pub(crate) fn run_focused_document_uia<T, F>(
    target: u64,
    f: F,
) -> Result<T, (UiaDeadlineError, bool)>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
{
    static GATE: OnceLock<Arc<SingleFlight>> = OnceLock::new();
    // The window of the last admitted probe, written together with its
    // admission, so it names the probe that holds the gate.
    static ADMITTED_TARGET: Mutex<u64> = Mutex::new(0);
    const FOCUSED_DOCUMENT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
    let permit = {
        let mut admitted = ADMITTED_TARGET
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(permit) = GATE
            .get_or_init(|| Arc::new(SingleFlight::new(Duration::ZERO)))
            .try_acquire()
        else {
            tracing::debug!(
                target: "uia_windows_enum",
                "UIA focused document typing skipped while another provider call is in flight"
            );
            return Err((UiaDeadlineError::Busy, *admitted == target));
        };
        *admitted = target;
        permit
    };
    run_uia_admitted(
        permit,
        "focused document typing",
        FOCUSED_DOCUMENT_PROBE_TIMEOUT,
        "an error without typing if no write started; otherwise an unknown-effect result without retry",
        f,
    )
    .map_err(|error| (error, true))
}

struct ComInit {
    needs_uninit: bool,
}

impl ComInit {
    fn new() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() && hr.0 != RPC_E_CHANGED_MODE {
            tracing::debug!(target: "uia_windows_enum", "CoInitializeEx returned {hr:?}");
        }
        Self {
            needs_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComInit {
    fn drop(&mut self) {
        if self.needs_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Build an IUIAutomation instance after COM is initialized.
fn get_uia() -> Option<IUIAutomation> {
    match unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) } {
        Ok(a) => Some(a),
        Err(e) => {
            tracing::warn!(target: "uia_windows_enum", "CoCreateInstance(CUIAutomation) failed: {e}");
            None
        }
    }
}

/// Exercise the real desktop enumeration call shape for `cua-driver doctor`
/// without allowing health checks to bypass the process-wide single-flight
/// bound used by window and interaction tools.
pub(crate) fn probe_desktop_availability() -> Result<(), String> {
    match run_uia_with_deadline(
        "health probe",
        HEALTH_PROBE_TIMEOUT,
        "Win32-only window tools",
        probe_desktop_availability_unbounded,
    ) {
        Ok(result) => result,
        Err(UiaDeadlineError::Timeout) => Err(format!(
            "UI Automation desktop enumeration exceeded {}ms; a UIA provider may be hung. Window tools will fall back to Win32-only enumeration until it recovers.",
            HEALTH_PROBE_TIMEOUT.as_millis()
        )),
        Err(UiaDeadlineError::Busy) => Err(
            "UI Automation is busy with an earlier timed-out provider call; window tools are temporarily using Win32-only enumeration."
                .to_owned(),
        ),
        Err(UiaDeadlineError::Unavailable) => {
            Err("UI Automation health worker is unavailable".to_owned())
        }
    }
}

fn probe_desktop_availability_unbounded() -> Result<(), String> {
    // Declared first so UIA interfaces are released before COM is uninitialized.
    let _com = ComInit::new();
    let automation =
        get_uia().ok_or_else(|| "CoCreateInstance(CUIAutomation) failed".to_owned())?;
    unsafe {
        let root = automation
            .GetRootElement()
            .map_err(|e| format!("GetRootElement: {e}"))?;
        let condition = automation
            .CreateTrueCondition()
            .map_err(|e| format!("CreateTrueCondition: {e}"))?;
        let _children = root
            .FindAll(TreeScope_Children, &condition)
            .map_err(|e| format!("FindAll(TreeScope_Children): {e}"))?;
    }
    Ok(())
}

/// Hit-test screen point `(sx, sy)` against the UIA subtree rooted at
/// `hwnd` and fire `Invoke` on the deepest descendant whose bounding
/// rect contains the point AND which supports `InvokePattern`. Returns
/// `true` iff such an element was found and `Invoke()` succeeded.
///
/// Why a windowed walk and not desktop-wide `ElementFromPoint`:
///
/// 1. Z-order — if the desktop's topmost element at `(sx, sy)` is some
///    other window (a terminal, a chrome window covering the target),
///    `ElementFromPoint` returns *that* element, not anything inside
///    `hwnd`. The (x, y) caller already knows the intended HWND; we
///    should trust it.
///
/// 2. UWP / packaged-app hosting — `ApplicationFrameHost.exe` is the
///    outer host process; the actual UWP content lives in a separate
///    process (e.g. `CalculatorApp.exe`). `ElementFromPoint` has been
///    observed returning the frame's outer Pane (no `InvokePattern`)
///    instead of descending into the cross-process child. Rooting the
///    search at the frame's UIA element and walking with
///    `TreeScope_Subtree` does cross that boundary.
///
/// 3. Vision-mode contract — the agent screenshotted a specific window
///    and is addressing pixels of that window. We respect that
///    intent: the click goes to that window's tree, period.
///
/// Used by the click tool's `(x, y)` path as the **no-focus-steal**
/// route for UWP / WebView2 / packaged-app targets, where
/// `PostMessage(WM_LBUTTONDOWN)` silently no-ops because UWP routes
/// input through `Windows.UI.Input` rather than the HWND message
/// queue. Callers fall back to PostMessage only after a completed miss
/// (e.g. plain Win32 native controls with no UIA InvokePattern at
/// the hit point, or apps with no useful UIA tree at all).
///
/// Implementation: `ElementFromHandle(hwnd)` resolves the root,
/// `FindAll(TreeScope_Subtree, TrueCondition)` enumerates the
/// subtree (including the root, so single-element windows are still
/// hit-testable), and we pick the smallest-area element whose
/// `CurrentBoundingRectangle` contains the point AND which exposes
/// `InvokePattern`. Smallest-area approximates "deepest" without
/// having to track tree depth explicitly.
/// Returns `true` when the element's control type has a *coord-independent*
/// primary action — i.e. a UIA `Invoke()` on it does something semantically
/// equivalent to "click the element" regardless of where inside its bounding
/// rectangle the click was requested.
///
/// Used by the `x, y` click path to decide whether to take the UIA Invoke
/// route or fall through to PostMessage with the literal coords. The split
/// matters for canvases, panes, and custom-drawn surfaces where Invoke would
/// fire `mousedown` at the element centre — losing the caller's pixel
/// precision (see #1621).
fn is_coord_independent_action(elem: &IUIAutomationElement) -> windows::core::Result<bool> {
    let ct: UIA_CONTROLTYPE_ID = unsafe { elem.CurrentControlType() }?;
    Ok(matches!(
        ct,
        UIA_ButtonControlTypeId
            | UIA_MenuItemControlTypeId
            | UIA_HyperlinkControlTypeId
            | UIA_TabItemControlTypeId
            | UIA_ListItemControlTypeId
            | UIA_CheckBoxControlTypeId
            | UIA_RadioButtonControlTypeId
            | UIA_SplitButtonControlTypeId
            | UIA_TreeItemControlTypeId
    ))
}

fn point_pattern_available<T>(
    result: windows::core::Result<T>,
) -> Result<bool, PointInvokeOutcome> {
    match result {
        Ok(_) => Ok(true),
        // GetCurrentPattern returns a null interface for an unsupported pattern;
        // windows-rs 0.58 represents that successful null result as Error::empty().
        Err(error)
            if error.code().is_ok()
                || error.code() == windows::Win32::Foundation::E_NOINTERFACE
                || error.code().0 as u32
                    == windows::Win32::UI::Accessibility::UIA_E_NOTSUPPORTED =>
        {
            Ok(false)
        }
        Err(_) => Err(PointInvokeOutcome::Unavailable),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointInvokeOutcome {
    Invoked,
    Miss,
    Busy,
    Timeout,
    Unavailable,
}

impl PointInvokeOutcome {
    fn from_worker(result: Result<Self, UiaDeadlineError>) -> Self {
        match result {
            Ok(outcome) => outcome,
            Err(UiaDeadlineError::Busy) => Self::Busy,
            Err(UiaDeadlineError::Timeout) => Self::Timeout,
            Err(UiaDeadlineError::Unavailable) => Self::Unavailable,
        }
    }
}

/// The bounded result of automatically scrolling a window's primary UIA
/// scroll surface. `Miss` and `ScanUnavailable` are pre-input outcomes: callers
/// may use their legacy message transport. `ActivationUnavailable` and
/// `Timeout` are effect-ambiguous after a scroll provider was selected, so
/// callers must not replay through another transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowScrollOutcome {
    Scrolled,
    Miss,
    ScanUnavailable,
    ActivationUnavailable,
    Busy,
    Timeout,
}

impl WindowScrollOutcome {
    fn from_worker(result: Result<Self, UiaDeadlineError>) -> Self {
        match result {
            Ok(outcome) => outcome,
            Err(UiaDeadlineError::Busy) => Self::Busy,
            Err(UiaDeadlineError::Timeout) => Self::Timeout,
            // The worker failed before its scan could start, so no input was
            // attempted and the caller may use its non-UIA transport.
            Err(UiaDeadlineError::Unavailable) => Self::ScanUnavailable,
        }
    }
}

fn clipped_rect_area(rect: RECT, clip: RECT) -> i64 {
    let left = rect.left.max(clip.left) as i64;
    let top = rect.top.max(clip.top) as i64;
    let right = rect.right.min(clip.right) as i64;
    let bottom = rect.bottom.min(clip.bottom) as i64;
    let width = (right - left).max(0);
    let height = (bottom - top).max(0);
    width.saturating_mul(height)
}

/// Rank an automatic window-scroll candidate. A surface that says it can
/// scroll in the requested direction must outrank even a much larger piece of
/// chrome that cannot: Notepad's tab ListView is wider than its ScrollViewer
/// but immediately rejects vertical Scroll calls. Among viable surfaces,
/// document content is preferred over wrappers and scrollbars; area remains
/// the final tie-breaker. Availability is a ranking signal, not a hard filter,
/// because some document providers report stale directional state while still
/// accepting Scroll when explicitly targeted.
fn scroll_candidate_score(area: i64, is_document: bool, direction_matches: bool) -> i64 {
    const DIRECTIONAL_BONUS: i64 = i64::MAX / 4;
    const DOCUMENT_BONUS: i64 = i64::MAX / 8;
    area.saturating_add(if direction_matches {
        DIRECTIONAL_BONUS
    } else {
        0
    })
    .saturating_add(if is_document { DOCUMENT_BONUS } else { 0 })
}

/// Scroll the largest directionally-scrollable UIA element in `hwnd`'s
/// subtree. This is the window-scoped counterpart of passing a scrollable
/// element token: modern XAML/UWP documents ignore posted WM_*SCROLL messages,
/// while their document/ScrollViewer automation peers expose a working
/// ScrollPattern. Largest visible area approximates the window's primary
/// content surface and avoids small auxiliary scrollers such as tab strips.
pub(crate) fn try_scroll_window_ui(
    hwnd: isize,
    direction: &str,
    amount: u32,
    by: &str,
) -> WindowScrollOutcome {
    let direction = direction.to_owned();
    let by = by.to_owned();
    WindowScrollOutcome::from_worker(run_uia_with_deadline_cancelable(
        "window scroll surface",
        SUBTREE_OP_TIMEOUT,
        "an unknown-effect error without another input attempt",
        move |cancelled| try_scroll_window_ui_unbounded(hwnd, &direction, amount, &by, &cancelled),
    ))
}

fn try_scroll_window_ui_unbounded(
    hwnd: isize,
    direction: &str,
    amount: u32,
    by: &str,
    cancelled: &AtomicBool,
) -> WindowScrollOutcome {
    use WindowScrollOutcome::{ActivationUnavailable, Miss, ScanUnavailable, Scrolled, Timeout};

    // Keep this first so COM interfaces drop before CoUninitialize.
    let _com = ComInit::new();
    if hwnd == 0 {
        return ScanUnavailable;
    }
    let uia = match get_uia() {
        Some(u) => u,
        None => return ScanUnavailable,
    };
    unsafe {
        let root = match uia.ElementFromHandle(HWND(hwnd as *mut _)) {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!(target: "scroll", "ElementFromHandle(0x{hwnd:x}) failed: {e}");
                return ScanUnavailable;
            }
        };
        let cond = match uia.CreateTrueCondition() {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(target: "scroll", "CreateTrueCondition failed: {e}");
                return ScanUnavailable;
            }
        };
        let arr = match root.FindAll(TreeScope_Subtree, &cond) {
            Ok(a) => a,
            Err(e) => {
                tracing::debug!(target: "scroll", "FindAll(Subtree) on 0x{hwnd:x} failed: {e}");
                return ScanUnavailable;
            }
        };
        let n = match arr.Length() {
            Ok(n) => n,
            Err(_) => return ScanUnavailable,
        };
        let horizontal = matches!(direction, "left" | "right");
        let root_rect = root.CurrentBoundingRectangle().ok();
        // Keep the owning element alive alongside its pattern as a defensive
        // mirror of the proven element-token route. COM pattern interfaces are
        // independently reference-counted, but retaining the owner costs little
        // and removes provider lifetime as a variable in this background scan.
        let mut best: Option<(
            IUIAutomationScrollPattern,
            IUIAutomationElement,
            i64,
            i32,
            String,
            bool,
        )> = None;
        let mut pattern_candidates = 0i32;
        for i in 0..n {
            if cancelled.load(Ordering::Acquire) {
                return Timeout;
            }
            // One wedged or partial provider must not poison the whole window scan.
            // XAML trees commonly contain a few peers whose properties fail even
            // while the document's ScrollPattern is healthy; skip those nodes and
            // keep looking for a usable primary surface.
            let elem = match arr.GetElement(i) {
                Ok(e) => e,
                Err(_) => continue,
            };
            let rect = match elem.CurrentBoundingRectangle() {
                Ok(r) => r,
                Err(_) => continue,
            };
            let width = (rect.right - rect.left).max(0) as i64;
            let height = (rect.bottom - rect.top).max(0) as i64;
            if width == 0 || height == 0 {
                continue;
            }
            let has_scroll =
                match point_pattern_available(elem.GetCurrentPattern(UIA_ScrollPatternId)) {
                    Ok(available) => available,
                    Err(_) => continue,
                };
            if !has_scroll {
                continue;
            }
            // Availability was classified above; this second query keeps the
            // unsupported-pattern handling in one place and yields the typed
            // pattern only for candidates.
            let pattern_object = match elem.GetCurrentPattern(UIA_ScrollPatternId) {
                Ok(pattern) => pattern,
                Err(_) => continue,
            };
            let scroll = match pattern_object.cast::<IUIAutomationScrollPattern>() {
                Ok(pattern) => pattern,
                Err(_) => continue,
            };
            pattern_candidates += 1;
            // Directional availability is a ranking signal rather than a hard
            // filter: some document peers report stale state while accepting
            // Scroll when explicitly targeted. It still must outrank area,
            // because auxiliary lists can be wide yet reject the requested
            // direction outright (Notepad's tab strip does exactly that).
            let direction_matches = if horizontal {
                scroll.CurrentHorizontallyScrollable()
            } else {
                scroll.CurrentVerticallyScrollable()
            }
            .map(|value| value.as_bool())
            .unwrap_or(false);
            let control_type = elem
                .CurrentControlType()
                .map(|control_type| control_type.0)
                .unwrap_or(-1);
            let class_name = elem
                .CurrentClassName()
                .map(|class_name| class_name.to_string())
                .unwrap_or_default();
            // Disabled or genuinely off-screen scrollers cannot be the window's
            // primary surface. Property-read failures are non-fatal: many
            // providers omit these optional properties on otherwise valid nodes.
            let disabled = elem
                .CurrentIsEnabled()
                .map(|value| !value.as_bool())
                .unwrap_or(false);
            let offscreen = elem
                .CurrentIsOffscreen()
                .map(|value| value.as_bool())
                .unwrap_or(false);
            if disabled || offscreen {
                tracing::debug!(
                    target: "scroll",
                    "rejecting scroll candidate {i} in 0x{hwnd:x}: control_type={control_type} class={class_name:?} disabled={disabled} offscreen={offscreen} direction_matches={direction_matches}"
                );
                continue;
            }
            let area = match root_rect {
                Some(container) => clipped_rect_area(rect, container),
                None => width.saturating_mul(height),
            };
            if area <= 0 {
                tracing::debug!(
                    target: "scroll",
                    "rejecting zero-area scroll candidate {i} in 0x{hwnd:x}: control_type={control_type} class={class_name:?} direction_matches={direction_matches}"
                );
                continue;
            }
            let is_document = control_type == UIA_DocumentControlTypeId.0;
            let score = scroll_candidate_score(area, is_document, direction_matches);
            tracing::debug!(
                target: "scroll",
                "scroll candidate {i} in 0x{hwnd:x}: control_type={control_type} class={class_name:?} area={area} direction_matches={direction_matches} document={is_document} score={score}"
            );
            if best
                .as_ref()
                .map_or(true, |(_, _, best_score, _, _, _)| score > *best_score)
            {
                best = Some((
                    scroll,
                    elem,
                    score,
                    control_type,
                    class_name,
                    direction_matches,
                ));
            }
        }
        tracing::debug!(
            target: "scroll",
            "window scroll scan of 0x{hwnd:x}: scanned={n} pattern_candidates={pattern_candidates}"
        );
        let (scroll, _element, _, control_type, class_name, direction_matches) = match best {
            Some(candidate) => candidate,
            None => {
                tracing::debug!(
                    target: "scroll",
                    "no directionally-scrollable descendant of 0x{hwnd:x} (scanned {n} elems)"
                );
                return Miss;
            }
        };
        if cancelled.load(Ordering::Acquire) {
            return Timeout;
        }
        let (horizontal_amount, vertical_amount) =
            match crate::uia::scroll::scroll_amount_pair(direction, by) {
                Ok(amounts) => amounts,
                Err(_) => return ScanUnavailable,
            };
        tracing::debug!(
            target: "scroll",
            "activating selected window scroll candidate in 0x{hwnd:x}: control_type={control_type} class={class_name:?} direction_matches={direction_matches} amount={amount} by={by:?} direction={direction:?}"
        );
        // ScrollPattern is not one of the activation patterns guarded by the
        // foreground-steal bypass. Disabling a XAML host makes RichEdit document
        // providers reject Scroll with 0x80131509, while the unshielded UIA call
        // remains in the background (verified by foreground polling). Keep this
        // path aligned with the proven element-token scroll route.
        for scroll_index in 0..amount.max(1) {
            if cancelled.load(Ordering::Acquire) {
                return Timeout;
            }
            if let Err(error) = scroll.Scroll(horizontal_amount, vertical_amount) {
                tracing::debug!(
                    target: "scroll",
                    "selected window scroll candidate in 0x{hwnd:x} failed at iteration {scroll_index}: {error:?}"
                );
                return ActivationUnavailable;
            }
        }
        Scrolled
    }
}

pub(crate) fn try_invoke_in_window_at_point(hwnd: isize, sx: i32, sy: i32) -> PointInvokeOutcome {
    PointInvokeOutcome::from_worker(run_uia_with_deadline_cancelable(
        "window hit-test invoke",
        SUBTREE_OP_TIMEOUT,
        "an unknown-effect error without another input attempt",
        move |cancelled| try_invoke_in_window_at_point_unbounded(hwnd, sx, sy, &cancelled),
    ))
}

fn try_invoke_in_window_at_point_unbounded(
    hwnd: isize,
    sx: i32,
    sy: i32,
    cancelled: &AtomicBool,
) -> PointInvokeOutcome {
    use PointInvokeOutcome::{Invoked, Miss, Timeout, Unavailable};
    // Keep this first so COM interfaces drop before CoUninitialize.
    let _com = ComInit::new();
    if hwnd == 0 {
        return Unavailable;
    }
    let uia = match get_uia() {
        Some(u) => u,
        None => return Unavailable,
    };
    unsafe {
        let root = match uia.ElementFromHandle(HWND(hwnd as *mut _)) {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!(target: "click", "ElementFromHandle(0x{hwnd:x}) failed: {e}");
                return Unavailable;
            }
        };
        let cond = match uia.CreateTrueCondition() {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(target: "click", "CreateTrueCondition failed: {e}");
                return Unavailable;
            }
        };
        let arr = match root.FindAll(TreeScope_Subtree, &cond) {
            Ok(a) => a,
            Err(e) => {
                tracing::debug!(target: "click", "FindAll(Subtree) on 0x{hwnd:x} failed: {e}");
                return Unavailable;
            }
        };
        let n = match arr.Length() {
            Ok(n) => n,
            Err(_) => return Unavailable,
        };
        let mut best: Option<(IUIAutomationElement, i64)> = None;
        for i in 0..n {
            let elem = match arr.GetElement(i) {
                Ok(e) => e,
                Err(_) => return Unavailable,
            };
            let rect = match elem.CurrentBoundingRectangle() {
                Ok(r) => r,
                Err(_) => return Unavailable,
            };
            if sx < rect.left || sx > rect.right || sy < rect.top || sy > rect.bottom {
                continue;
            }
            // Accept elements that support a coord-independent activation
            // pattern. Qt menu-bar items advertise both Invoke and
            // ExpandCollapse — Invoke does nothing on them, only Expand opens
            // the submenu. (See FreeCAD finding 2026-05-21: clicking File menu
            // via Invoke returned ✅ but the menu never opened.) XAML toolbars
            // commonly expose TogglePattern instead of InvokePattern (Paint's
            // Pencil), while radio buttons and selectable rows expose
            // SelectionItemPattern; missing those made an exact pixel hit fall
            // through to PostMessage, which XAML then ignored.
            let has_invoke =
                match point_pattern_available(elem.GetCurrentPattern(UIA_InvokePatternId)) {
                    Ok(available) => available,
                    Err(outcome) => return outcome,
                };
            let has_expand =
                match point_pattern_available(elem.GetCurrentPattern(
                    windows::Win32::UI::Accessibility::UIA_ExpandCollapsePatternId,
                )) {
                    Ok(available) => available,
                    Err(outcome) => return outcome,
                };
            let has_toggle =
                match point_pattern_available(elem.GetCurrentPattern(UIA_TogglePatternId)) {
                    Ok(available) => available,
                    Err(outcome) => return outcome,
                };
            let has_selection =
                match point_pattern_available(elem.GetCurrentPattern(UIA_SelectionItemPatternId)) {
                    Ok(available) => available,
                    Err(outcome) => return outcome,
                };
            if !has_invoke && !has_expand && !has_toggle && !has_selection {
                continue;
            }
            // For coordinate-addressed clicks, only accept elements whose
            // control type has a *coord-independent* primary action. UIA
            // `Invoke()` fires the element's default action at its centre,
            // ignoring the requested (sx, sy). For container surfaces
            // (Pane, Image, Custom, Document, Group, etc.) that means the
            // caller's pixel precision is silently lost — see #1621, where
            // `click(canvas, x=110, y=677)` reported success but actually
            // fired the canvas's `mousedown` at its centre (152, 77).
            // Buttons / MenuItems / Hyperlinks / TabItems / ListItems /
            // CheckBoxes / RadioButtons / SplitButtons / TreeItems all
            // have a single primary action whose location is the element
            // itself — Invoke is the right path for those. Everything
            // else falls through to PostMessage with the literal coords.
            match is_coord_independent_action(&elem) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => return Unavailable,
            }
            let w = (rect.right - rect.left).max(0) as i64;
            let h = (rect.bottom - rect.top).max(0) as i64;
            let area = w.saturating_mul(h);
            match &best {
                None => best = Some((elem, area)),
                Some((_, prev)) if area < *prev => best = Some((elem, area)),
                _ => {}
            }
        }
        let (winner, _) = match best {
            Some(b) => b,
            None => {
                tracing::debug!(
                    target: "click",
                    "no activation-pattern descendant of 0x{hwnd:x} contains screen ({sx},{sy}) (scanned {n} elems)"
                );
                return Miss;
            }
        };
        if cancelled.load(Ordering::Acquire) {
            tracing::debug!(target: "click", "UIA hit-test invoke cancelled before activation");
            return Timeout;
        }
        // Pattern preference for menu items: when both Invoke AND
        // ExpandCollapse are advertised, the element is almost always a
        // top-level MenuItem whose intended click behaviour is "open the
        // submenu" — Invoke would be a no-op. Prefer ExpandCollapse.Expand
        // in that case. Pure-Invoke leaves (buttons, links, etc.) go
        // through Invoke as before.
        let winner_has_expand = match point_pattern_available(
            winner
                .GetCurrentPattern(windows::Win32::UI::Accessibility::UIA_ExpandCollapsePatternId),
        ) {
            Ok(available) => available,
            Err(outcome) => return outcome,
        };
        if cancelled.load(Ordering::Acquire) {
            return Timeout;
        }
        // UWP foreground-steal bypass: gate the entire activation block on
        // `is_xaml_host_hwnd(hwnd)`. For non-XAML hosts the closure is a
        // straight passthrough.
        crate::uia::fg_bypass::run_with_uwp_bypass(hwnd, || {
            if cancelled.load(Ordering::Acquire) {
                return Timeout;
            }
            if winner_has_expand {
                // A failed activation may already have taken effect. Do not replay it.
                if let Ok(pat) = winner.GetCurrentPattern(
                    windows::Win32::UI::Accessibility::UIA_ExpandCollapsePatternId,
                ) {
                    if let Ok(ec) = pat
                        .cast::<windows::Win32::UI::Accessibility::IUIAutomationExpandCollapsePattern>()
                    {
                        if cancelled.load(Ordering::Acquire) {
                            return Timeout;
                        }
                        return if ec.Expand().is_ok() { Invoked } else { Unavailable };
                    }
                }
                return Unavailable;
            }
            if let Ok(pattern) = winner.GetCurrentPattern(UIA_InvokePatternId) {
                if let Ok(inv) = pattern.cast::<IUIAutomationInvokePattern>() {
                    if cancelled.load(Ordering::Acquire) {
                        return Timeout;
                    }
                    return match inv.Invoke() {
                        Ok(()) => Invoked,
                        Err(e) => {
                            tracing::debug!(target: "click", "UIA Invoke (windowed) at ({sx},{sy}) failed: {e}");
                            Unavailable
                        }
                    };
                }
            }
            if let Ok(pattern) = winner.GetCurrentPattern(UIA_TogglePatternId) {
                if let Ok(toggle) = pattern.cast::<IUIAutomationTogglePattern>() {
                    if cancelled.load(Ordering::Acquire) {
                        return Timeout;
                    }
                    return if toggle.Toggle().is_ok() {
                        Invoked
                    } else {
                        Unavailable
                    };
                }
            }
            if let Ok(pattern) = winner.GetCurrentPattern(UIA_SelectionItemPatternId) {
                if let Ok(selection) = pattern.cast::<IUIAutomationSelectionItemPattern>() {
                    if cancelled.load(Ordering::Acquire) {
                        return Timeout;
                    }
                    return if selection.Select().is_ok() {
                        Invoked
                    } else {
                        Unavailable
                    };
                }
            }
            Unavailable
        })
    }
}

/// The result of one accelerator search. `scanned` is the element count of
/// the tree pass that produced it; `menu_expansions` counts only menus this
/// search expanded itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AcceleratorScanReport {
    pub status: AcceleratorScanStatus,
    pub scanned: usize,
    pub menu_expansions: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AcceleratorScanStatus {
    Invoked,
    NotFound,
    NoActivationPattern,
}

/// Whether accelerator resolution failed before any activation was attempted
/// (`Scan`) or while a matched element's activation pattern was already in
/// flight (`Activation`). Only the first kind may fall through to another
/// input route; the second is effect-ambiguous and must not be replayed.
#[derive(Debug)]
pub(crate) enum AcceleratorInvokeError {
    Scan(anyhow::Error),
    Activation(anyhow::Error),
}

impl AcceleratorInvokeError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Scan(error) | Self::Activation(error) => error,
        }
    }
}

/// Find a descendant of `hwnd` whose UIA `AcceleratorKey` property matches
/// `combo` (e.g. `ctrl+s`) and fire its `InvokePattern`.
///
/// Modern XAML / WinUI / UWP apps ignore posted WM_KEYDOWN/WM_KEYUP messages;
/// their keyboard accelerators are surfaced through UI Automation instead.
/// This helper keeps that routing narrow by requiring an advertised
/// AcceleratorKey match before invoking anything.
pub fn try_invoke_accelerator_in_window(hwnd: isize, combo: &str) -> anyhow::Result<(bool, usize)> {
    match scan_accelerator_in_window(hwnd, combo) {
        Ok(report) => Ok((
            report.status == AcceleratorScanStatus::Invoked,
            report.scanned,
        )),
        Err(error) => Err(error.into_anyhow()),
    }
}

/// Scan the currently exposed UIA subtree for `combo`. Hidden menu items are
/// not instantiated by many XAML apps; [`scan_accelerator_expanding_menus`]
/// is the separate, explicit second rung for those.
pub(crate) fn scan_accelerator_in_window(
    hwnd: isize,
    combo: &str,
) -> Result<AcceleratorScanReport, AcceleratorInvokeError> {
    let combo = combo.to_owned();
    run_uia_with_deadline_cancelable(
        "accelerator invoke",
        SUBTREE_OP_TIMEOUT,
        "keyboard message delivery",
        move |cancelled| scan_accelerator_in_window_unbounded(hwnd, &combo, &cancelled),
    )
    .unwrap_or_else(|_| {
        Err(AcceleratorInvokeError::Scan(anyhow::anyhow!(
            "UIA accelerator scan exceeded {}ms; a UIA provider in the target app is likely unresponsive",
            SUBTREE_OP_TIMEOUT.as_millis()
        )))
    })
}

/// The background UIA menu rung: expand collapsed menu-like nodes through
/// their ExpandCollapse pattern, rescanning after each expansion, and collapse
/// what this scan opened when no command is invoked. It never activates the
/// window. Expansion is deliberately limited to MenuItem/SplitButton nodes and
/// menu-named buttons that expose ExpandCollapse; invoking an arbitrary
/// Invoke-only button could run an unrelated command.
pub(crate) fn scan_accelerator_expanding_menus(
    hwnd: isize,
    combo: &str,
) -> Result<AcceleratorScanReport, AcceleratorInvokeError> {
    let combo = combo.to_owned();
    run_uia_with_deadline_cancelable(
        "accelerator menu expansion",
        SUBTREE_OP_TIMEOUT,
        "keyboard message delivery",
        move |cancelled| scan_accelerator_expanding_menus_unbounded(hwnd, &combo, &cancelled),
    )
    .unwrap_or_else(|_| {
        Err(AcceleratorInvokeError::Scan(anyhow::anyhow!(
            "UIA accelerator menu scan exceeded {}ms; a UIA provider in the target app is likely unresponsive",
            SUBTREE_OP_TIMEOUT.as_millis()
        )))
    })
}

fn accelerator_context(
    hwnd: isize,
    combo: &str,
) -> Result<(IUIAutomation, IUIAutomationElement, String), AcceleratorInvokeError> {
    if hwnd == 0 {
        return Err(AcceleratorInvokeError::Scan(anyhow::anyhow!(
            "invalid target hwnd 0"
        )));
    }
    let target = canonical_accelerator(combo).ok_or_else(|| {
        AcceleratorInvokeError::Scan(anyhow::anyhow!("invalid accelerator combo `{combo}`"))
    })?;
    let uia = get_uia().ok_or_else(|| {
        AcceleratorInvokeError::Scan(anyhow::anyhow!("UI Automation is unavailable"))
    })?;
    let root = unsafe {
        uia.ElementFromHandle(HWND(hwnd as *mut _))
            .with_context(|| format!("ElementFromHandle(0x{hwnd:x}) failed"))
    }
    .map_err(AcceleratorInvokeError::Scan)?;
    Ok((uia, root, target))
}

fn scan_accelerator_in_window_unbounded(
    hwnd: isize,
    combo: &str,
    cancelled: &AtomicBool,
) -> Result<AcceleratorScanReport, AcceleratorInvokeError> {
    // Keep this first so COM interfaces drop before CoUninitialize.
    let _com = ComInit::new();
    let (uia, root, target) = accelerator_context(hwnd, combo)?;
    unsafe {
        let cond = uia
            .CreateTrueCondition()
            .context("CreateTrueCondition failed")
            .map_err(AcceleratorInvokeError::Scan)?;
        let arr = root
            .FindAll(TreeScope_Subtree, &cond)
            .with_context(|| format!("FindAll(TreeScope_Subtree) on 0x{hwnd:x} failed"))
            .map_err(AcceleratorInvokeError::Scan)?;
        let (hit, scanned) = scan_accelerator_elements(&arr, &target, hwnd, cancelled)
            .map_err(AcceleratorInvokeError::Scan)?;
        accelerator_hit_result(hit, scanned, 0)
    }
}

const MAX_MENU_EXPANSIONS: usize = 4;
const MENU_EXPANSION_SETTLE: Duration = Duration::from_millis(80);

fn scan_accelerator_expanding_menus_unbounded(
    hwnd: isize,
    combo: &str,
    cancelled: &AtomicBool,
) -> Result<AcceleratorScanReport, AcceleratorInvokeError> {
    // Keep this first so COM interfaces drop before CoUninitialize.
    let _com = ComInit::new();
    let (uia, root, target) = accelerator_context(hwnd, combo)?;
    let cond = unsafe {
        uia.CreateTrueCondition()
            .context("CreateTrueCondition failed")
            .map_err(AcceleratorInvokeError::Scan)?
    };
    let mut expanded: Vec<IUIAutomationExpandCollapsePattern> = Vec::new();
    let mut expansions = 0usize;
    let mut scanned = 0usize;
    let mut status = AcceleratorScanStatus::NotFound;
    let mut result: Result<(), AcceleratorInvokeError> = Ok(());

    'scan: loop {
        let arr = unsafe {
            match root.FindAll(TreeScope_Subtree, &cond) {
                Ok(arr) => arr,
                Err(error) => {
                    result = Err(AcceleratorInvokeError::Scan(
                        anyhow::Error::new(error)
                            .context(format!("FindAll(TreeScope_Subtree) on 0x{hwnd:x} failed")),
                    ));
                    break 'scan;
                }
            }
        };
        let (hit, count) =
            match unsafe { scan_accelerator_elements(&arr, &target, hwnd, cancelled) } {
                Ok(scan) => scan,
                Err(error) => {
                    result = Err(AcceleratorInvokeError::Scan(error));
                    break 'scan;
                }
            };
        scanned = count;
        match hit {
            AcceleratorElementHit::Invoked => {
                status = AcceleratorScanStatus::Invoked;
                break 'scan;
            }
            AcceleratorElementHit::NoActivationPattern => {
                status = AcceleratorScanStatus::NoActivationPattern;
                break 'scan;
            }
            AcceleratorElementHit::ActivationFailed(error) => {
                result = Err(AcceleratorInvokeError::Activation(error));
                break 'scan;
            }
            AcceleratorElementHit::Cancelled => {
                result = Err(AcceleratorInvokeError::Scan(anyhow::anyhow!(
                    "UIA accelerator menu scan was cancelled before completion"
                )));
                break 'scan;
            }
            AcceleratorElementHit::None => {}
        }
        if expansions >= MAX_MENU_EXPANSIONS {
            break 'scan;
        }
        let count = unsafe { arr.Length() }.unwrap_or(0);
        let Some(expander) = (unsafe { collapsed_menu_expander(&arr, count) }) else {
            break 'scan;
        };
        let expansion =
            crate::uia::fg_bypass::run_with_uwp_bypass(hwnd, || unsafe { expander.Expand() });
        if let Err(error) = expansion {
            result = Err(AcceleratorInvokeError::Scan(
                anyhow::Error::new(error)
                    .context("ExpandCollapse.Expand failed while searching menu accelerators"),
            ));
            break 'scan;
        }
        expanded.push(expander);
        expansions += 1;
        std::thread::sleep(MENU_EXPANSION_SETTLE);
        if cancelled.load(Ordering::Acquire) {
            result = Err(AcceleratorInvokeError::Scan(anyhow::anyhow!(
                "UIA accelerator menu scan was cancelled after a menu expansion"
            )));
            break 'scan;
        }
    }

    if status != AcceleratorScanStatus::Invoked {
        for expander in expanded.iter().rev() {
            let _ =
                crate::uia::fg_bypass::run_with_uwp_bypass(hwnd, || unsafe { expander.Collapse() });
        }
    }
    result.map(|()| AcceleratorScanReport {
        status,
        scanned,
        menu_expansions: expansions,
    })
}

fn accelerator_hit_result(
    hit: AcceleratorElementHit,
    scanned: usize,
    menu_expansions: usize,
) -> Result<AcceleratorScanReport, AcceleratorInvokeError> {
    match hit {
        AcceleratorElementHit::Invoked => Ok(AcceleratorScanReport {
            status: AcceleratorScanStatus::Invoked,
            scanned,
            menu_expansions,
        }),
        AcceleratorElementHit::NoActivationPattern => Ok(AcceleratorScanReport {
            status: AcceleratorScanStatus::NoActivationPattern,
            scanned,
            menu_expansions,
        }),
        AcceleratorElementHit::None | AcceleratorElementHit::Cancelled => {
            Ok(AcceleratorScanReport {
                status: AcceleratorScanStatus::NotFound,
                scanned,
                menu_expansions,
            })
        }
        AcceleratorElementHit::ActivationFailed(error) => {
            Err(AcceleratorInvokeError::Activation(error))
        }
    }
}

enum AcceleratorElementHit {
    None,
    Invoked,
    NoActivationPattern,
    ActivationFailed(anyhow::Error),
    Cancelled,
}

/// Scan one already materialized element array for `target` and activate the
/// first exact canonical accelerator match. The element array is a snapshot:
/// callers that expand a menu must call this again on a fresh `FindAll`.
unsafe fn scan_accelerator_elements(
    arr: &IUIAutomationElementArray,
    target: &str,
    host_hwnd: isize,
    cancelled: &AtomicBool,
) -> anyhow::Result<(AcceleratorElementHit, usize)> {
    let count = arr.Length().unwrap_or(0);
    for i in 0..count {
        let elem = match arr.GetElement(i) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(
                    target: "uia_windows_enum",
                    "GetElement({i}) failed while scanning accelerator {target}: {e}"
                );
                continue;
            }
        };
        // Primary match: the UIA AcceleratorKey property — the conventional
        // place a WinUI / XAML control advertises its shortcut.
        let mut accelerator: Option<String> =
            read_current_bstr(&elem, UIA_AcceleratorKeyPropertyId);
        // Fallback match: many shipping XAML apps (e.g. modern Notepad)
        // don't set AcceleratorKey at all and instead encode the shortcut
        // in the visible element name as a parenthetical hint like
        // "Bold (Ctrl+B)". Scan the Name property for that pattern so
        // toolbar buttons remain reachable via hotkey.
        if accelerator.is_none() {
            if let Some(name) =
                read_current_bstr(&elem, windows::Win32::UI::Accessibility::UIA_NamePropertyId)
            {
                if let Some(extracted) = extract_shortcut_from_name(&name) {
                    accelerator = Some(extracted);
                }
            }
        }
        let accelerator = match accelerator {
            Some(a) => a,
            None => continue,
        };
        let Some(candidate) = canonical_accelerator(&accelerator) else {
            continue;
        };
        if candidate != target {
            continue;
        }

        if cancelled.load(Ordering::Acquire) {
            tracing::debug!(
                target: "uia_windows_enum",
                "UIA accelerator invoke cancelled before activation"
            );
            return Ok((AcceleratorElementHit::Cancelled, count as usize));
        }
        // Pattern fallback chain. Different XAML controls expose
        // different "activation" patterns: a Save button uses Invoke, a
        // Bold toggle uses Toggle, a list item uses SelectionItem. Try
        // Invoke first (the conventional shortcut handler), then Toggle
        // (Bold/Italic/etc.). The Notepad toolbar in particular has Bold
        // as a TogglePattern button — calling .Invoke on it returns the
        // misleading "operation completed successfully (0x00000000)"
        // error because Invoke isn't supported on the element.
        match try_invoke_via_patterns(&elem, host_hwnd, cancelled) {
            Ok(true) => return Ok((AcceleratorElementHit::Invoked, count as usize)),
            Ok(false) => {
                if cancelled.load(Ordering::Acquire) {
                    return Ok((AcceleratorElementHit::Cancelled, count as usize));
                }
                return Ok((AcceleratorElementHit::NoActivationPattern, count as usize));
            }
            Err(error) => {
                return Ok((
                    AcceleratorElementHit::ActivationFailed(anyhow::anyhow!(
                        "matched AcceleratorKey `{accelerator}`, but Invoke / Toggle failed: {error}"
                    )),
                    count as usize,
                ));
            }
        }
    }
    Ok((AcceleratorElementHit::None, count as usize))
}

/// A menu opener whose expansion is reversible through ExpandCollapse.
/// Invoke-only buttons are not accepted: their Invoke can be the command
/// itself rather than "open a menu".
unsafe fn collapsed_menu_expander(
    arr: &IUIAutomationElementArray,
    count: i32,
) -> Option<IUIAutomationExpandCollapsePattern> {
    use windows::Win32::UI::Accessibility::UIA_ExpandCollapsePatternId;

    for i in 0..count {
        let Ok(elem) = arr.GetElement(i) else {
            continue;
        };
        let Ok(control_type) = elem.CurrentControlType() else {
            continue;
        };
        if !menu_expander_control(&elem, control_type) {
            continue;
        }
        let enabled = elem.CurrentIsEnabled().ok().map(|value| value.as_bool());
        if enabled == Some(false) {
            continue;
        }
        let Ok(pattern) = elem.GetCurrentPattern(UIA_ExpandCollapsePatternId) else {
            continue;
        };
        let Ok(expander) = pattern.cast::<IUIAutomationExpandCollapsePattern>() else {
            continue;
        };
        if expander.CurrentExpandCollapseState().ok() == Some(ExpandCollapseState_Collapsed) {
            return Some(expander);
        }
    }
    None
}

fn menu_expander_control(elem: &IUIAutomationElement, control_type: UIA_CONTROLTYPE_ID) -> bool {
    if matches!(
        control_type,
        UIA_MenuItemControlTypeId | UIA_SplitButtonControlTypeId
    ) {
        return true;
    }
    if control_type != UIA_ButtonControlTypeId {
        return false;
    }
    let name = read_current_bstr(elem, windows::Win32::UI::Accessibility::UIA_NamePropertyId)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let automation_id = read_current_bstr(elem, UIA_AutomationIdPropertyId)
        .unwrap_or_default()
        .to_ascii_lowercase();
    name.contains("menu") || automation_id.contains("menu")
}

/// Whether keyboard focus currently belongs to the target window and UIA can
/// resolve a focused element. Menu expansion is deliberately conditional on
/// this: expanding a menu in an inactive window would mutate visible UI the
/// user is not working in, while a foreground target already owns that menu
/// surface. UIA-provider failures are conservative `false`.
pub(crate) fn target_has_focused_uia_element(hwnd: isize) -> bool {
    run_uia_with_deadline(
        "focused element probe",
        Duration::from_millis(250),
        "no menu expansion",
        move || target_has_focused_uia_element_unbounded(hwnd),
    )
    .unwrap_or(false)
}

fn target_has_focused_uia_element_unbounded(hwnd: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GA_ROOT};

    let _com = ComInit::new();
    if hwnd == 0 {
        return false;
    }
    let target = HWND(hwnd as *mut _);
    unsafe {
        let target_root = GetAncestor(target, GA_ROOT);
        let foreground = GetForegroundWindow();
        if foreground.0.is_null() || GetAncestor(foreground, GA_ROOT) != target_root {
            return false;
        }
        let Some(uia) = get_uia() else {
            return false;
        };
        uia.GetFocusedElement().is_ok()
    }
}

fn read_current_bstr(
    element: &IUIAutomationElement,
    property_id: UIA_PROPERTY_ID,
) -> Option<String> {
    unsafe {
        let variant = element.GetCurrentPropertyValue(property_id).ok()?;
        if variant.vt() == VT_BSTR {
            let s = variant.Anonymous.Anonymous.Anonymous.bstrVal.to_string();
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        } else {
            None
        }
    }
}

fn canonical_accelerator(value: &str) -> Option<String> {
    let mut modifiers: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();

    for raw in value.split('+') {
        let token = canonical_accelerator_token(raw);
        if token.is_empty() {
            continue;
        }
        if accelerator_modifier_rank(&token).is_some() {
            modifiers.push(token);
        } else {
            keys.push(token);
        }
    }

    if keys.is_empty() {
        return None;
    }

    modifiers.sort_by_key(|m| accelerator_modifier_rank(m).unwrap_or(usize::MAX));
    modifiers.dedup();
    modifiers.extend(keys);
    Some(modifiers.join("+"))
}

fn canonical_accelerator_token(value: &str) -> String {
    if value == " " {
        return "space".to_owned();
    }
    let compact = value.trim().to_ascii_lowercase().replace([' ', '-'], "");
    match compact.as_str() {
        "control" => "ctrl".to_owned(),
        "windows" | "window" | "meta" | "cmd" | "command" => "win".to_owned(),
        "return" => "enter".to_owned(),
        "esc" => "escape".to_owned(),
        "del" => "delete".to_owned(),
        "ins" => "insert".to_owned(),
        "pgup" => "pageup".to_owned(),
        "pgdn" => "pagedown".to_owned(),
        "spacebar" => "space".to_owned(),
        _ => compact,
    }
}

fn accelerator_modifier_rank(value: &str) -> Option<usize> {
    match value {
        "ctrl" => Some(0),
        "shift" => Some(1),
        "alt" => Some(2),
        "win" => Some(3),
        _ => None,
    }
}

/// Try to "activate" a UIA element via the conventional patterns in priority
/// order: InvokePattern (for buttons / menu items that fire an action), then
/// TogglePattern (for Bold / Italic / etc. that flip a binary state).
///
/// `host_hwnd` is the top-level HWND containing the element; it gates the
/// UWP foreground-steal bypass (see `crate::uia::fg_bypass`). Pass `0` if
/// unknown — the bypass becomes a no-op and Invoke/Toggle run unwrapped.
///
/// Returns `Ok(true)` if a pattern was found AND its Invoke/Toggle call
/// succeeded. `Ok(false)` means the element exposes neither pattern (caller
/// should surface an actionable error). `Err` means a pattern was found but
/// its call failed (caller should surface the underlying error).
unsafe fn try_invoke_via_patterns(
    elem: &IUIAutomationElement,
    host_hwnd: isize,
    cancelled: &AtomicBool,
) -> anyhow::Result<bool> {
    // Invoke first — that's what most accelerator-targeted controls advertise.
    if let Ok(pattern) = elem.GetCurrentPattern(UIA_InvokePatternId) {
        if let Ok(inv) = pattern.cast::<IUIAutomationInvokePattern>() {
            if cancelled.load(Ordering::Acquire) {
                return Ok(false);
            }
            return crate::uia::fg_bypass::run_with_uwp_bypass(host_hwnd, || {
                if cancelled.load(Ordering::Acquire) {
                    return Ok(false);
                }
                inv.Invoke()
                    .map(|()| true)
                    .map_err(|e| anyhow::anyhow!("InvokePattern.Invoke: {e}"))
            });
        }
    }
    // Toggle next — Bold/Italic/Underline-style toolbar buttons sit here.
    if let Ok(pattern) = elem.GetCurrentPattern(UIA_TogglePatternId) {
        if let Ok(tog) = pattern.cast::<IUIAutomationTogglePattern>() {
            if cancelled.load(Ordering::Acquire) {
                return Ok(false);
            }
            return crate::uia::fg_bypass::run_with_uwp_bypass(host_hwnd, || {
                if cancelled.load(Ordering::Acquire) {
                    return Ok(false);
                }
                tog.Toggle()
                    .map(|()| true)
                    .map_err(|e| anyhow::anyhow!("TogglePattern.Toggle: {e}"))
            });
        }
    }
    Ok(false)
}

/// Extract a shortcut hint from a UIA element name like `"Bold (Ctrl+B)"`,
/// `"Italic (Ctrl+I)"`, `"Save (Ctrl+S)"` — modern XAML apps (notably modern
/// Notepad) don't set `AcceleratorKey` but encode the shortcut in the visible
/// name. Returns the parenthesized accelerator string if one is present and
/// contains a modifier-like token; otherwise `None`.
fn extract_shortcut_from_name(name: &str) -> Option<String> {
    let open = name.rfind('(')?;
    let close = name[open..].find(')')?;
    let inner = name[open + 1..open + close].trim();
    if inner.is_empty() {
        return None;
    }
    // Require at least one modifier-like token to avoid matching arbitrary
    // parentheticals (e.g. "(2)" or "(beta)").
    let has_modifier = inner.split('+').any(|tok| {
        let t = tok.trim().to_ascii_lowercase();
        matches!(
            t.as_str(),
            "ctrl" | "control" | "shift" | "alt" | "win" | "windows" | "meta" | "cmd" | "command"
        )
    });
    if has_modifier {
        Some(inner.to_owned())
    } else {
        None
    }
}

/// Hit chain (nearest first), each node's bounds `[x, y, w, h]`, and whether
/// the hit is inside a `Document`.
pub(crate) type PointShapeChain = (
    Vec<crate::pointer_shape_map::UiaHitNode>,
    Vec<Option<[f64; 4]>>,
    bool,
);

/// Budget for the presence hit-test's UIA work. Short: a hover cursor that
/// misses its deadline just falls back to the arrow.
const POINT_SHAPE_TIMEOUT: Duration = Duration::from_millis(150);
/// How far up to look for an enclosing `Document` from page text.
const POINT_SHAPE_DOCUMENT_DEPTH: usize = 16;

/// The element under screen point `(sx, sy)` and up to three generic
/// ancestors, as [`crate::pointer_shape_map::UiaHitNode`]s, plus whether the
/// hit sits inside a `Document` and each node's bounding rectangle
/// (`[x, y, w, h]`).
///
/// Uses desktop-wide `ElementFromPoint`, which is the right question here
/// ("what is under the pointer", whatever window it belongs to). Where it
/// stops at an outer host pane (UWP frames, see
/// [`try_invoke_in_window_at_point`]), the answer degrades to the arrow.
/// `None` when UIA is unavailable, busy with another call, or over budget.
pub(crate) fn point_shape_chain(sx: i32, sy: i32) -> Option<PointShapeChain> {
    run_uia_with_deadline(
        "pointer shape hit-test",
        POINT_SHAPE_TIMEOUT,
        "the arrow",
        move || point_shape_chain_unbounded(sx, sy),
    )
    .ok()
    .flatten()
}

fn point_shape_chain_unbounded(sx: i32, sy: i32) -> Option<PointShapeChain> {
    use crate::pointer_shape_map::{control_type, is_generic_control, UiaHitNode};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationValuePattern, UIA_TextPatternId, UIA_ValuePatternId,
    };

    // Keep this first so COM interfaces drop before CoUninitialize.
    let _com = ComInit::new();
    let uia = get_uia()?;
    unsafe {
        let hit = uia.ElementFromPoint(POINT { x: sx, y: sy }).ok()?;
        let walker = uia.ControlViewWalker().ok()?;
        let node_of = |e: &IUIAutomationElement| -> UiaHitNode {
            let control_type = e.CurrentControlType().map(|c| c.0).unwrap_or(0);
            let value_read_only = e
                .GetCurrentPattern(UIA_ValuePatternId)
                .and_then(|p| p.cast::<IUIAutomationValuePattern>())
                .and_then(|p| p.CurrentIsReadOnly())
                .ok()
                .map(|b| b.as_bool());
            let text_pattern = matches!(control_type, control_type::DOCUMENT | control_type::EDIT)
                && e.GetCurrentPattern(UIA_TextPatternId).is_ok();
            UiaHitNode {
                control_type,
                enabled: e.CurrentIsEnabled().ok().map(|b| b.as_bool()),
                value_read_only,
                text_pattern,
            }
        };
        let rect_of = |e: &IUIAutomationElement| -> Option<[f64; 4]> {
            let r = e.CurrentBoundingRectangle().ok()?;
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            (w > 0 && h > 0).then_some([r.left as f64, r.top as f64, w as f64, h as f64])
        };

        let mut elements = vec![hit];
        let mut chain = vec![node_of(&elements[0])];
        while elements.len() < 4 && is_generic_control(chain[chain.len() - 1].control_type) {
            let Ok(parent) = walker.GetParentElement(&elements[elements.len() - 1]) else {
                break;
            };
            chain.push(node_of(&parent));
            elements.push(parent);
        }
        let in_document = chain[0].control_type == control_type::TEXT && {
            let mut found = chain
                .iter()
                .any(|n| n.control_type == control_type::DOCUMENT);
            let mut current = elements[elements.len() - 1].clone();
            let mut depth = elements.len();
            while !found && depth < POINT_SHAPE_DOCUMENT_DEPTH {
                let Ok(parent) = walker.GetParentElement(&current) else {
                    break;
                };
                found =
                    parent.CurrentControlType().map(|c| c.0).unwrap_or(0) == control_type::DOCUMENT;
                current = parent;
                depth += 1;
            }
            found
        };
        let rects = elements.iter().map(rect_of).collect();
        Some((chain, rects, in_document))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    #[test]
    fn point_invoke_preserves_worker_outcomes() {
        for outcome in [PointInvokeOutcome::Invoked, PointInvokeOutcome::Miss] {
            assert_eq!(PointInvokeOutcome::from_worker(Ok(outcome)), outcome);
        }
        for (error, expected) in [
            (UiaDeadlineError::Busy, PointInvokeOutcome::Busy),
            (UiaDeadlineError::Timeout, PointInvokeOutcome::Timeout),
            (
                UiaDeadlineError::Unavailable,
                PointInvokeOutcome::Unavailable,
            ),
        ] {
            assert_eq!(PointInvokeOutcome::from_worker(Err(error)), expected);
        }
    }

    #[test]
    fn point_patterns_distinguish_unsupported_from_provider_failure() {
        use windows::core::{Error, HRESULT};
        use windows::Win32::Foundation::{E_FAIL, E_NOINTERFACE, E_POINTER};
        assert_eq!(point_pattern_available(Ok(())), Ok(true));
        assert_eq!(
            point_pattern_available::<()>(Err(Error::empty())),
            Ok(false)
        );
        for code in [E_NOINTERFACE, HRESULT(0x80040204u32 as i32)] {
            assert_eq!(
                point_pattern_available::<()>(Err(Error::from_hresult(code))),
                Ok(false)
            );
        }
        for code in [E_FAIL, E_POINTER] {
            assert_eq!(
                point_pattern_available::<()>(Err(Error::from_hresult(code))),
                Err(PointInvokeOutcome::Unavailable),
            );
        }
    }

    #[test]
    fn scroll_candidate_score_prefers_directionally_viable_surfaces() {
        let chrome_area = 35_088;
        let viewer_area = 28_686;
        assert!(
            scroll_candidate_score(viewer_area, false, true)
                > scroll_candidate_score(chrome_area, false, false),
            "Notepad's vertically scrollable ScrollViewer must outrank its wider non-vertical tab ListView"
        );
        assert!(
            scroll_candidate_score(viewer_area, false, true)
                > scroll_candidate_score(chrome_area * 4, true, false),
            "directional viability is the primary signal even before document preference"
        );
        assert!(
            scroll_candidate_score(100, true, true) > scroll_candidate_score(100, false, true),
            "document content wins among otherwise equivalent viable surfaces"
        );
    }

    #[test]
    fn clipped_rect_area_clips_candidates_to_the_host_window() {
        let host = RECT {
            left: 100,
            top: 100,
            right: 500,
            bottom: 500,
        };
        let clipped = RECT {
            left: 0,
            top: 250,
            right: 300,
            bottom: 700,
        };
        assert_eq!(clipped_rect_area(clipped, host), 200 * 250);
        let outside = RECT {
            left: 600,
            top: 600,
            right: 700,
            bottom: 700,
        };
        assert_eq!(clipped_rect_area(outside, host), 0);
    }

    #[test]
    fn window_scroll_worker_errors_preserve_pre_input_fallbacks() {
        assert_eq!(
            WindowScrollOutcome::from_worker(Ok(WindowScrollOutcome::Miss)),
            WindowScrollOutcome::Miss
        );
        assert_eq!(
            WindowScrollOutcome::from_worker(Err(UiaDeadlineError::Busy)),
            WindowScrollOutcome::Busy
        );
        assert_eq!(
            WindowScrollOutcome::from_worker(Err(UiaDeadlineError::Unavailable)),
            WindowScrollOutcome::ScanUnavailable
        );
        assert_eq!(
            WindowScrollOutcome::from_worker(Err(UiaDeadlineError::Timeout)),
            WindowScrollOutcome::Timeout
        );
    }

    #[test]
    fn a_busy_focused_document_probe_names_the_window_it_was_admitted_for() {
        const TARGET: u64 = 0x1234;
        const OTHER: u64 = 0x5678;
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let first = thread::spawn(move || {
            run_focused_document_uia(TARGET, move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                7
            })
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        assert!(matches!(
            run_focused_document_uia(TARGET, |_| 0),
            Err((UiaDeadlineError::Busy, true))
        ));
        assert!(matches!(
            run_focused_document_uia(OTHER, |_| 0),
            Err((UiaDeadlineError::Busy, false))
        ));

        release_tx.send(()).unwrap();
        let _ = first.join().unwrap();
    }

    #[test]
    fn wedged_provider_has_bounded_worker_growth_and_recovers_immediately() {
        let gate = Arc::new(SingleFlight::new(Duration::ZERO));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let starts = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let side_effects = Arc::new(AtomicUsize::new(0));

        let first_start = Instant::now();
        let result =
            run_uia_single_flight(&gate, "test wedge", Duration::from_millis(20), "test", {
                let starts = Arc::clone(&starts);
                let active = Arc::clone(&active);
                let max_active = Arc::clone(&max_active);
                let side_effects = Arc::clone(&side_effects);
                move |cancelled| {
                    starts.fetch_add(1, Ordering::AcqRel);
                    let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                    max_active.fetch_max(current, Ordering::AcqRel);
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    if !cancelled.load(Ordering::Acquire) {
                        side_effects.fetch_add(1, Ordering::AcqRel);
                    }
                    active.fetch_sub(1, Ordering::AcqRel);
                }
            });
        assert!(matches!(result, Err(UiaDeadlineError::Timeout)));
        assert_eq!(
            PointInvokeOutcome::from_worker(result.map(|()| PointInvokeOutcome::Miss)),
            PointInvokeOutcome::Timeout,
        );
        assert!(first_start.elapsed() < Duration::from_millis(500));
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let retries_start = Instant::now();
        for _ in 0..100 {
            let starts = Arc::clone(&starts);
            let retry = run_uia_single_flight(
                &gate,
                "test retry",
                Duration::from_secs(1),
                "test",
                move |_| {
                    starts.fetch_add(1, Ordering::AcqRel);
                },
            );
            assert!(matches!(retry, Err(UiaDeadlineError::Busy)));
            assert_eq!(
                PointInvokeOutcome::from_worker(retry.map(|()| PointInvokeOutcome::Miss)),
                PointInvokeOutcome::Busy,
            );
        }
        assert!(retries_start.elapsed() < Duration::from_millis(500));
        assert_eq!(starts.load(Ordering::Acquire), 1);
        assert_eq!(max_active.load(Ordering::Acquire), 1);

        release_tx.send(()).unwrap();
        let recovery_deadline = Instant::now() + Duration::from_secs(1);
        while gate.is_in_flight() && Instant::now() < recovery_deadline {
            thread::yield_now();
        }
        assert!(!gate.is_in_flight());
        assert_eq!(side_effects.load(Ordering::Acquire), 0);

        let recovered =
            run_uia_single_flight(&gate, "test recovery", Duration::from_secs(1), "test", {
                let starts = Arc::clone(&starts);
                let active = Arc::clone(&active);
                let max_active = Arc::clone(&max_active);
                move |_| {
                    starts.fetch_add(1, Ordering::AcqRel);
                    let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                    max_active.fetch_max(current, Ordering::AcqRel);
                    active.fetch_sub(1, Ordering::AcqRel);
                    42
                }
            });
        assert!(matches!(recovered, Ok(42)));
        assert_eq!(starts.load(Ordering::Acquire), 2);
        assert_eq!(max_active.load(Ordering::Acquire), 1);
    }
}
