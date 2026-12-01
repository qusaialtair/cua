// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::HotkeyInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    focus_by_pixel, focus_cached_element_for_foreground, position_keyboard_cursor, ToolState,
};

// ── hotkey ────────────────────────────────────────────────────────────────────

fn is_modifier(k: &str) -> bool {
    matches!(
        k.to_lowercase().as_str(),
        "ctrl" | "control" | "shift" | "alt" | "win" | "windows" | "cmd" | "command"
    )
}

fn accelerator_scan_status_name(
    status: crate::uia::windows_enum::AcceleratorScanStatus,
) -> &'static str {
    match status {
        crate::uia::windows_enum::AcceleratorScanStatus::Invoked => "invoked",
        crate::uia::windows_enum::AcceleratorScanStatus::NotFound => "not_found",
        crate::uia::windows_enum::AcceleratorScanStatus::NoActivationPattern => {
            "no_activation_pattern"
        }
    }
}

/// The two explicit ways a caller may consent to the XAML chain's final
/// foreground rung. `allow_fallback` has already been validated so strict
/// background never reaches this predicate.
fn xaml_foreground_opt_in(
    delivery: crate::input::delivery::DeliveryMode,
    allow_fallback: bool,
) -> Option<&'static str> {
    if delivery.is_foreground() {
        Some("delivery_mode")
    } else if delivery.allows_escalation() && allow_fallback {
        Some("allow_foreground_fallback")
    } else {
        None
    }
}

/// Foreground input is a safe final rung only after the UIA scans completed.
/// A timed-out or otherwise incomplete scan may still have an activation in
/// flight on its worker thread; replaying the same chord through SendInput
/// could then double-fire the command.
fn xaml_foreground_after_completed_scan(
    scan_incomplete: bool,
    delivery: crate::input::delivery::DeliveryMode,
    allow_fallback: bool,
) -> Option<&'static str> {
    if scan_incomplete {
        None
    } else {
        xaml_foreground_opt_in(delivery, allow_fallback)
    }
}

/// A legacy non-XAML hotkey may borrow foreground only when the caller used
/// preferred background and explicitly opted into that escalation. Strict
/// background is rejected before this predicate, but keeping the mode check
/// here makes the routing rule total rather than relying on parser ordering.
fn legacy_foreground_fallback(
    delivery: crate::input::delivery::DeliveryMode,
    combo_unavailable: bool,
    allow_fallback: bool,
) -> bool {
    delivery.allows_escalation() && combo_unavailable && allow_fallback
}

pub struct HotkeyTool {
    pub(crate) state: Arc<ToolState>,
}
static HOTKEY_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for HotkeyTool {
    fn def(&self) -> &ToolDef {
        HOTKEY_DEF.get_or_init(|| ToolDef {
            name: "hotkey".into(),
            // Description ported from Swift `HotkeyTool.swift` with the
            // Windows-specific dispatch (UIA accelerator for XAML; SendInput
            // for legacy Win32 with modifiers per #1614 / #1618; PostMessage
            // for modifier-less keys).
            description: "Press a combination of keys simultaneously — e.g. `[\"ctrl\", \"c\"]` \
                for Copy, `[\"ctrl\", \"shift\", \"t\"]` for reopen-closed-tab. Dispatch is \
                target-aware:\n\n\
                - **Modern XAML / WinUI / UWP targets** use a bounded fallback chain: first \
                invoke an exact UIA AcceleratorKey / `(Ctrl+X)` name hint; then, only when the \
                target already owns keyboard focus, expand collapsed menu-like UIA nodes and \
                rescan; finally use SendInput only when this call opts in with \
                `delivery_mode:\"foreground\"` or `allow_foreground_fallback:true`. Without \
                that opt-in a scan miss refuses with a structured `next_call` hint and never \
                borrows focus. Foreground delivery restores the prior foreground window and \
                reports `focus_borrowed_ms`.\n\n\
                - **Legacy Win32 targets with modifiers** (Ctrl+S, Alt+Tab, etc.) use PostMessage \
                in background when the target accepts it. `delivery_mode:\"foreground\"` or per-call `allow_foreground_fallback:true` routes \
                through `SendInput` against the system input queue, with a brief \
                `SetForegroundWindow` swap so the events land on the target. This path is \
                necessary because PostMessage(WM_KEYDOWN, VK_CONTROL) does NOT update the \
                OS-wide modifier state visible to `GetKeyState` / `TranslateAccelerator`. \
                Trade-off: brief foreground swap (mitigated by restoring the previous foreground \
                after the keystrokes flush). Requires the daemon to have UIAccess integrity so \
                `SetForegroundWindow` is permitted — the MCP proxy auto-prefers the \
                `cua-driver-uia.exe` worker pipe when both daemons are running.\n\n\
                - **Legacy Win32 targets without modifiers** (plain `enter`, `tab`, `f5`, etc.) \
                route through `PostMessage(WM_KEYDOWN/UP)` — no focus steal, no need to update \
                modifier state.\n\n\
                The target does NOT need to be frontmost for a background branch; the explicit foreground rung fronts it only for the scoped input transaction.\n\n\
                **`window_id`** (optional): explicit HWND when the pid owns more than one \
                window; otherwise the pid's first visible window is used.\n\n\
                Recognized modifiers: ctrl/control, shift, alt, win/windows. Non-modifier \
                keys use the same vocabulary as `press_key` (return, tab, escape, \
                up/down/left/right, space, delete, home, end, pageup, pagedown, f1-f12, \
                letters, digits). Order: modifiers first, one non-modifier last.".into(),
            input_schema: json!({
                "type":"object","required":["keys"],"properties":{
                    "session": cua_driver_core::tool_schema::session_schema(),
                    "scope":{"type":"string","enum":["window","desktop"],"description":"Use desktop with no pid/window_id to send the hotkey to the current foreground application."},
                    "pid":{"type":"integer","description":"Target process ID."},
                    "keys":{"type":"array","items":{"type":"string"},"minItems":2,
                        "description":"Modifier(s) and one non-modifier key, e.g. [\"ctrl\", \"c\"]."},
                    "element_token": cua_driver_core::tool_schema::element_token_schema(),
                    "element_index": cua_driver_core::tool_schema::element_index_schema(),
                    "x":{"type":"number","description":"Window-local screenshot-pixel X — the element px action form: pixel-click there to focus, then send the combo (so e.g. Ctrl+V pastes into that field). Pass with y. Use for Chromium/Electron surfaces the background combo can't reach."},
                    "y":{"type":"number","description":"Window-local screenshot-pixel Y (see x)."},
                    "window_id":{"type":"integer","description":"Explicit HWND when the pid owns multiple windows."},
                    "observe": super::observe::schema(),
                    "visual_verify":{"type":"boolean","default":false,"description":"Default false. Set true to compare raw full-window pixel captures before and after the hotkey and attach exact pixel-diff evidence as `visual_verification`. Evidence is not semantic confirmation."},
                    "delivery_mode": crate::input::delivery::delivery_mode_schema(),
                    "allow_foreground_fallback": cua_driver_core::tool_schema::allow_foreground_fallback_schema()
                },"additionalProperties":false
            }),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use crate::input::delivery::{DeliveryMode, EventKind};
        use cua_driver_core::tool_args::ArgsExt;
        if args.get("scope").and_then(Value::as_str) == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<HotkeyInput>("hotkey", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            if input.keys.len() < 2 {
                return ToolResult::error("hotkey.keys must contain at least two keys.")
                    .with_structured(json!({ "code": "invalid_arguments" }));
            }
            let mods: Vec<String> = input
                .keys
                .iter()
                .filter(|key| is_modifier(key))
                .cloned()
                .collect();
            let Some(key) = input
                .keys
                .iter()
                .rev()
                .find(|key| !is_modifier(key))
                .cloned()
            else {
                return ToolResult::error("keys must include at least one non-modifier key.");
            };
            let full_keys = input.keys;
            let hwnd = match crate::input::mouse::foreground_window() {
                Ok(hwnd) => hwnd,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            position_keyboard_cursor(&self.state, &args, hwnd, None, DeliveryMode::Foreground).await;
            let key_display = full_keys.join("+");
            return match tokio::task::spawn_blocking(move || {
                let modifiers: Vec<&str> = mods.iter().map(String::as_str).collect();
                crate::input::send_key_synthesized(hwnd, &key, &modifiers)
            })
            .await
            {
                Ok(Ok(report)) => ToolResult::text(format!(
                    "Sent {key_display} to the foreground application (scope:desktop). {}",
                    report.sentence()
                ))
                .with_structured(json!({
                    "scope": "desktop", "path": "SendInput", "keys": full_keys,
                    "effect": "unverifiable",
                    "focus": report.structured_fields(),
                })),
                Ok(Err(error)) => crate::typing_turn::foreground_input_error(error),
                Err(error) => ToolResult::error(format!("desktop hotkey task failed: {error}")),
            };
        }
        // Parse keys array (Swift's only path).  Legacy key+modifiers shape
        // still accepted as a Rust-side convenience.
        let (key, mods, full_keys) = if let Some(arr) = args.get("keys") {
            let raw = match arr.as_array() {
                Some(r) => r,
                None => return ToolResult::error("Missing required array field keys."),
            };
            let keys: Vec<String> = raw
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            if keys.len() != raw.len() || keys.is_empty() {
                return ToolResult::error("keys must be a non-empty array of strings.");
            }
            let modifiers: Vec<String> = keys.iter().filter(|k| is_modifier(k)).cloned().collect();
            let non_mods: Vec<String> = keys.iter().filter(|k| !is_modifier(k)).cloned().collect();
            if non_mods.is_empty() {
                return ToolResult::error("keys must include at least one non-modifier key.");
            }
            (non_mods.last().unwrap().clone(), modifiers, keys)
        } else if let Some(k) = args.get("key").and_then(|v| v.as_str()) {
            let m: Vec<String> = args
                .get("modifiers")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mut full = m.clone();
            full.push(k.to_owned());
            (k.to_owned(), m, full)
        } else {
            return ToolResult::error("Missing required array field keys.");
        };
        let raw_pid = match args.require_i64("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        let pid = raw_pid as u32;
        let resolved = match self.state.snapshots.resolve(pid as i32, &args) {
            Ok(resolved) => resolved,
            Err(error) => return error,
        };
        let (elem_idx, hwnd_opt, admitted) = resolved.into_parts(args.opt_u64("window_id"));
        let delivery = DeliveryMode::from_args(&args);
        let allow_foreground_fallback =
            match crate::input::delivery::allow_foreground_fallback_opt_in(&args, delivery) {
                Ok(allow) => allow,
                Err(result) => return result,
            };

        // Resolve HWND: use window_id if given, else pick first window for pid.
        let hwnd = match hwnd_opt {
            Some(h) => h,
            None => {
                let pid2 = pid;
                let windows = tokio::task::spawn_blocking({
                    let admitted = admitted.clone();
                    move || {
                        let _admission = &admitted;
                        crate::win32::list_windows(Some(pid2))
                    }
                })
                .await
                .unwrap_or_default();
                match windows.first() {
                    Some(w) => w.hwnd,
                    None => {
                        return ToolResult::error(format!(
                            "No windows found for pid {pid}. Provide window_id."
                        ))
                    }
                }
            }
        };

        // Match Swift's text format exactly: `"✅ Pressed K1+K2+... on pid X."`
        // where K1+K2+... is `keys.joined(separator: "+")` of the FULL keys
        // array as the caller supplied it (modifiers + non-modifier in order).
        let key_display = full_keys.join("+");

        // px form: pixel-click to focus, then the combo acts on the focused field
        // (e.g. Ctrl+V into a Chromium input). Classify whether the key combo can
        // be delivered in the requested background mode BEFORE that focus click:
        // a strict-background refusal must not leak the click half of an action
        // whose hotkey half is impossible. This preflight also decides whether a
        // per-call foreground fallback is needed below.
        let px_point = {
            let px = args.get("x").and_then(|v| v.as_f64());
            let py = args.get("y").and_then(|v| v.as_f64());
            match (px, py) {
                (Some(cx), Some(cy)) => {
                    if elem_idx.is_some() {
                        return ToolResult::error(
                            "Pass either element_index/element_token (ax) or x,y (px) to hotkey, not both.",
                        );
                    }
                    Some((cx, cy))
                }
                _ => None,
            }
        };
        let has_modifiers = !mods.is_empty();
        let event_kind = if has_modifiers {
            EventKind::KeyCombo
        } else {
            EventKind::Keystroke
        };
        let background_combo_unavailable = delivery.is_background()
            && (px_point.is_some()
                || crate::input::delivery::would_be_silently_dropped(hwnd, event_kind));
        if background_combo_unavailable && !allow_foreground_fallback {
            // macOS-aligned: a `background` hotkey never fronts. This combo would
            // be silently dropped (VCL/classic-Win32 TranslateAccelerator, or
            // Chromium key-combos) and only a foreground/focus grab lands it —
            // which background must not do. Surface background_unavailable before
            // any focus click; the agent escalates explicitly or opts in per call.
            return crate::input::delivery::background_unavailable_error(hwnd, event_kind);
        }
        let foreground_fallback =
            legacy_foreground_fallback(delivery, background_combo_unavailable, allow_foreground_fallback);

        let px_focus = if let Some((cx, cy)) = px_point {
            let from_zoom = args
                .get("from_zoom")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if let Err(e) = focus_by_pixel(
                &self.state,
                pid,
                hwnd_opt,
                cx,
                cy,
                delivery.is_foreground(),
                args.opt_str("session"),
                args.opt_str("_session_id"),
                from_zoom,
                false,
            )
            .await
            {
                return e;
            }
            true
        } else {
            false
        };

        // The px form's focus click already moved the cursor. Otherwise place
        // a named session's cursor so a keyboard-first session stays visible.
        if !px_focus {
            let element_center = admitted
                .as_ref()
                .map(|element| (element.center.0 as f64, element.center.1 as f64));
            position_keyboard_cursor(&self.state, &args, hwnd, element_center, delivery).await;
        }

        if !px_focus && crate::input::is_xaml_host_hwnd(hwnd) {
            use crate::uia::windows_enum::{AcceleratorInvokeError, AcceleratorScanStatus};

            let mut accelerator_keys = mods.clone();
            accelerator_keys.push(key.clone());
            let accelerator_combo = accelerator_keys.join("+");
            let key_display_for_result = key_display.clone();

            // Rung 1: the accelerator/name-hint scan that already existed. It
            // remains first because a successful UIA activation is more precise
            // than system-queue keystrokes and does not borrow foreground.
            let first_scan = tokio::task::spawn_blocking({
                let admitted = admitted.clone();
                let accelerator_combo = accelerator_combo.clone();
                move || {
                    let _admission = &admitted;
                    crate::uia::windows_enum::scan_accelerator_in_window(
                        hwnd as isize,
                        &accelerator_combo,
                    )
                }
            })
            .await;

            let mut chain_trace = json!({});
            let mut scan_incomplete = false;
            let (first_status, first_scanned, first_error) = match first_scan {
                Ok(Ok(report)) => (Some(report.status), report.scanned, None),
                Ok(Err(AcceleratorInvokeError::Activation(error))) => {
                    return ToolResult::error(format!(
                        "hotkey on a modern XAML / UWP target matched `{key_display_for_result}`, \
                         but activating that element failed: {error}. Nothing was retried \
                         through foreground input because the activation may already have \
                         had an effect."
                    ))
                    .with_structured(json!({
                        "code": "uia_activation_failed",
                        "effect": "unverifiable",
                        "path": "uia_accelerator",
                    }));
                }
                Ok(Err(AcceleratorInvokeError::Scan(error))) => {
                    scan_incomplete = true;
                    (None, 0usize, Some(error.to_string()))
                }
                Err(error) => {
                    return ToolResult::error(format!("hotkey UIA scan task failed: {error}"));
                }
            };
            chain_trace["rung1_uia_accelerator"] = json!({
                "status": first_status.map(accelerator_scan_status_name).unwrap_or("scan_failed"),
                "scanned": first_scanned,
                "error": first_error,
            });

            if first_status == Some(AcceleratorScanStatus::Invoked) {
                return ToolResult::text(format!(
                    "✅ Pressed {key_display_for_result} on pid {raw_pid} via UIA \
                     InvokePattern/TogglePattern (XAML / UWP target)."
                ))
                .with_structured(json!({
                    "path": "uia_accelerator",
                    "transport": "uia",
                    "keys": full_keys,
                    "effect": "unverifiable",
                    "scan": chain_trace,
                }));
            }

            // Rung 2: closed XAML menus often do not instantiate their items in
            // the first subtree scan. Expanding menus mutates visible UI, so it
            // is feasible only when the target already owns keyboard focus; the
            // expansion scan collapses what it opened when it does not invoke.
            if first_status.is_some() {
                let menu_scan = tokio::task::spawn_blocking({
                    let accelerator_combo = accelerator_combo.clone();
                    move || {
                        if !crate::uia::windows_enum::target_has_focused_uia_element(hwnd as isize)
                        {
                            return None;
                        }
                        Some(crate::uia::windows_enum::scan_accelerator_expanding_menus(
                            hwnd as isize,
                            &accelerator_combo,
                        ))
                    }
                })
                .await;
                match menu_scan {
                    Ok(None) => {
                        chain_trace["rung2_menu_expansion"] = json!({
                            "attempted": false,
                            "reason": "target did not own keyboard focus",
                        });
                    }
                    Ok(Some(Ok(report))) => {
                        chain_trace["rung2_menu_expansion"] = json!({
                            "attempted": true,
                            "status": accelerator_scan_status_name(report.status),
                            "scanned": report.scanned,
                            "menu_expansions": report.menu_expansions,
                        });
                        if report.status == AcceleratorScanStatus::Invoked {
                            return ToolResult::text(format!(
                                "✅ Pressed {key_display_for_result} on pid {raw_pid} via UIA \
                                 InvokePattern/TogglePattern after expanding a collapsed menu."
                            ))
                            .with_structured(json!({
                                "path": "uia_menu_expansion",
                                "transport": "uia",
                                "keys": full_keys,
                                "effect": "unverifiable",
                                "scan": chain_trace,
                            }));
                        }
                    }
                    Ok(Some(Err(AcceleratorInvokeError::Activation(error)))) => {
                        return ToolResult::error(format!(
                            "hotkey on a modern XAML / UWP target matched `{key_display_for_result}` \
                             after menu expansion, but activating that element failed: {error}. \
                             Nothing was retried through foreground input because the activation \
                             may already have had an effect."
                        ))
                        .with_structured(json!({
                            "code": "uia_activation_failed",
                            "effect": "unverifiable",
                            "path": "uia_menu_expansion",
                            "scan": chain_trace,
                        }));
                    }
                    Ok(Some(Err(AcceleratorInvokeError::Scan(error)))) => {
                        scan_incomplete = true;
                        chain_trace["rung2_menu_expansion"] = json!({
                            "attempted": true,
                            "status": "scan_failed",
                            "error": error.to_string(),
                        });
                    }
                    Err(error) => {
                        return ToolResult::error(format!(
                            "hotkey UIA menu-expansion task failed: {error}"
                        ));
                    }
                }
            } else {
                chain_trace["rung2_menu_expansion"] = json!({
                    "attempted": false,
                    "reason": "initial UIA scan did not complete",
                });
            }

            if scan_incomplete {
                return ToolResult::error(format!(
                    "hotkey on a modern XAML / UWP target (pid {raw_pid}, hwnd {hwnd}) \
                     could not complete its UIA accelerator scan for `{key_display_for_result}`. \
                     Foreground fallback was not used: a timed-out scan may still have an \
                     activation in flight, so replaying the chord could double-fire it. \
                     Inspect the app with get_window_state before deciding whether to retry."
                ))
                .with_structured(json!({
                    "code": "uia_scan_incomplete",
                    "effect": "unverifiable",
                    "path": "uia_accelerator",
                    "scan": chain_trace,
                    "retryable": false,
                }));
            }
            let Some(foreground_opt_in) = xaml_foreground_after_completed_scan(
                scan_incomplete,
                delivery,
                allow_foreground_fallback,
            ) else {
                let next_call = json!({
                    "tool": "hotkey",
                    "arguments": {
                        "pid": raw_pid,
                        "window_id": hwnd,
                        "keys": full_keys,
                        "allow_foreground_fallback": true,
                    }
                });
                return ToolResult::error(format!(
                    "hotkey on a modern XAML / UWP target (pid {raw_pid}, hwnd {hwnd}) \
                     could not activate a UIA AcceleratorKey or `(Ctrl+X)`-style name hint \
                     matching `{key_display_for_result}` after the bounded background chain \
                     (see structured `scan`). PostMessage WM_KEYDOWN/UP is ignored by this \
                     target's input pipeline, and no focus was borrowed because this call did \
                     not opt in. Retry with `allow_foreground_fallback:true` (or explicitly \
                     with delivery_mode:\"foreground\"); the driver will restore the prior \
                     foreground window and report how long focus was borrowed."
                ))
                .with_structured(json!({
                    "code": "xaml_accelerator_not_found",
                    "effect": "refused",
                    "path": "uia_accelerator",
                    "scan": chain_trace,
                    "next_call": next_call,
                    "suggestion": "Retry with allow_foreground_fallback:true or delivery_mode:\"foreground\".",
                }));
            };

            // Rung 3: explicit, per-call foreground delivery. The foreground
            // primitive itself confirms the exact HWND, waits for the target to
            // drain the input, and restores the previous foreground window.
            let focus_target = elem_idx.map(|idx| {
                let point = admitted.as_ref().map(|element| element.center);
                (idx, point)
            });
            let send_result = tokio::task::spawn_blocking({
                let admitted = admitted.clone();
                move || {
                    let _admission = &admitted;
                    let modifiers: Vec<&str> = mods.iter().map(String::as_str).collect();
                    crate::input::send_key_synthesized_after_focus(hwnd, &key, &modifiers, || {
                        if let Some((idx, point)) = focus_target {
                            focus_cached_element_for_foreground(&admitted, hwnd, idx, point)?;
                        }
                        Ok(())
                    })
                }
            })
            .await;
            return match send_result {
                Ok(Ok(report)) => {
                    if report.borrowed && !report.previous_foreground_restored {
                        ToolResult::error(format!(
                            "Sent {key_display_for_result} on pid {raw_pid} via foreground \
                             SendInput fallback, but restoration of the previous foreground \
                             window could not be confirmed. Do not retry blindly; inspect \
                             the foreground state first."
                        ))
                        .with_structured(json!({
                            "code": "foreground_restore_unconfirmed",
                            "effect": "unverifiable",
                            "path": "SendInput",
                            "scan": chain_trace,
                            "foreground_opt_in": foreground_opt_in,
                            "focus": report.structured_fields(),
                        }))
                    } else {
                        ToolResult::text(format!(
                            "✅ Pressed {key_display_for_result} on pid {raw_pid} via SendInput \
                             foreground fallback ({foreground_opt_in}). {}",
                            report.sentence()
                        ))
                        .with_structured(json!({
                            "path": "SendInput",
                            "transport": "native_api",
                            "keys": full_keys,
                            "effect": "unverifiable",
                            "scan": chain_trace,
                            "foreground_opt_in": foreground_opt_in,
                            "focus": report.structured_fields(),
                            "focus_borrowed": report.borrowed,
                            "focus_borrowed_ms": report.duration_ms,
                            "foreground_restored": report.previous_foreground_restored,
                        }))
                    }
                }
                Ok(Err(error)) => crate::typing_turn::foreground_input_error(error),
                Err(error) => ToolResult::error(format!("hotkey foreground task failed: {error}")),
            };
        }

        // Non-XAML target. Two delivery routes remain:
        //   1. PostMessage WM_KEYDOWN/UP — no foreground swap. Plain keys are
        //      safe this way, but many accelerator consumers cannot observe a
        //      posted modifier chord as a real system chord.
        //   2. SendInput synthesized hotkey — pushes events onto the system
        //      input queue. This is required for Chromium modifier chords and
        //      TranslateAccelerator-style Win32 apps, but it may need a brief
        //      foreground swap. It is used only for explicit foreground delivery
        //      or a preferred-background call that opted into the fallback.
        //
        // Strict background therefore refuses drop-prone modifier combos before
        // any focus click instead of pretending PostMessage is reliable.
        // delivery_mode:"foreground" — explicit SendInput swap (the path that
        // unblocks TranslateAccelerator-style apps). A Background call that
        // reaches here without the per-call fallback opt-in means the key combo
        // is NOT silently dropped on this target, so it stays on PostMessage and
        // the no-foreground contract holds. With allow_foreground_fallback:true,
        // only the unavailable-combo branch escalates.
        // Foreground is an explicit request for system-queue delivery. This is
        // still required after a PX focus click: PostMessage does not update
        // global modifier state, so Chromium never observes Ctrl+Shift+H as a
        // chord even though the renderer control is focused.
        let use_send_input = delivery == DeliveryMode::Foreground || foreground_fallback;
        let focus_target = elem_idx.map(|idx| {
            let point = admitted.as_ref().map(|element| element.center);
            (idx, point)
        });
        let result = tokio::task::spawn_blocking({
            let admitted = admitted.clone();
            move || {
                let _admission = &admitted;
                let m: Vec<&str> = mods.iter().map(String::as_str).collect();
                if use_send_input {
                    crate::input::send_key_synthesized_after_focus(hwnd, &key, &m, || {
                        if let Some((idx, point)) = focus_target {
                            focus_cached_element_for_foreground(&admitted, hwnd, idx, point)?;
                        }
                        Ok(())
                    })
                    .map(|report| (true, Some(report)))
                } else {
                    crate::input::post_key(hwnd, &key, &m).map(|()| (false, None))
                }
            }
        })
        .await;
        let path = if use_send_input {
            "SendInput"
        } else {
            "PostMessage"
        };
        match result {
            Ok(Ok((_used_send_input, focus_report))) => {
                let mut structured = json!({
                    "path": path,
                    "keys": full_keys,
                    "effect": "unverifiable",
                    "foreground_fallback": foreground_fallback,
                });
                let suffix = if let Some(report) = focus_report {
                    structured["focus"] = report.structured_fields();
                    format!(" {}", report.sentence())
                } else {
                    String::new()
                };
                ToolResult::text(format!(
                    "✅ Pressed {key_display} on pid {raw_pid} via {path} ({}).{suffix}",
                    if foreground_fallback {
                        "allow_foreground_fallback"
                    } else if use_send_input {
                        "delivery_mode:foreground"
                    } else {
                        "Win32 target"
                    }
                ))
                .with_structured(structured)
            }
            Ok(Err(e)) => crate::typing_turn::foreground_input_error(e),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{legacy_foreground_fallback, xaml_foreground_after_completed_scan, xaml_foreground_opt_in};
    use crate::input::delivery::DeliveryMode;

    #[test]
    fn xaml_foreground_fallback_requires_per_call_opt_in() {
        assert_eq!(
            xaml_foreground_opt_in(DeliveryMode::Foreground, false),
            Some("delivery_mode")
        );
        assert_eq!(
            xaml_foreground_opt_in(DeliveryMode::BackgroundPreferred, true),
            Some("allow_foreground_fallback")
        );
        for (mode, allow) in [
            (DeliveryMode::BackgroundPreferred, false),
            (DeliveryMode::BackgroundStrict, false),
            (DeliveryMode::BackgroundStrict, true),
        ] {
            assert_eq!(
                xaml_foreground_opt_in(mode, allow),
                None,
                "{mode:?}/{allow}"
            );
        }
    }

    #[test]
    fn legacy_fallback_requires_preferred_background_and_per_call_opt_in() {
        for mode in [
            DeliveryMode::Foreground,
            DeliveryMode::BackgroundPreferred,
            DeliveryMode::BackgroundStrict,
        ] {
            assert!(!legacy_foreground_fallback(mode, false, true), "{mode:?}");
            assert!(!legacy_foreground_fallback(mode, true, false), "{mode:?}");
        }
        assert!(legacy_foreground_fallback(
            DeliveryMode::BackgroundPreferred,
            true,
            true
        ));
        assert!(!legacy_foreground_fallback(
            DeliveryMode::Foreground,
            true,
            true
        ));
        assert!(!legacy_foreground_fallback(
            DeliveryMode::BackgroundStrict,
            true,
            true
        ));
    }

    #[test]
    fn an_incomplete_uia_scan_never_falls_through_to_foreground() {
        for mode in [
            DeliveryMode::Foreground,
            DeliveryMode::BackgroundPreferred,
            DeliveryMode::BackgroundStrict,
        ] {
            assert_eq!(
                xaml_foreground_after_completed_scan(true, mode, true),
                None,
                "{mode:?}"
            );
        }
        assert_eq!(
            xaml_foreground_after_completed_scan(false, DeliveryMode::BackgroundPreferred, true),
            Some("allow_foreground_fallback")
        );
    }
}


#[cfg(test)]
mod visual_verify_schema_tests {
    use cua_driver_core::tool::Tool;
    #[test]
    fn hotkey_visual_verify_schema_is_advertised() {
        let tool = super::HotkeyTool { state: super::ToolState::new(None) };
        assert_eq!(tool.def().input_schema["properties"]["visual_verify"]["type"], "boolean");
    }
}
