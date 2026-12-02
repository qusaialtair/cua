// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::{ClickButton, DragInput};
use cua_driver_core::{
    protocol::{Content, ToolResult},
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    bitmap_to_screen, overlay_sync_before_input, pin_overlay_above, resolve_cursor_key,
    restore_foreground_polling_best_effort, screenshot_scale, winui3_background_gesture, ToolState,
};

fn invalid_drag_path(message: impl Into<String>) -> ToolResult {
    ToolResult::error(message.into()).with_structured(json!({
        "code": "invalid_arguments",
        "effect": "refused",
    }))
}

type DragPoint = (f64, f64);
type DragStroke = Vec<DragPoint>;
type DragStrokes = Vec<DragStroke>;

fn parse_drag_points(value: &Value, label: &str) -> std::result::Result<DragStroke, ToolResult> {
    let Some(items) = value.as_array() else {
        return Err(invalid_drag_path(format!(
            "{label} must be an array of at least two {{x,y}} points"
        )));
    };
    if !(2..=64).contains(&items.len()) {
        return Err(invalid_drag_path(format!(
            "{label} must contain between 2 and 64 points"
        )));
    }
    let mut path = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return Err(invalid_drag_path(format!(
                "{label} point {index} must be an object with numeric x and y fields"
            )));
        };
        if object.len() != 2 {
            return Err(invalid_drag_path(format!(
                "{label} point {index} must contain only x and y"
            )));
        }
        let (Some(x), Some(y)) = (
            object.get("x").and_then(Value::as_f64),
            object.get("y").and_then(Value::as_f64),
        ) else {
            return Err(invalid_drag_path(format!(
                "{label} point {index} must contain numeric x and y"
            )));
        };
        if !x.is_finite() || !y.is_finite() {
            return Err(invalid_drag_path(format!(
                "{label} point {index} coordinates must be finite"
            )));
        }
        path.push((x, y));
    }
    Ok(path)
}

fn endpoint_values(args: &Value) -> [Option<f64>; 4] {
    let endpoint = |key: &str| args.get(key).and_then(Value::as_f64);
    [
        endpoint("from_x"),
        endpoint("from_y"),
        endpoint("to_x"),
        endpoint("to_y"),
    ]
}

/// Normalize the Windows polyline/multi-stroke extension before the typed
/// DragInput projection sees the call. `path` is one complete ordered
/// polyline; `strokes` is an ordered list of disconnected complete polylines.
/// Missing endpoints are inserted so legacy endpoint parsing remains unchanged.
fn normalize_drag_args(
    mut args: Value,
) -> std::result::Result<(Value, Option<DragStrokes>), ToolResult> {
    let has_path = args.get("path").is_some();
    let has_strokes = args.get("strokes").is_some();
    if has_path && has_strokes {
        return Err(invalid_drag_path(
            "drag path and strokes are alternative shapes; provide only one",
        ));
    }
    if !has_path && !has_strokes {
        return Ok((args, None));
    }

    let endpoints = endpoint_values(&args);
    let present = endpoints.iter().filter(|value| value.is_some()).count();

    let strokes: DragStrokes = if has_strokes {
        if present != 0 {
            return Err(invalid_drag_path(
                "drag endpoints must be omitted when strokes are provided; the outer endpoints are derived from the first and last strokes",
            ));
        }
        let Some(items) = args.get("strokes").and_then(Value::as_array) else {
            return Err(invalid_drag_path(
                "drag strokes must be an array of disconnected polylines",
            ));
        };
        if !(1..=16).contains(&items.len()) {
            return Err(invalid_drag_path(
                "drag strokes must contain between 1 and 16 disconnected polylines",
            ));
        }
        let mut strokes = Vec::with_capacity(items.len());
        let mut total_points = 0usize;
        for (index, item) in items.iter().enumerate() {
            let stroke = parse_drag_points(item, &format!("drag stroke {index}"))?;
            total_points += stroke.len();
            if total_points > 256 {
                return Err(invalid_drag_path(
                    "drag strokes must contain at most 256 total points",
                ));
            }
            strokes.push(stroke);
        }
        strokes
    } else {
        if present != 0 && present != 4 {
            return Err(invalid_drag_path(
                "when any drag endpoint is provided, from_x/from_y/to_x/to_y are all required",
            ));
        }
        let path = parse_drag_points(args.get("path").expect("has_path checked"), "drag path")?;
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
            if !close(fx, first.0)
                || !close(fy, first.1)
                || !close(tx, last.0)
                || !close(ty, last.1)
            {
                return Err(invalid_drag_path(
                    "drag endpoints must match the first and last path points when both are provided",
                ));
            }
        }
        vec![path]
    };

    let first = *strokes
        .first()
        .and_then(|stroke| stroke.first())
        .expect("at least one stroke");
    let last = *strokes
        .last()
        .and_then(|stroke| stroke.last())
        .expect("at least one stroke point");
    if let Some(object) = args.as_object_mut() {
        object.remove("path");
        object.remove("strokes");
        if present == 0 {
            object.insert("from_x".into(), json!(first.0));
            object.insert("from_y".into(), json!(first.1));
            object.insert("to_x".into(), json!(last.0));
            object.insert("to_y".into(), json!(last.1));
        }
    }
    Ok((args, Some(strokes)))
}

fn polyline_length(points: &[(i32, i32)]) -> f64 {
    points
        .windows(2)
        .map(|pair| {
            let dx = f64::from(pair[1].0 - pair[0].0);
            let dy = f64::from(pair[1].1 - pair[0].1);
            (dx * dx + dy * dy).sqrt()
        })
        .sum()
}

/// Split one total movement/time budget across strokes in proportion to
/// arc length. The cumulative rounding keeps the duration sum exact; step
/// counts have a minimum of one per stroke, so `steps` remains an approximate
/// budget just as interior vertices already are.
fn allocate_stroke_budget(strokes: &[Vec<(i32, i32)>], total: u64, minimum: u64) -> Vec<u64> {
    if strokes.is_empty() {
        return Vec::new();
    }
    let lengths: Vec<f64> = strokes
        .iter()
        .map(|stroke| polyline_length(stroke))
        .collect();
    let total_length: f64 = lengths.iter().sum();
    if total == 0 {
        return vec![minimum.min(total); strokes.len()];
    }
    if total_length <= f64::EPSILON {
        let base = total / strokes.len() as u64;
        let extra = total % strokes.len() as u64;
        return (0..strokes.len())
            .map(|index| (base + u64::from((index as u64) < extra)).max(minimum))
            .collect();
    }
    let mut out = Vec::with_capacity(strokes.len());
    let mut prior_target = 0u64;
    let mut cumulative = 0.0f64;
    for (index, length) in lengths.iter().enumerate() {
        cumulative += length;
        let target = if index + 1 == lengths.len() {
            total
        } else {
            (total as f64 * cumulative / total_length).round() as u64
        };
        out.push(target.saturating_sub(prior_target).max(minimum));
        prior_target = target;
    }
    out
}

fn stroke_budgets(
    strokes: &[Vec<(i32, i32)>],
    duration_ms: u64,
    steps: usize,
) -> (Vec<u64>, Vec<usize>) {
    let durations = allocate_stroke_budget(strokes, duration_ms, 0);
    let step_counts = allocate_stroke_budget(strokes, steps as u64, 1)
        .into_iter()
        .map(|count| count as usize)
        .collect();
    (durations, step_counts)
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

fn overlay_strokes_from_screen(strokes: &[Vec<(i32, i32)>]) -> Vec<Vec<(f64, f64)>> {
    strokes
        .iter()
        .map(|stroke| {
            stroke
                .iter()
                .map(|(x, y)| (f64::from(*x), f64::from(*y)))
                .collect()
        })
        .collect()
}

async fn track_overlay_drag_strokes(
    key: String,
    strokes: Vec<Vec<(f64, f64)>>,
    durations: Vec<u64>,
    step_counts: Vec<usize>,
) {
    for (index, stroke) in strokes.into_iter().enumerate() {
        track_overlay_drag_path(
            key.clone(),
            stroke,
            durations.get(index).copied().unwrap_or(0),
            step_counts.get(index).copied().unwrap_or(1),
        )
        .await;
    }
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
            description: "Press-drag-release gesture from (from_x, from_y) to (to_x, to_y), or along a complete ordered `path` polyline or ordered disconnected `strokes` polylines, in window-local screenshot pixels. \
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
                          the driver determines that no background route can deliver the stroke. \n                          Pass visual_verify:true to compare raw window captures before/after the drag and return bounded pixel and stroke-shape evidence in `visual_verification`.".into(),
            input_schema: json!({"type":"object","properties":{
                "session": cua_driver_core::tool_schema::session_schema(),
                "scope":{"type":"string","enum":["window","desktop"],"description":"Use desktop with no pid/window_id for screen-absolute coordinates."},
                "pid":{"type":"integer","description":"Target process ID."},
                "window_id":{"type":"integer","description":"Target window handle (HWND). Optional — driver picks frontmost window of pid when omitted."},
                "from_x":{"type":"number","description":"Drag-start X in window-local screenshot pixels."},
                "from_y":{"type":"number","description":"Drag-start Y in window-local screenshot pixels."},
                "to_x":{"type":"number","description":"Drag-end X in window-local screenshot pixels."},
                "to_y":{"type":"number","description":"Drag-end Y in window-local screenshot pixels."},
                "path":{"type":"array","minItems":2,"maxItems":64,"description":"Optional complete ordered polyline including its start and end points. Points use the same coordinate frame as from/to. When endpoints are also provided they must match the first and last path points. Windows Cua+ extension.","items":{"type":"object","required":["x","y"],"properties":{"x":{"type":"number"},"y":{"type":"number"}},"additionalProperties":false}},
                "strokes":{"type":"array","minItems":1,"maxItems":16,"description":"Optional ordered list of disconnected complete polylines. Each stroke is press-drag-release; the pointer lifts between strokes, so no connector is drawn. Points use the same coordinate frame as from/to. Endpoints must be omitted and are derived from the first/last stroke. duration_ms and steps are total budgets distributed across strokes by arc length. Windows Cua+ extension.","items":{"type":"array","minItems":2,"maxItems":64,"items":{"type":"object","required":["x","y"],"properties":{"x":{"type":"number"},"y":{"type":"number"}},"additionalProperties":false}}},
                "duration_ms":{"type":"integer","minimum":0,"maximum":10000,"description":"Total wall-clock movement budget across the drag path or strokes. Default: 500."},
                "steps":{"type":"integer","minimum":1,"maximum":200,"description":"Approximate total movement-event budget across the drag path or strokes. Default: 20."},
                "modifier": cua_driver_core::tool_schema::modifier_schema(),
                "button": cua_driver_core::tool_schema::button_schema(),
                "from_zoom":{"type":"boolean","description":"When true, coordinates are in the last zoom image for this pid."},
                "delivery_mode": crate::input::delivery::delivery_mode_schema(),
                "allow_foreground_fallback": cua_driver_core::tool_schema::allow_foreground_fallback_schema(),
                "visual_verify":{"type":"boolean","default":false,"description":"Default false. Set true to capture the target window before and after the drag and attach exact pixel-diff evidence as `visual_verification` (changed pixels/bounds plus shape_match centerline coverage/unexpected-ink metrics when path/stroke geometry is available, or unknown with reason). Opt-in because it adds before/after window captures and bounded adaptive recapture."}
            },"additionalProperties":false}),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }
    async fn invoke(&self, args: Value) -> ToolResult {
        use crate::input::delivery::{DeliveryMode, EventKind};
        use cua_driver_core::tool_args::ArgsExt;
        let (args, strokes_local) = match normalize_drag_args(args) {
            Ok(normalized) => normalized,
            Err(error) => return error,
        };
        let mut strokes_local = strokes_local;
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
            let screen_strokes: Vec<Vec<(i32, i32)>> = strokes_local.as_ref().map_or_else(
                || vec![vec![(from_x, from_y), (to_x, to_y)]],
                |strokes| {
                    strokes
                        .iter()
                        .map(|stroke| {
                            stroke
                                .iter()
                                .map(|(x, y)| (x.round() as i32, y.round() as i32))
                                .collect()
                        })
                        .collect()
                },
            );
            let (stroke_durations, stroke_step_counts) =
                stroke_budgets(&screen_strokes, duration_ms, steps);
            let overlay_strokes = overlay_strokes_from_screen(&screen_strokes);
            let visual_durations = stroke_durations.clone();
            let visual_steps = stroke_step_counts.clone();
            let native_drag = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                let stroke_total = screen_strokes.len();
                for (index, stroke) in screen_strokes.iter().enumerate() {
                    if let Err(error) = crate::input::mouse::send_drag_path_synthesized(
                        hwnd,
                        stroke,
                        stroke_durations[index],
                        stroke_step_counts[index],
                        button,
                        &modifier_refs,
                    ) {
                        if index == 0 {
                            return Err(error);
                        }
                        return Err(anyhow::anyhow!(
                            "multi-stroke drag interrupted at stroke {} of {} after earlier strokes may have been delivered: {error}",
                            index + 1,
                            stroke_total,
                        ));
                    }
                }
                Ok(())
            });
            let visual_drag = track_overlay_drag_strokes(
                cursor_key.clone(),
                overlay_strokes,
                visual_durations,
                visual_steps,
            );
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
                    if let Some(strokes) = strokes_local.as_mut() {
                        for stroke in strokes.iter_mut() {
                            for point in stroke.iter_mut() {
                                *point = ctx.zoom_to_window(point.0, point.1);
                            }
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
            if let Some(strokes) = strokes_local.as_mut() {
                for stroke in strokes.iter_mut() {
                    for point in stroke.iter_mut() {
                        point.0 *= ratio;
                        point.1 *= ratio;
                    }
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

        if delivery.is_background() && crate::input::delivery::is_tk_target_window(hwnd) {
            if allow_foreground_fallback {
                foreground_fallback = true;
            } else {
                return crate::input::delivery::pointer_reading_toolkit_unavailable_error(
                    hwnd,
                    EventKind::MouseMove,
                    "tk",
                );
            }
        }

        // Compute screen-coord endpoints. Same correction as the click
        // tools — bitmap pixels are anchored to the DWM-frame top-left,
        // not the client area top-left (see `bitmap_to_screen` doc).
        let (sx_from, sy_from) = bitmap_to_screen(hwnd, from_x as i32, from_y as i32);
        let (sx_to, sy_to) = bitmap_to_screen(hwnd, to_x as i32, to_y as i32);
        let screen_strokes: Vec<Vec<(i32, i32)>> = strokes_local.as_ref().map_or_else(
            || vec![vec![(sx_from, sy_from), (sx_to, sy_to)]],
            |strokes| {
                strokes
                    .iter()
                    .map(|stroke| {
                        stroke
                            .iter()
                            .map(|(x, y)| {
                                bitmap_to_screen(hwnd, x.round() as i32, y.round() as i32)
                            })
                            .collect()
                    })
                    .collect()
            },
        );
        let (stroke_durations, stroke_step_counts) =
            stroke_budgets(&screen_strokes, duration_ms, steps);
        let overlay_strokes = overlay_strokes_from_screen(&screen_strokes);
        let stroke_count = screen_strokes.len();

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

        // WPF's Wisp stylus stack is categorically foreground-bound for drags:
        // synthetic pen/touch injection is not merely unreliable, it is not a
        // valid background route at all. When the caller explicitly opted into
        // per-call foreground fallback, skip the doomed injection attempt and
        // use the same foreground SendInput rung already used for composition
        // XAML. Chromium/GTK still try background injection first.
        if delivery.is_background()
            && allow_foreground_fallback
            && crate::input::delivery::is_wpf_target_window(hwnd)
        {
            foreground_fallback = true;
        }

        // delivery_mode:"background" — if a PostMessage drag would silently drop
        // (Chromium/WPF/GTK canvas content reads mouse from the system input
        // queue, not the per-window queue), fall back to coordinate-routed
        // synthetic-pen drag injection instead of refusing. No foreground swap,
        // no cursor move; the target is held non-activatable + cloaked for the
        // stroke (mirrors the click pen path).
        if delivery.is_background()
            && !foreground_fallback
            && crate::input::delivery::would_be_silently_dropped(hwnd, EventKind::MouseMove)
        {
            let target = hwnd;
            let btn = button.clone();
            pin_overlay_above(&cursor_key, hwnd);
            overlay_sync_before_input(&cursor_key, sx_from as f64, sy_from as f64, None, delivery)
                .await;
            crate::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::ClickPulse {
                    x: sx_from as f64,
                    y: sy_from as f64,
                },
            );
            let inject_paths = screen_strokes.clone();
            let inject_durations = stroke_durations.clone();
            let inject_steps = stroke_step_counts.clone();
            let inject_visual_steps = inject_steps.clone();
            let inj = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<String>> {
                let stroke_total = inject_paths.len();
                let mut cursor_restore_uncertainties = Vec::new();
                for (index, stroke) in inject_paths.iter().enumerate() {
                    match crate::input::inject::inject_drag_path_screen(
                        target,
                        stroke,
                        inject_steps[index].max(8),
                        &btn,
                    ) {
                        Ok(outcome) => {
                            if let Some(message) = outcome.cursor_restore_uncertainty {
                                if stroke_total == 1 {
                                    cursor_restore_uncertainties.push(message);
                                } else {
                                    cursor_restore_uncertainties
                                        .push(format!("stroke {}: {message}", index + 1));
                                }
                            }
                        }
                        Err(error) => {
                            if index == 0 {
                                return Err(error);
                            }
                            let mut message = format!(
                                "multi-stroke drag interrupted at stroke {} of {} after earlier strokes may have been delivered: {error}",
                                index + 1,
                                stroke_total,
                            );
                            if !cursor_restore_uncertainties.is_empty() {
                                message
                                    .push_str("; cursor restoration uncertainty from earlier strokes: ");
                                message.push_str(&cursor_restore_uncertainties.join("; "));
                            }
                            return Err(anyhow::anyhow!(message));
                        }
                    }
                }
                Ok(cursor_restore_uncertainties)
            });
            let visual_drag = track_overlay_drag_strokes(
                cursor_key.clone(),
                overlay_strokes.clone(),
                inject_durations,
                inject_visual_steps,
            );
            let (inj, ()) = tokio::join!(inj, visual_drag);
            return match inj {
                Ok(Ok(cursor_restore_uncertainties)) => {
                    let cursor_restore_suffix = if cursor_restore_uncertainties.is_empty() {
                        String::new()
                    } else {
                        format!(" {}.", cursor_restore_uncertainties.join("; "))
                    };
                    ToolResult::text(format!(
                        "✅ Sent drag via synthetic pen/touch injection on pid {raw_pid} \
                         from screen ({sx_from},{sy_from}) → ({sx_to},{sy_to}) \
                         (delivery_mode:background, PostMessage would have been dropped).{cursor_restore_suffix}"
                    ))
                },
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
            let send_paths = screen_strokes.clone();
            let send_durations = stroke_durations.clone();
            let send_steps = stroke_step_counts.clone();
            let send_visual_durations = send_durations.clone();
            let send_visual_steps = send_steps.clone();
            let send_result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                let stroke_total = send_paths.len();
                for (index, stroke) in send_paths.iter().enumerate() {
                    if let Err(error) = crate::input::mouse::send_drag_path_synthesized_active(
                        hwnd,
                        stroke,
                        send_durations[index],
                        send_steps[index],
                        &btn_fg,
                        &modifier_refs,
                    ) {
                        if index == 0 {
                            return Err(error);
                        }
                        return Err(anyhow::anyhow!(
                            "multi-stroke drag interrupted at stroke {} of {} after earlier strokes may have been delivered: {error}",
                            index + 1,
                            stroke_total,
                        ));
                    }
                }
                Ok(())
            });
            let visual_drag = track_overlay_drag_strokes(
                cursor_key.clone(),
                overlay_strokes.clone(),
                send_visual_durations,
                send_visual_steps,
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
                        "stroke_count": stroke_count,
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
        // verified no-op. Hit-test every stroke start and refuse with the
        // structured background_unavailable error so callers escalate to
        // delivery_mode:"foreground" per the documented ladder instead of
        // trusting a drag that did nothing.
        let stroke_starts: Vec<(i32, i32)> = screen_strokes
            .iter()
            .filter_map(|stroke| stroke.first().copied())
            .collect();
        let nc_hit = tokio::task::spawn_blocking(move || {
            stroke_starts
                .iter()
                .enumerate()
                .find_map(|(index, (x, y))| {
                    crate::input::mouse::non_client_move_resize_hit(hwnd, *x, *y)
                        .map(|region| (region, index + 1, *x, *y))
                })
        })
        .await
        .ok()
        .flatten();
        if let Some((region, stroke_index, hit_x, hit_y)) = nc_hit {
            return crate::input::delivery::background_unavailable_error_with_cause(
                hwnd,
                EventKind::MouseMove,
                format!(
                    "stroke {stroke_index} starts at screen ({hit_x},{hit_y}) on the window's {region} \
                     (WM_NCHITTEST), and moving or resizing a top-level window requires the OS interactive \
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
        overlay_sync_before_input(&cursor_key, sx_from as f64, sy_from as f64, None, delivery)
            .await;
        crate::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::ClickPulse {
                x: sx_from as f64,
                y: sy_from as f64,
            },
        );

        let button_c = button.clone();
        let post_paths = screen_strokes.clone();
        let post_durations = stroke_durations.clone();
        let post_steps = stroke_step_counts.clone();
        let post_visual_durations = post_durations.clone();
        let post_visual_steps = post_steps.clone();
        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            // Screen-coord, deepest-child variant: routes each gesture to the
            // child control under its own start point, not the top-level frame
            // that would ignore it.
            let stroke_total = post_paths.len();
            for (index, stroke) in post_paths.iter().enumerate() {
                if let Err(error) = crate::input::mouse::post_drag_path_screen(
                    hwnd,
                    stroke,
                    post_durations[index],
                    post_steps[index],
                    &button_c,
                ) {
                    if index == 0 {
                        return Err(error);
                    }
                    return Err(anyhow::anyhow!(
                        "multi-stroke drag interrupted at stroke {} of {} after earlier strokes may have been delivered: {error}",
                        index + 1,
                        stroke_total,
                    ));
                }
            }
            Ok(())
        });
        let visual_drag = track_overlay_drag_strokes(
            cursor_key.clone(),
            overlay_strokes.clone(),
            post_visual_durations,
            post_visual_steps,
        );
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

/// Opt-in visual evidence decorator for canvas-style drags. Unlike the
/// tree-only `observe` wrapper, this compares raw window pixels; Paint/XAML
/// canvas strokes do not necessarily alter the accessibility tree.
pub struct VisualObservedDragTool {
    inner: DragTool,
    state: Arc<ToolState>,
}

impl VisualObservedDragTool {
    pub(crate) fn new(inner: DragTool, state: Arc<ToolState>) -> Self {
        Self { inner, state }
    }
}

fn visual_requested(args: &Value) -> bool {
    args.get("visual_verify").and_then(Value::as_bool) == Some(true)
}

fn visual_unknown(reason: impl Into<String>) -> Value {
    json!({"effect":"unknown","reason":reason.into()})
}

fn parse_visual_point(value: &Value) -> Option<(f64, f64)> {
    Some((
        value.get("x").and_then(Value::as_f64)?,
        value.get("y").and_then(Value::as_f64)?,
    ))
}

fn parse_visual_stroke(value: &Value) -> Option<Vec<(f64, f64)>> {
    let items = value.as_array()?;
    if items.len() < 2 {
        return None;
    }
    let points: Vec<(f64, f64)> = items.iter().filter_map(parse_visual_point).collect();
    (points.len() == items.len()).then_some(points)
}

/// Extract the public stroke geometry without flattening pen-lift boundaries.
/// Endpoint-only drags are represented as one two-point stroke.
fn visual_coordinate_strokes(args: &Value) -> Option<Vec<Vec<(f64, f64)>>> {
    if let Some(items) = args.get("strokes").and_then(Value::as_array) {
        let strokes: Vec<Vec<(f64, f64)>> = items.iter().filter_map(parse_visual_stroke).collect();
        if strokes.len() == items.len() && !strokes.is_empty() {
            return Some(strokes);
        }
    }
    if let Some(path) = args.get("path") {
        if let Some(stroke) = parse_visual_stroke(path) {
            return Some(vec![stroke]);
        }
    }
    let coordinate = |key: &str| args.get(key).and_then(Value::as_f64);
    Some(vec![vec![
        (coordinate("from_x")?, coordinate("from_y")?),
        (coordinate("to_x")?, coordinate("to_y")?),
    ]])
}

#[cfg(test)]
fn visual_coordinate_points(args: &Value) -> Option<Vec<(f64, f64)>> {
    visual_coordinate_strokes(args).map(|strokes| strokes.into_iter().flatten().collect())
}

#[derive(Clone, Debug)]
struct VisualDiffGeometry {
    region: [i32; 4],
    strokes: Vec<Vec<(f64, f64)>>,
    tolerance_px: f64,
}

/// Convert the drag's public screenshot-pixel coordinates into a padded raw
/// capture region plus centerline geometry in the same capture-pixel frame.
/// Returning `None` intentionally means full-frame/non-shape evidence:
/// desktop scope, zoom coordinates, malformed input, or a missing scale are
/// not reasons to discard an otherwise useful comparison.
fn visual_diff_geometry(
    state: &ToolState,
    args: &Value,
    pid: u32,
    hwnd: u64,
) -> Option<VisualDiffGeometry> {
    if args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.get("from_zoom").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let strokes = visual_coordinate_strokes(args)?;
    let ratio = screenshot_scale(state, args, pid, Some(hwnd)).ok()?;
    let scaled: Vec<Vec<(f64, f64)>> = strokes
        .iter()
        .map(|stroke| stroke.iter().map(|(x, y)| (x * ratio, y * ratio)).collect())
        .collect();
    let points = scaled.iter().flatten();
    let (min_x, min_y, max_x, max_y) = points.fold(
        (
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ),
        |(min_x, min_y, max_x, max_y), point| {
            (
                min_x.min(point.0),
                min_y.min(point.1),
                max_x.max(point.0),
                max_y.max(point.1),
            )
        },
    );
    if ![min_x, min_y, max_x, max_y]
        .iter()
        .all(|value| value.is_finite())
    {
        return None;
    }
    // Cover brush width, antialiasing, and one-pixel rounding in both the
    // coordinate transform and capture backends. Scale the padding because
    // the coordinates have already been scaled into raw capture pixels.
    let pad = (12.0 * ratio).ceil() as i32 + 2;
    Some(VisualDiffGeometry {
        region: [
            min_x.floor() as i32 - pad,
            min_y.floor() as i32 - pad,
            max_x.ceil() as i32 + pad,
            max_y.ceil() as i32 + pad,
        ],
        strokes: scaled,
        // The centerline mask is narrower than the evidence-region padding but
        // still generous enough for Paint's default brush and scaling/rounding.
        tolerance_px: (4.0 * ratio).ceil() + 2.0,
    })
}

fn pixel_rect_json([left, top, right, bottom]: [u32; 4]) -> Value {
    json!({"left":left,"top":top,"right":right,"bottom":bottom})
}

fn format_bounds(bounds: Option<[u32; 4]>) -> String {
    bounds
        .map(|[left, top, right, bottom]| format!("[{left},{top},{right},{bottom}]"))
        .unwrap_or_else(|| "none".to_owned())
}

fn attach_visual(result: &mut ToolResult, visual: Value) {
    if let Some(detail) = visual.get("detail").and_then(Value::as_str) {
        let item = json!({"kind":"screenshot_comparison","detail":detail});
        match result.structured_content.as_mut() {
            Some(Value::Object(map)) => {
                let evidence = map.entry("evidence").or_insert_with(|| json!([]));
                if let Some(items) = evidence.as_array_mut() {
                    items.push(item);
                } else {
                    map.insert("evidence".into(), json!([item]));
                }
            }
            _ => result.structured_content = Some(json!({"evidence":[item]})),
        }
    }
    // Keep human diagnostics exact, but narrow the machine-readable field to
    // the closed public contract before dispatch validates it.
    let mut contract_visual = visual.clone();
    if let Some(object) = contract_visual.as_object_mut() {
        object.remove("changed_fraction");
        object.remove("mean_channel_delta");
        object.remove("detail");
    }
    match result.structured_content.as_mut() {
        Some(Value::Object(map)) => {
            map.insert("visual_verification".into(), contract_visual);
        }
        _ => result.structured_content = Some(json!({"visual_verification":contract_visual})),
    }
    let line = match visual.get("effect").and_then(Value::as_str) {
        Some("changed") => format!(
            "visual_verify: changed ({} changed px, {:.4}% of evidence region)",
            visual
                .get("changed_pixels")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            visual
                .get("changed_fraction")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                * 100.0,
        ),
        Some("unchanged") => "visual_verify: unchanged (0 changed px)".to_owned(),
        _ => format!(
            "visual_verify: unknown ({})",
            visual
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unavailable")
        ),
    };
    if let Some(text) = result.content.iter_mut().find_map(|content| match content {
        Content::Text { text, .. } => Some(text),
        _ => None,
    }) {
        text.push('\n');
        text.push_str(&line);
    } else {
        result.content.push(Content::text(line));
    }
}

fn evaluate_visual_capture(
    before: &cua_driver_core::image_utils::CapturedImage,
    after: &cua_driver_core::image_utils::CapturedImage,
    region: Option<[i32; 4]>,
    geometry: Option<&VisualDiffGeometry>,
) -> Value {
    match cua_driver_core::image_utils::diff_captured_images_region(before, after, 25, region) {
        Ok(diff) => {
            let shape_match = geometry.and_then(|geometry| {
                cua_driver_core::image_utils::shape_match_captured_images_region(
                    before,
                    after,
                    25,
                    region,
                    &geometry.strokes,
                    geometry.tolerance_px,
                )
                .ok()
            });
            let bounds = format_bounds(diff.changed_bounds);
            let region_text = diff
                .region
                .map(|[left, top, right, bottom]| format!("[{left},{top},{right},{bottom}]"))
                .unwrap_or_else(|| "full".to_owned());
            let shape_detail = shape_match
                .as_ref()
                .map(|shape| {
                    format!(
                        ", shape centerline coverage {}/{} samples ({} permille), unexpected {} pixels ({} permille), tolerance {}px",
                        shape.covered_samples,
                        shape.expected_samples,
                        shape.coverage_permille,
                        shape.unexpected_changed_pixels,
                        shape.unexpected_permille,
                        shape.tolerance_px,
                    )
                })
                .unwrap_or_default();
            let mut visual = json!({
                "effect": if diff.changed_pixels > 0 { "changed" } else { "unchanged" },
                "width": diff.width,
                "height": diff.height,
                "region": diff.region.map(pixel_rect_json),
                "total_pixels": diff.total_pixels,
                "changed_pixels": diff.changed_pixels,
                "changed_fraction": diff.changed_fraction,
                "max_channel_delta": diff.max_channel_delta,
                "mean_channel_delta": diff.mean_channel_delta,
                "changed_bounds": diff.changed_bounds.map(pixel_rect_json),
                "detail": format!(
                    "window capture comparison: {}/{} pixels changed ({:.4}%) in {}x{} capture-pixel evidence region {}, bounds {}, threshold 25{}",
                    diff.changed_pixels,
                    diff.total_pixels,
                    diff.changed_fraction * 100.0,
                    diff.width,
                    diff.height,
                    region_text,
                    bounds,
                    shape_detail,
                ),
                "threshold": 25,
            });
            if let Some(shape) = shape_match {
                visual.as_object_mut().expect("visual object").insert(
                    "shape_match".into(),
                    json!({
                        "expected_samples": shape.expected_samples,
                        "covered_samples": shape.covered_samples,
                        "coverage_permille": shape.coverage_permille,
                        "unexpected_changed_pixels": shape.unexpected_changed_pixels,
                        "unexpected_permille": shape.unexpected_permille,
                        "tolerance_px": shape.tolerance_px,
                    }),
                );
            }
            visual
        }
        Err(error) => visual_unknown(format!("diff_failed:{error}")),
    }
}

fn visual_positive_changed(visual: &Value) -> bool {
    visual
        .get("changed_pixels")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0
}

/// Positive evidence must persist across two post-action captures. Requiring
/// persistence filters one-frame caret/focus noise, but intentionally does not
/// require identical diff metrics: text carets, focus animation, and
/// antialiasing can keep inconsequential pixels moving after the action's
/// evidence is already visible. The returned metrics remain exact for the
/// capture they describe.
fn visual_persistent_positive(previous_positive: bool, visual: &Value) -> bool {
    previous_positive && visual_positive_changed(visual)
}

fn visual_shape_complete(visual: &Value) -> bool {
    visual
        .get("shape_match")
        .is_some_and(|shape| {
            shape.get("coverage_permille").and_then(Value::as_u64) == Some(1000)
                && shape.get("unexpected_changed_pixels").and_then(Value::as_u64) == Some(0)
        })
}

const VISUAL_SETTLE_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);
const VISUAL_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);

async fn capture_visual_image(
    hwnd: u64,
    reuse_after_caller_freshness_window: bool,
) -> Result<cua_driver_core::image_utils::CapturedImage, String> {
    match tokio::task::spawn_blocking(move || {
        if reuse_after_caller_freshness_window {
            crate::capture::screenshot_window_captured_image_without_late_frame_wait(hwnd)
        } else {
            crate::capture::screenshot_window_captured_image(hwnd)
        }
    })
    .await
    {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// Best-effort bounded wait until the target process has drained its input
/// queue. `SendInput` is asynchronous with respect to the receiving message
/// loop: the final stroke pixels can be visible before the target has finished
/// handling button-up. Waiting for input idle is condition-based rather than a
/// blind settle; timeout still falls through to adaptive visual polling.
async fn wait_for_visual_target_input_idle(pid: u32, timeout_ms: u32) {
    let _ = tokio::task::spawn_blocking(move || unsafe {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForInputIdle,
        };
        if let Ok(handle) = OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        ) {
            if !handle.is_invalid() {
                let _ = WaitForInputIdle(handle, timeout_ms);
            }
            let _ = CloseHandle(handle);
        }
    })
    .await;
}

/// Capture the post-action frame without a fixed blind settle delay. A perfect
/// shape match can return after the first capture. Otherwise poll until a
/// positive diff persists across two captures, bounded at 500 ms because
/// hotkeys and deferred commands can publish their visual effect after input
/// returns. Persistence is intentionally not exact pixel stability: caret
/// blink, focus animation, and antialiasing can keep changing inconsequential
/// pixels after the action's evidence is already visible. Unchanged evidence
/// never exits early: a slow target may not have processed the input yet, so
/// no-op evidence keeps the full bound. The poll interval also serves as the
/// compositor freshness window for later captures, so those captures drain
/// queued WGC frames without paying the backend's duplicate late-frame wait.
async fn adaptive_visual_verification(
    hwnd: u64,
    before: &cua_driver_core::image_utils::CapturedImage,
    region: Option<[i32; 4]>,
    geometry: Option<&VisualDiffGeometry>,
) -> Value {
    let started = tokio::time::Instant::now();
    let mut last_visual: Option<Value> = None;
    let mut previous_positive = false;
    let mut last_capture_error: Option<String> = None;
    let mut last_capture_finished_at: Option<tokio::time::Instant> = None;

    loop {
        // The first post-action capture keeps WGC's own late-frame wait because
        // no outer interval has elapsed yet. A later capture may skip that
        // duplicate wait only after the time since the previous capture already
        // covers the backend compositor-race window. Measure that invariant
        // rather than assuming the final budget-clipped poll was long enough.
        let caller_freshness_window_elapsed = last_capture_finished_at
            .is_some_and(|finished| finished.elapsed() >= crate::wgc::WGC_LATE_FRAME_WAIT);
        let capture = capture_visual_image(hwnd, caller_freshness_window_elapsed).await;
        last_capture_finished_at = Some(tokio::time::Instant::now());
        match capture {
            Ok(after) => {
                let visual = evaluate_visual_capture(before, &after, region, geometry);
                if visual_shape_complete(&visual)
                    || visual_persistent_positive(previous_positive, &visual)
                {
                    return visual;
                }
                previous_positive = visual_positive_changed(&visual);
                last_visual = Some(visual);
            }
            Err(error) => {
                previous_positive = false;
                last_capture_error = Some(error);
            }
        }

        if started.elapsed() >= VISUAL_SETTLE_BUDGET {
            break;
        }
        tokio::time::sleep(
            VISUAL_POLL_INTERVAL.min(VISUAL_SETTLE_BUDGET - started.elapsed()),
        )
        .await;
    }

    if let Some(visual) = last_visual {
        visual
    } else if let Some(error) = last_capture_error {
        visual_unknown(format!("after_capture_failed:{error}"))
    } else {
        visual_unknown("after_capture_unavailable")
    }
}

#[async_trait]
impl Tool for VisualObservedDragTool {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        if !visual_requested(&args) {
            return self.inner.invoke(args).await;
        }
        let target = if args.get("scope").and_then(Value::as_str) == Some("desktop") {
            None
        } else {
            args.get("window_id").and_then(Value::as_u64)
        };
        let target_pid = args
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok());
        let geometry = target.and_then(|hwnd| {
            let pid = args
                .get("pid")
                .and_then(Value::as_u64)
                .and_then(|pid| u32::try_from(pid).ok())?;
            visual_diff_geometry(&self.state, &args, pid, hwnd)
        });
        let region = geometry.as_ref().map(|geometry| geometry.region);
        let before = target.map(|hwnd| {
            tokio::task::spawn_blocking(move || {
                crate::capture::screenshot_window_captured_image(hwnd)
            })
        });
        let before = match before {
            Some(task) => match task.await {
                Ok(result) => result.map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            },
            None => Err("window_target_required".to_owned()),
        };
        let mut result = self.inner.invoke(args).await;
        if result.is_error == Some(true) {
            return result;
        }
        if let Some(pid) = target_pid {
            wait_for_visual_target_input_idle(pid, 150).await;
        }
        let visual = match (target, before) {
            (Some(hwnd), Ok(before)) => {
                adaptive_visual_verification(hwnd, &before, region, geometry.as_ref()).await
            }
            (_, Err(reason)) => visual_unknown(format!("before_capture_failed:{reason}")),
            (None, _) => visual_unknown("window_target_required"),
        };
        attach_visual(&mut result, visual);
        result
    }
}

/// Opt-in visual evidence decorator for clicks. Click effects are not reliably
/// local to the clicked pixel (status bars, selection state, focus rectangles,
/// dialogs and app chrome can all change), so this intentionally compares the
/// full target window rather than a small point crop.
pub struct VisualObservedActionTool<T> {
    inner: T,
}

impl<T> VisualObservedActionTool<T> {
    pub(crate) fn new(inner: T) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl<T: Tool> Tool for VisualObservedActionTool<T> {
    fn def(&self) -> &ToolDef {
        self.inner.def()
    }

    fn has_independent_input_lane(&self, args: &Value) -> bool {
        self.inner.has_independent_input_lane(args)
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> cua_driver_core::tool::ProtectedResourceOwnership {
        self.inner.protected_resource_ownership(adapter_id, args).await
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, cua_driver_core::tool::ProtectedResourceScopeError> {
        self.inner.protected_resource_scope(adapter_id, args).await
    }

    async fn validate_protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
        approved_scope: &Value,
    ) -> Result<(), cua_driver_core::tool::ProtectedResourceScopeError> {
        self.inner
            .validate_protected_resource_scope(adapter_id, args, approved_scope)
            .await
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        if !visual_requested(&args) {
            return self.inner.invoke(args).await;
        }
        let target = if args.get("scope").and_then(Value::as_str) == Some("desktop") {
            None
        } else {
            args.get("window_id").and_then(Value::as_u64)
        };
        let target_pid = args
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok());
        let before = target.map(|hwnd| {
            tokio::task::spawn_blocking(move || {
                crate::capture::screenshot_window_captured_image(hwnd)
            })
        });
        let before = match before {
            Some(task) => match task.await {
                Ok(result) => result.map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            },
            None => Err("window_target_required".to_owned()),
        };
        let mut result = self.inner.invoke(args).await;
        if result.is_error == Some(true) {
            return result;
        }
        if let Some(pid) = target_pid {
            wait_for_visual_target_input_idle(pid, 150).await;
        }
        let visual = match (target, before) {
            (Some(hwnd), Ok(before)) => {
                adaptive_visual_verification(hwnd, &before, None, None).await
            }
            (_, Err(reason)) => visual_unknown(format!("before_capture_failed:{reason}")),
            (None, _) => visual_unknown("window_target_required"),
        };
        attach_visual(&mut result, visual);
        result
    }
}

#[cfg(test)]
mod drag_modifier_tests {
    use super::{
        allocate_stroke_budget, attach_visual, normalize_drag_args, visual_coordinate_points,
        visual_persistent_positive, visual_positive_changed, visual_shape_complete, DragTool,
        VISUAL_POLL_INTERVAL,
    };
    use cua_driver_core::tool::Tool;
    use serde_json::json;

    #[test]
    fn visual_poll_interval_covers_the_wgc_compositor_race_window() {
        assert!(
            VISUAL_POLL_INTERVAL >= crate::wgc::WGC_LATE_FRAME_WAIT,
            "later adaptive captures may skip WGC's duplicate late-frame wait only while this invariant holds"
        );
    }

    #[test]
    fn adaptive_visual_completion_requires_a_perfect_shape_match() {
        let perfect = json!({"shape_match":{"coverage_permille":1000,"unexpected_permille":0,"unexpected_changed_pixels":0}});
        let imperfect = json!({"shape_match":{"coverage_permille":999,"unexpected_permille":0,"unexpected_changed_pixels":0}});
        let unexpected = json!({"shape_match":{"coverage_permille":1000,"unexpected_permille":1,"unexpected_changed_pixels":1}});
        let rounded_unexpected = json!({"shape_match":{"coverage_permille":1000,"unexpected_permille":0,"unexpected_changed_pixels":1}});
        assert!(visual_shape_complete(&perfect));
        assert!(!visual_shape_complete(&imperfect));
        assert!(!visual_shape_complete(&unexpected));
        assert!(!visual_shape_complete(&rounded_unexpected));
        assert!(!visual_shape_complete(&json!({"effect":"changed"})));
    }

    #[test]
    fn persistent_positive_completion_tolerates_inconsequential_metric_drift() {
        let first = json!({"changed_pixels": 12, "mean_channel_delta": 3.0});
        let shifted = json!({"changed_pixels": 18, "mean_channel_delta": 4.5});
        let unchanged = json!({"changed_pixels": 0});
        assert!(!visual_persistent_positive(false, &shifted));
        assert!(visual_persistent_positive(true, &shifted));
        assert!(!visual_persistent_positive(true, &unchanged));
        assert!(visual_positive_changed(&first));
    }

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
        assert_eq!(schema["properties"]["visual_verify"]["type"], "boolean");
        assert!(
            schema.get("anyOf").is_none() && schema.get("oneOf").is_none() && schema.get("allOf").is_none(),
            "top-level combinators are rejected by Bedrock; runtime normalization owns shape validation"
        );
    }

    #[test]
    fn visual_attachment_preserves_machine_readable_metrics_and_stable_evidence() {
        let mut result = cua_driver_core::protocol::ToolResult::text("sent")
            .with_structured(json!({"effect":"unverifiable"}));
        attach_visual(
            &mut result,
            json!({
                "effect":"changed",
                "detail":"window capture comparison: 7/100 pixels changed (7.0000%)",
                "changed_pixels":7,
                "changed_fraction":0.07,
                "changed_bounds":{"left":1,"top":2,"right":3,"bottom":4},
                "shape_match":{
                    "expected_samples":9,
                    "covered_samples":7,
                    "coverage_permille":778,
                    "unexpected_changed_pixels":0,
                    "unexpected_permille":0,
                    "tolerance_px":6
                }
            }),
        );
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["evidence"][0]["kind"], "screenshot_comparison");
        assert_eq!(structured["visual_verification"]["changed_pixels"], 7);
        assert_eq!(
            structured["visual_verification"]["changed_bounds"],
            json!({"left":1,"top":2,"right":3,"bottom":4})
        );
        assert_eq!(
            structured["visual_verification"]["shape_match"]["coverage_permille"],
            778
        );
        let text = result
            .content
            .iter()
            .find_map(|content| match content {
                cua_driver_core::protocol::Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .unwrap();
        assert!(text.contains("visual_verify: changed (7 changed px"));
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
            vec![vec![(10.0, 20.0), (30.0, 80.0), (90.0, 20.0)]]
        );
    }

    #[test]
    fn matching_explicit_endpoints_are_accepted_with_path() {
        let (_, path) = normalize_drag_args(json!({
            "from_x": 10, "from_y": 20, "to_x": 90, "to_y": 20,
            "path": [{"x": 10, "y": 20}, {"x": 30, "y": 80}, {"x": 90, "y": 20}]
        }))
        .expect("matching endpoints");
        assert_eq!(path.expect("path")[0].len(), 3);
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
    fn drag_schema_advertises_disconnected_strokes_extension() {
        let tool = DragTool {
            state: super::ToolState::new(None),
        };
        let schema = &tool.def().input_schema;
        assert_eq!(schema["properties"]["strokes"]["type"], "array");
        assert_eq!(schema["properties"]["strokes"]["minItems"], 1);
        assert_eq!(schema["properties"]["strokes"]["maxItems"], 16);
        assert!(
            schema.get("anyOf").is_none() && schema.get("oneOf").is_none() && schema.get("allOf").is_none(),
            "top-level combinators are rejected by Bedrock; runtime normalization owns shape validation"
        );
    }

    #[test]
    fn strokes_normalize_to_legacy_outer_endpoints_and_preserve_every_stroke() {
        let (args, shape) = normalize_drag_args(json!({
            "pid": 123,
            "strokes": [
                [{"x": 10, "y": 20}, {"x": 30, "y": 20}],
                [{"x": 40, "y": 35}, {"x": 60, "y": 35}, {"x": 60, "y": 55}]
            ]
        }))
        .expect("valid strokes");
        assert_eq!(args.get("strokes"), None);
        assert_eq!(args["from_x"], 10.0);
        assert_eq!(args["from_y"], 20.0);
        assert_eq!(args["to_x"], 60.0);
        assert_eq!(args["to_y"], 55.0);
        assert_eq!(
            shape.expect("strokes preserved"),
            vec![
                vec![(10.0, 20.0), (30.0, 20.0)],
                vec![(40.0, 35.0), (60.0, 35.0), (60.0, 55.0)],
            ]
        );
    }

    #[test]
    fn strokes_reject_conflicting_or_malformed_shapes_before_input() {
        for args in [
            json!({
                "strokes": [[{"x": 1, "y": 2}, {"x": 3, "y": 4}]],
                "path": [{"x": 1, "y": 2}, {"x": 3, "y": 4}]
            }),
            json!({
                "strokes": [[{"x": 1, "y": 2}, {"x": 3, "y": 4}]],
                "from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4
            }),
            json!({"strokes": []}),
            json!({"strokes": [[{"x": 1, "y": 2}]]}),
            json!({"strokes": [[{"x": 1, "y": 2}, {"x": 3}]]}),
        ] {
            let error = normalize_drag_args(args).expect_err("invalid strokes must be refused");
            assert_eq!(error.is_error, Some(true));
            assert_eq!(
                error.structured_content.expect("structured")["code"],
                "invalid_arguments"
            );
        }
    }

    #[test]
    fn stroke_budget_is_distributed_by_arc_length_without_losing_duration() {
        let strokes = vec![vec![(0, 0), (300, 0)], vec![(0, 0), (100, 0)]];
        let durations = allocate_stroke_budget(&strokes, 400, 0);
        assert_eq!(durations, vec![300, 100]);
        assert_eq!(durations.iter().sum::<u64>(), 400);
        let steps = allocate_stroke_budget(&strokes, 20, 1);
        assert_eq!(steps.iter().sum::<u64>(), 20);
        assert_eq!(steps[0], 15);
        assert_eq!(steps[1], 5);
    }

    #[test]
    fn visual_points_cover_every_disconnected_stroke() {
        let points = visual_coordinate_points(&json!({
            "strokes": [
                [{"x": 1, "y": 2}, {"x": 3, "y": 4}],
                [{"x": 50, "y": 60}, {"x": 70, "y": 80}]
            ]
        }))
        .expect("valid visual points");
        assert_eq!(
            points,
            vec![(1.0, 2.0), (3.0, 4.0), (50.0, 60.0), (70.0, 80.0)]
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
