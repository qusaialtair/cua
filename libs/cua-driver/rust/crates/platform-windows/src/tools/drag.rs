// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::{ClickButton, DragInput};
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{Value, json};
use std::sync::Arc;

use super::impl_::{
    ToolState, bitmap_to_screen, overlay_glide_to, pin_overlay_above, resolve_cursor_key,
    restore_foreground_polling_best_effort, screenshot_scale, winui3_background_gesture,
};

fn invalid_drag_path(message: impl Into<String>) -> ToolResult {
    ToolResult::error(message.into()).with_structured(json!({
        "code": "invalid_arguments",
        "effect": "refused",
    }))
}

/// Normalize the Windows polyline extension before the typed DragInput
/// projection sees the call. `path` is complete and ordered, in the same
/// coordinate frame as from/to. Missing endpoints are inserted so legacy
/// endpoint parsing remains unchanged.
fn normalize_drag_args(
    mut args: Value,
) -> std::result::Result<(Value, Option<Vec<(f64, f64)>>), ToolResult> {
    let Some(path_value) = args.get("path").cloned() else {
        return Ok((args, None));
    };
    let Some(items) = path_value.as_array() else {
        return Err(invalid_drag_path(
            "drag path must be an array of at least two {x,y} points",
        ));
    };
    if !(2..=64).contains(&items.len()) {
        return Err(invalid_drag_path(
            "drag path must contain between 2 and 64 points",
        ));
    }
    let mut path = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return Err(invalid_drag_path(format!(
                "drag path point {index} must be an object with numeric x and y fields"
            )));
        };
        if object.len() != 2 {
            return Err(invalid_drag_path(format!(
                "drag path point {index} must contain only x and y"
            )));
        }
        let (Some(x), Some(y)) = (
            object.get("x").and_then(Value::as_f64),
            object.get("y").and_then(Value::as_f64),
        ) else {
            return Err(invalid_drag_path(format!(
                "drag path point {index} must contain numeric x and y"
            )));
        };
        if !x.is_finite() || !y.is_finite() {
            return Err(invalid_drag_path(format!(
                "drag path point {index} coordinates must be finite"
            )));
        }
        path.push((x, y));
    }

    let endpoint = |key: &str| args.get(key).and_then(Value::as_f64);
    let endpoints = [
        endpoint("from_x"),
        endpoint("from_y"),
        endpoint("to_x"),
        endpoint("to_y"),
    ];
    let present = endpoints.iter().filter(|value| value.is_some()).count();
    if present != 0 && present != 4 {
        return Err(invalid_drag_path(
            "when any drag endpoint is provided, from_x/from_y/to_x/to_y are all required",
        ));
    }
    if present == 4 {
        let (fx, fy, tx, ty) = (
            endpoints[0].expect("checked present"),
            endpoints[1].expect("checked present"),
            endpoints[2].expect("checked present"),
            endpoints[3].expect("checked present"),
        );
        let first = path[0];
        let last = *path.last().expect("path length checked");
        let close = |a: f64, b: f64| (a - b).abs() <= 0.75;
        if !close(fx, first.0) || !close(fy, first.1) || !close(tx, last.0) || !close(ty, last.1) {
            return Err(invalid_drag_path(
                "drag endpoints must match the first and last path points when both are provided",
            ));
        }
    }
    if let Some(object) = args.as_object_mut() {
        object.remove("path");
        if present == 0 {
            let first = path[0];
            let last = *path.last().expect("path length checked");
            object.insert("from_x".into(), json!(first.0));
            object.insert("from_y".into(), json!(first.1));
            object.insert("to_x".into(), json!(last.0));
            object.insert("to_y".into(), json!(last.1));
        }
    }
    Ok((args, Some(path)))
}

async fn track_overlay_drag_path(
    key: String,
    points: Vec<(f64, f64)>,
    duration_ms: u64,
    steps: usize,
) {
    if key.is_empty() || !crate::overlay::is_enabled(&key) || points.len() < 2 {
        return;
    }
    let integer_path: Vec<(i32, i32)> = points
        .iter()
        .map(|(x, y)| (x.round() as i32, y.round() as i32))
        .collect();
    let samples = crate::input::path::sample_polyline(&integer_path, steps);
    crate::overlay::send_command(
        key.clone(),
        cursor_overlay::OverlayCommand::SetPressed(true),
    );
    crate::overlay::send_command(
        key.clone(),
        cursor_overlay::track_pointer_command(points[0].0, points[0].1),
    );
    let step_delay = std::time::Duration::from_millis(duration_ms / samples.len().max(1) as u64);
    for (index, (x, y)) in samples.iter().enumerate() {
        crate::overlay::send_command(
            key.clone(),
            cursor_overlay::track_pointer_command(f64::from(*x), f64::from(*y)),
        );
        if index + 1 < samples.len() && !step_delay.is_zero() {
            tokio::time::sleep(step_delay).await;
        }
    }
    crate::overlay::send_command(key, cursor_overlay::OverlayCommand::SetPressed(false));
}

// ── drag ─────────────────────────────────────────────────────────────────────

pub struct DragTool {
    pub(crate) state: Arc<ToolState>,
}

static DRAG_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for DragTool {
    fn def(&self) -> &ToolDef {
        DRAG_DEF.get_or_init(|| ToolDef {
            name: "drag".into(),
            description: "Press-drag-release gesture from (from_x, from_y) to (to_x, to_y), or along a complete ordered `path` polyline, in window-local screenshot pixels. \
                          duration_ms (default 500) is the wall-clock budget; steps (default 20) interpolates intermediate \
                          WM_MOUSEMOVE events along the path. Background delivery does not steal focus; delivery_mode:\"foreground\" \
                          activates the target and refuses with foreground_unavailable, sending nothing, when another window still \
                          covers the start point. After a zoom call, pass from_zoom=true. \
                          Drags that start on a window caption / title bar or resize border (i.e. moving or resizing the \
                          window itself) cannot be delivered in the background — the OS move/resize loop needs real pointer \
                          input — so they return background_unavailable; re-issue those with delivery_mode:\"foreground\". \
                          `modifier` holds keys from press to release in delivery_mode:\"foreground\" and scope:\"desktop\" via \
                          SendInput. Background drags with modifiers return background_unavailable because posted messages and \
                          pen injection cannot carry live modifier-key state. When delivery_mode is omitted, \
                          allow_foreground_fallback:true permits this one call to use the foreground SendInput rung after \
                          the driver determines that no background route can deliver the stroke.".into(),
            input_schema: json!({"type":"object","anyOf":[{"required":["from_x","from_y","to_x","to_y"]},{"required":["path"]}],"properties":{
                "session": cua_driver_core::tool_schema::session_schema(),
                "scope":{"type":"string","enum":["window","desktop"],"description":"Use desktop with no pid/window_id for screen-absolute coordinates."},
                "pid":{"type":"integer","description":"Target process ID."},
                "window_id":{"type":"integer","description":"Target window handle (HWND). Optional — driver picks frontmost window of pid when omitted."},
                "from_x":{"type":"number","description":"Drag-start X in window-local screenshot pixels."},
                "from_y":{"type":"number","description":"Drag-start Y in window-local screenshot pixels."},
                "to_x":{"type":"number","description":"Drag-end X in window-local screenshot pixels."},
                "to_y":{"type":"number","description":"Drag-end Y in window-local screenshot pixels."},
                "path":{"type":"array","minItems":2,"maxItems":64,"description":"Optional complete ordered polyline including its start and end points. Points use the same coordinate frame as from/to. When endpoints are also provided they must match the first and last path points. Windows Cua+ extension.","items":{"type":"object","required":["x","y"],"properties":{"x":{"type":"number"},"y":{"type":"number"}},"additionalProperties":false}},
                "duration_ms":{"type":"integer","minimum":0,"maximum":10000,"description":"Wall-clock duration of drag path. Default: 500."},
                "steps":{"type":"integer","minimum":1,"maximum":200,"description":"Number of intermediate WM_MOUSEMOVE events. Default: 20."},
                "modifier": cua_driver_core::tool_schema::modifier_schema(),
                "button": cua_driver_core::tool_schema::button_schema(),
                "from_zoom":{"type":"boolean","description":"When true, coordinates are in the last zoom image for this pid."},
                "delivery_mode": crate::input::delivery::delivery_mode_schema(),
                "allow_foreground_fallback": cua_driver_core::tool_schema::allow_foreground_fallback_schema()
            },"additionalProperties":false}),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }
    async fn invoke(&self, args: Value) -> ToolResult {
        use crate::input::delivery::{DeliveryMode, EventKind};
        use cua_driver_core::tool_args::ArgsExt;
        let (args, path_local) = match normalize_drag_args(args) {
            Ok(normalized) => normalized,
            Err(error) => return error,
        };
        let mut path_local = path_local;
        let cursor_key = resolve_cursor_key(&args);
        if args.get("scope").and_then(Value::as_str) == Some("desktop")
            && args.get("pid").is_none()
            && args.get("window_id").is_none()
        {
            let input = match parse_typed_projection::<DragInput>("drag", &args) {
                Ok(input) => input,
                Err(error) => return error,
            };
            let from_x = input.from_x as i32;
            let from_y = input.from_y as i32;
            let to_x = input.to_x as i32;
            let to_y = input.to_y as i32;
            let duration_ms = input.duration_ms.unwrap_or(500);
            let steps = input.steps.unwrap_or(20) as usize;
            let button = input.button.unwrap_or(ClickButton::Left).as_str();
            let modifiers = input.modifier.unwrap_or_default();
            let hwnd = match crate::input::mouse::foreground_window() {
                Ok(hwnd) => hwnd,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            let screen_path: Vec<(i32, i32)> = path_local.as_ref().map_or_else(
                || vec![(from_x, from_y), (to_x, to_y)],
                |path| {
                    path.iter()
                        .map(|(x, y)| (x.round() as i32, y.round() as i32))
                        .collect()
                },
            );
            let overlay_path: Vec<(f64, f64)> = screen_path
                .iter()
                .map(|(x, y)| (f64::from(*x), f64::from(*y)))
                .collect();
            let native_drag = tokio::task::spawn_blocking(move || {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::mouse::send_drag_path_synthesized(
                    hwnd,
                    &screen_path,
                    duration_ms,
                    steps,
                    button,
                    &modifier_refs,
                )
            });
            let visual_drag =
                track_overlay_drag_path(cursor_key.clone(), overlay_path, duration_ms, steps);
            let (native_drag, ()) = tokio::join!(native_drag, visual_drag);
            return match native_drag {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Dragged from ({from_x}, {from_y}) to ({to_x}, {to_y}) (scope:desktop)."
                ))
                .with_structured(json!({
                    "scope": "desktop", "path": "SendInput",
                    "from": {"x": from_x, "y": from_y}, "to": {"x": to_x, "y": to_y},
                    "effect": "unverifiable"
                })),
                Ok(Err(error)) => ToolResult::error(error.to_string()),
                Err(error) => ToolResult::error(format!("desktop drag task failed: {error}")),
            };
        }
        // Swift error wording 1:1.
        let raw_pid = match args.get("pid").and_then(|v| v.as_i64()) {
            Some(p) => p,
            None => return ToolResult::error("Missing required integer field pid."),
        };
        let pid = raw_pid as u32;
        let delivery = DeliveryMode::from_args(&args);
        let allow_foreground_fallback =
            match crate::input::delivery::allow_foreground_fallback_opt_in(&args, delivery) {
                Ok(allow) => allow,
                Err(error) => return error,
            };
        let modifiers: Vec<String> = args.str_array("modifier");
        let mut foreground_fallback = false;
        if !modifiers.is_empty() && delivery != DeliveryMode::Foreground {
            if allow_foreground_fallback {
                // Posted messages and pen injection cannot carry live key state, so the
                // background chain is exhausted before input starts. The explicit per-call
                // opt-in may use the foreground rung without a pointless verified no-op.
                foreground_fallback = true;
            } else {
                return ToolResult::error(
                    "drag modifiers require delivery_mode:\"foreground\" on Windows; posted \
                     messages and pen injection cannot carry live modifier-key state",
                )
                .with_structured(json!({
                    "code": "background_unavailable",
                    "effect": "refused",
                    "escalation": {
                        "recommended": "foreground",
                        "reason": "Windows modifier drags require SendInput so the target observes live modifier state"
                    }
                }));
            }
        }

        // Accepts numeric JSON as either float or integer — coerce both to f64.
        let coerce = |key: &str| -> Option<f64> {
            args.opt_f64(key)
                .or_else(|| args.opt_i64(key).map(|i| i as f64))
        };
        let from_x_opt = coerce("from_x");
        let from_y_opt = coerce("from_y");
        let to_x_opt = coerce("to_x");
        let to_y_opt = coerce("to_y");
        let (mut from_x, mut from_y, mut to_x, mut to_y) =
            match (from_x_opt, from_y_opt, to_x_opt, to_y_opt) {
                (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
                _ => {
                    return ToolResult::error(
                        "from_x, from_y, to_x, and to_y are all required (window-local pixels).",
                    );
                }
            };

        let hwnd_opt = args.opt_u64("window_id");
        let duration_ms = args.u64_or("duration_ms", 500);
        let steps = args.u64_or("steps", 20) as usize;
        let button = args.str_or("button", "left");
        let from_zoom = args.bool_or("from_zoom", false);

        if from_zoom {
            match self.state.zoom_context(&args, pid, hwnd_opt) {
                Ok(ctx) => {
                    let (wx, wy) = ctx.zoom_to_window(from_x, from_y);
                    let (wx2, wy2) = ctx.zoom_to_window(to_x, to_y);
                    from_x = wx;
                    from_y = wy;
                    to_x = wx2;
                    to_y = wy2;
                    if let Some(path) = path_local.as_mut() {
                        for point in path.iter_mut() {
                            *point = ctx.zoom_to_window(point.0, point.1);
                        }
                    }
                }
                Err(refusal) => return refusal,
            }
        } else {
            let ratio = match screenshot_scale(&self.state, &args, pid, hwnd_opt) {
                Ok(ratio) => ratio,
                Err(refusal) => return refusal,
            };
            from_x *= ratio;
            from_y *= ratio;
            to_x *= ratio;
            to_y *= ratio;
            if let Some(path) = path_local.as_mut() {
                for point in path.iter_mut() {
                    point.0 *= ratio;
                    point.1 *= ratio;
                }
            }
        }

        let hwnd = match hwnd_opt {
            Some(h) => h,
            None => {
                let windows =
                    tokio::task::spawn_blocking(move || crate::win32::list_windows(Some(pid)))
                        .await
                        .unwrap_or_default();
                match windows.first() {
                    Some(w) => w.hwnd,
                    None => {
                        return ToolResult::error(format!(
                            "No windows found for pid {pid}. Provide window_id."
                        ));
                    }
                }
            }
        };

        // Compute screen-coord endpoints. Same correction as the click
        // tools — bitmap pixels are anchored to the DWM-frame top-left,
        // not the client area top-left (see `bitmap_to_screen` doc).
        let (sx_from, sy_from) = bitmap_to_screen(hwnd, from_x as i32, from_y as i32);
        let (sx_to, sy_to) = bitmap_to_screen(hwnd, to_x as i32, to_y as i32);
        let screen_path: Vec<(i32, i32)> = path_local.as_ref().map_or_else(
            || vec![(sx_from, sy_from), (sx_to, sy_to)],
            |path| {
                path.iter()
                    .map(|(x, y)| bitmap_to_screen(hwnd, x.round() as i32, y.round() as i32))
                    .collect()
            },
        );
        let overlay_path: Vec<(f64, f64)> = screen_path
            .iter()
            .map(|(x, y)| (f64::from(*x), f64::from(*y)))
            .collect();

        // delivery_mode:"background" on WinUI3 / composition-hosted XAML: a
        // pointer drag can't both land and hold the contract — the content
        // island only consumes real system-queue pointer input (which the
        // pen/touch injector delivers but at the cost of click-activating the
        // frame: 8/8 foreground steals) and ignores posted WM_* drag messages;
        // UIA has no drag analogue. Windows 11 Paint is one of these targets
        // even though its top-level class is MSPaintApp rather than
        // WinUIDesktopWin32WindowClass, so detect the composition input island
        // structurally. With an explicit per-call opt-in, use the foreground
        // rung immediately instead of returning after a known no-op; strict
        // background still returns the structured error.
        let composition_xaml_drag_target = if delivery.is_background() {
            tokio::task::spawn_blocking(move || {
                crate::input::delivery::is_winui3_target_window(hwnd)
                    || crate::input::delivery::has_composition_input_island(hwnd)
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        if delivery.is_background() && composition_xaml_drag_target {
            if allow_foreground_fallback {
                foreground_fallback = true;
            } else {
                if let Some(r) = winui3_background_gesture(&None, pid, hwnd, None, 1, &button).await
                {
                    return r;
                }
                return crate::input::delivery::background_unavailable_error_with_cause(
                    hwnd,
                    EventKind::MouseMove,
                    "the target hosts a XAML composition input island that only consumes \
                     real system-queue pointer input; posted drag messages are accepted \
                     but never become a canvas stroke. Retry with delivery_mode:\"foreground\" \
                     or allow_foreground_fallback:true.",
                );
            }
        }

        // delivery_mode:"background" — if a PostMessage drag would silently drop
        // (Chromium/WPF/GTK canvas content reads mouse from the system input
        // queue, not the per-window queue), fall back to coordinate-routed
        // synthetic-pen drag injection instead of refusing. No foreground swap,
        // no cursor move; the target is held non-activatable + cloaked for the
        // stroke (mirrors the click pen path).
        if delivery.is_background()
            && crate::input::delivery::would_be_silently_dropped(hwnd, EventKind::MouseMove)
        {
            let target = hwnd;
            let btn = button.clone();
            pin_overlay_above(&cursor_key, hwnd);
            overlay_glide_to(&cursor_key, sx_from as f64, sy_from as f64).await;
            crate::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::ClickPulse {
                    x: sx_from as f64,
                    y: sy_from as f64,
                },
            );
            let inject_path = screen_path.clone();
            let inj = tokio::task::spawn_blocking(move || {
                crate::input::inject::inject_drag_path_screen(
                    target,
                    &inject_path,
                    steps.max(8),
                    &btn,
                )
            });
            let visual_drag = track_overlay_drag_path(
                cursor_key.clone(),
                overlay_path.clone(),
                duration_ms,
                steps,
            );
            let (inj, ()) = tokio::join!(inj, visual_drag);
            return match inj {
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Sent drag via synthetic-pen injection on pid {raw_pid} \
                         from screen ({sx_from},{sy_from}) → ({sx_to},{sy_to}) \
                         (delivery_mode:background, PostMessage would have been dropped)."
                )),
                Ok(Err(e)) => crate::input::delivery::background_injection_error(
                    hwnd,
                    EventKind::MouseMove,
                    &e,
                ),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }
        // delivery_mode:"foreground" — SendInput-based drag. Required for WPF
        // Slider thumbs (and any framework that polls GetKeyState during
        // its drag handler — PostMessage doesn't update per-thread input
        // state, so those targets see a button-up world during the drag
        // and never start tracking). Like the foreground click, it activates
        // the target and refuses rather than drag in a window that covers it.
        if delivery == DeliveryMode::Foreground || foreground_fallback {
            let btn_fg = button.clone();
            pin_overlay_above(&cursor_key, hwnd);
            let prev_fg_addr = unsafe {
                windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as usize
            };
            let send_path = screen_path.clone();
            let send_result = tokio::task::spawn_blocking(move || {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::mouse::send_drag_path_synthesized_active(
                    hwnd,
                    &send_path,
                    duration_ms,
                    steps,
                    &btn_fg,
                    &modifier_refs,
                )
            });
            let visual_drag = track_overlay_drag_path(
                cursor_key.clone(),
                overlay_path.clone(),
                duration_ms,
                steps,
            );
            let (send_result, ()) = tokio::join!(send_result, visual_drag);
            tokio::spawn(restore_foreground_polling_best_effort(prev_fg_addr, pid));
            let button_suffix = if button == "left" {
                String::new()
            } else {
                format!(" ({} button)", button)
            };
            return match send_result {
                Ok(Ok(())) => {
                    let delivery_outcome = if foreground_fallback {
                        "foreground_fallback"
                    } else {
                        "foreground"
                    };
                    ToolResult::text(format!(
                        "✅ Sent drag{button_suffix} via SendInput on pid {raw_pid} \
                         from screen ({sx_from},{sy_from}) → ({sx_to},{sy_to}) \
                         in {duration_ms}ms / {steps} steps (delivery_mode:{delivery_outcome})."
                    ))
                    .with_structured(json!({
                        "path": "SendInput",
                        "delivery_mode": delivery_outcome,
                        "foreground_fallback": foreground_fallback,
                        "composition_xaml_drag_target": composition_xaml_drag_target,
                        "effect": "unverifiable",
                        "from": {"x": sx_from, "y": sy_from},
                        "to": {"x": sx_to, "y": sy_to},
                    }))
                }
                Ok(Err(e)) => {
                    let message = e.to_string();
                    if message.starts_with("foreground_unavailable:") {
                        // Nothing was sent; give callers the structured code
                        // and its recovery hint rather than bare text.
                        ToolResult::error(message).with_structured(json!({
                            "code": "foreground_unavailable",
                            "effect": "refused",
                            "pid": raw_pid,
                            "window_id": hwnd,
                        }))
                    } else {
                        ToolResult::error(message)
                    }
                }
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Background posted-message drags cannot move or resize a top-level
        // window: a caption/border drag is handled by the OS's interactive
        // move/resize modal loop, which only real pointer input can drive —
        // the posted WM_MOUSEMOVE stream is discarded and the "success" is a
        // verified no-op. Hit-test the start point and refuse with the
        // structured background_unavailable error so callers escalate to
        // delivery_mode:"foreground" per the documented ladder instead of
        // trusting a drag that did nothing.
        let nc_hit = tokio::task::spawn_blocking(move || {
            crate::input::mouse::non_client_move_resize_hit(hwnd, sx_from, sy_from)
        })
        .await
        .ok()
        .flatten();
        if let Some(region) = nc_hit {
            return crate::input::delivery::background_unavailable_error_with_cause(
                hwnd,
                EventKind::MouseMove,
                format!(
                    "the drag starts on the window's {region} (WM_NCHITTEST), and moving \
                     or resizing a top-level window requires the OS interactive \
                     move/resize loop, which posted mouse messages cannot drive. \
                     Re-issue the same drag with delivery_mode:\"foreground\"."
                ),
            );
        }

        // Pin the agent-cursor overlay above the drag target so the synthetic
        // cursor stays sandwiched at z+1 of the dragged window for the full
        // path. Drag stays within a single HWND, so one pin at the start is
        // sufficient — the 80 ms z-order tick keeps it asserted thereafter.
        pin_overlay_above(&cursor_key, hwnd);

        // Move the agent cursor to the drag-start, show the press state, and
        // track the same interpolated step count and duration while the
        // posted-message drag runs.
        overlay_glide_to(&cursor_key, sx_from as f64, sy_from as f64).await;
        crate::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::ClickPulse {
                x: sx_from as f64,
                y: sy_from as f64,
            },
        );

        let button_c = button.clone();
        let post_path = screen_path.clone();
        let result = tokio::task::spawn_blocking(move || {
            // Screen-coord, deepest-child variant: routes the gesture to the
            // child control under the start point (e.g. a WinForms Panel),
            // not the top-level frame that would ignore it.
            crate::input::mouse::post_drag_path_screen(
                hwnd,
                &post_path,
                duration_ms,
                steps,
                &button_c,
            )
        });
        let visual_drag =
            track_overlay_drag_path(cursor_key.clone(), overlay_path.clone(), duration_ms, steps);
        let (result, ()) = tokio::join!(result, visual_drag);

        match result {
            Ok(Ok(())) => {
                // Match Swift's text format verbatim.
                let button_suffix = if button == "left" {
                    String::new()
                } else {
                    format!(" ({} button)", button)
                };
                ToolResult::text(format!(
                    "✅ Posted drag{button_suffix} to pid {raw_pid} \
                     from window-pixel ({}, {}) → ({}, {}), \
                     screen ({sx_from}, {sy_from}) → ({sx_to}, {sy_to}) \
                     in {duration_ms}ms / {steps} steps.",
                    from_x as i32, from_y as i32, to_x as i32, to_y as i32,
                ))
            }
            Ok(Err(e)) => ToolResult::error(e.to_string()),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

#[cfg(test)]
mod drag_modifier_tests {
    use super::{DragTool, normalize_drag_args};
    use cua_driver_core::tool::Tool;
    use serde_json::json;

    // A background drag posts mouse messages or injects pen input, neither of
    // which carries live modifier-key state. The refusal comes before any window
    // lookup or input, so an unknown pid never reaches the OS.
    #[tokio::test]
    async fn background_drag_with_modifiers_is_refused_before_input() {
        let tool = DragTool {
            state: super::ToolState::new(None),
        };
        for delivery in [json!(null), json!("background")] {
            let mut args = json!({
                "pid": 0x7fff_fff0_i64,
                "from_x": 10, "from_y": 10, "to_x": 50, "to_y": 10,
                "modifier": ["ctrl"]
            });
            if !delivery.is_null() {
                args["delivery_mode"] = delivery;
            }
            let result = tool.invoke(args).await;
            assert_eq!(
                result.is_error,
                Some(true),
                "modified background drag was not refused"
            );
            let structured = result.structured_content.expect("structured refusal");
            assert_eq!(structured["code"], "background_unavailable");
            assert_eq!(structured["effect"], "refused");
            assert_eq!(structured["escalation"]["recommended"], "foreground");
        }
    }

    #[test]
    fn drag_schema_advertises_per_call_foreground_fallback_opt_in() {
        let tool = DragTool {
            state: super::ToolState::new(None),
        };
        let schema = &tool.def().input_schema;
        assert_eq!(
            schema["properties"]["allow_foreground_fallback"]["type"],
            "boolean"
        );
    }

    // With the per-call opt-in, a modifier drag may leave the always-impossible
    // background gate. The unknown pid then fails later during ordinary target
    // resolution; it must not fail with the modifier background_unavailable
    // refusal being tested above.
    #[tokio::test]
    async fn fallback_opt_in_lets_modifier_drag_past_the_background_gate() {
        let tool = DragTool {
            state: super::ToolState::new(None),
        };
        let result = tool
            .invoke(json!({
                "pid": 0x7fff_fff0_i64,
                "from_x": 10, "from_y": 10, "to_x": 50, "to_y": 10,
                "modifier": ["ctrl"],
                "allow_foreground_fallback": true
            }))
            .await;
        let code = result
            .structured_content
            .as_ref()
            .and_then(|structured| structured["code"].as_str());
        assert_ne!(code, Some("background_unavailable"));
    }

    #[test]
    fn drag_schema_advertises_polyline_path_extension() {
        let tool = DragTool {
            state: super::ToolState::new(None),
        };
        let schema = &tool.def().input_schema;
        assert_eq!(schema["properties"]["path"]["type"], "array");
        assert_eq!(schema["properties"]["path"]["minItems"], 2);
        assert_eq!(schema["properties"]["path"]["maxItems"], 64);
        assert!(schema["anyOf"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["required"]
                    .as_array()
                    .is_some_and(|required| required.iter().any(|key| key == "path"))
            })
        }));
    }

    #[test]
    fn path_only_drag_args_are_normalized_to_legacy_endpoints() {
        let (args, path) = normalize_drag_args(json!({
            "pid": 123,
            "path": [{"x": 10, "y": 20}, {"x": 30, "y": 80}, {"x": 90, "y": 20}]
        }))
        .expect("valid path");
        assert_eq!(args.get("path"), None);
        assert_eq!(args["from_x"], 10.0);
        assert_eq!(args["from_y"], 20.0);
        assert_eq!(args["to_x"], 90.0);
        assert_eq!(args["to_y"], 20.0);
        assert_eq!(
            path.expect("path preserved"),
            vec![(10.0, 20.0), (30.0, 80.0), (90.0, 20.0)]
        );
    }

    #[test]
    fn matching_explicit_endpoints_are_accepted_with_path() {
        let (_, path) = normalize_drag_args(json!({
            "from_x": 10, "from_y": 20, "to_x": 90, "to_y": 20,
            "path": [{"x": 10, "y": 20}, {"x": 30, "y": 80}, {"x": 90, "y": 20}]
        }))
        .expect("matching endpoints");
        assert_eq!(path.expect("path").len(), 3);
    }

    #[test]
    fn mismatched_explicit_endpoints_are_refused_before_input() {
        let error = normalize_drag_args(json!({
            "from_x": 10, "from_y": 20, "to_x": 91, "to_y": 20,
            "path": [{"x": 10, "y": 20}, {"x": 30, "y": 80}, {"x": 90, "y": 20}]
        }))
        .expect_err("mismatched endpoint must be invalid");
        assert_eq!(error.is_error, Some(true));
        assert_eq!(
            error.structured_content.expect("structured")["code"],
            "invalid_arguments"
        );
    }

    #[test]
    fn malformed_paths_are_refused_before_input() {
        for path in [
            json!([]),
            json!([{"x": 1, "y": 2}]),
            json!([{"x": 1, "y": 2}, {"x": 3}]),
            json!([{"x": 1, "y": 2}, {"x": 3, "y": 4, "z": 5}]),
        ] {
            let error = normalize_drag_args(json!({"path": path}))
                .expect_err("malformed path must be invalid");
            assert_eq!(error.is_error, Some(true));
        }
    }
}
