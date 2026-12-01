// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::{json, Value};

// ── check_permissions ─────────────────────────────────────────────────────────

pub struct CheckPermissionsTool;
static PERMS_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for CheckPermissionsTool {
    fn def(&self) -> &ToolDef {
        PERMS_DEF.get_or_init(|| ToolDef {
            name: "check_permissions".into(),
            description: "Check required permissions for cua-driver-rs on Windows.".into(),
            input_schema: json!({"type":"object","properties":{"prompt":{"type":"boolean","description":"Accepted and ignored: Windows has no permission prompts, so the call only reports state."}},"additionalProperties":false}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        })
    }
    async fn invoke(&self, _args: Value) -> ToolResult {
        // `elevated` reports the daemon's actual token integrity level, NOT the
        // legacy `TokenIsElevated` UAC-elevation flag. The query is native and
        // in-process. The historical byte-aligned Vec read of
        // TOKEN_MANDATORY_LABEL was undefined behavior and a plausible cause of
        // the old windows-rs misread. The shared input helper now allocates a
        // naturally aligned buffer and is also the implementation used for
        // production UIPI policy.
        const HIGH_IL_RID: u32 = 0x3000;

        let il_rid: Option<u32> = crate::input::current_process_integrity_rid();

        let is_elevated = il_rid.map(|r| r >= HIGH_IL_RID).unwrap_or(false);
        let il_name = match il_rid {
            Some(0x0000) => "Untrusted",
            Some(0x1000) => "Low",
            Some(0x2000) => "Medium",
            Some(0x2100) => "Medium+",
            Some(0x3000) => "High",
            Some(0x4000) => "System",
            Some(_) => "Unknown",
            None => "Unavailable",
        };
        // Distinguish the unavailable case from a real measurement — don't
        // render a fake RID 0x0000 or a fake elevation status when the lookup
        // failed. See CodeRabbit review on PR #1641.
        let status_text = match il_rid {
            Some(rid) => format!(
                "Process integrity level: {il_name} (RID 0x{rid:04X}, {})\n\
                 UIA accessibility: available (no special permission needed)\n\
                 PostMessage injection: available",
                if is_elevated {
                    "elevated"
                } else {
                    "non-elevated"
                }
            ),
            None => format!(
                "Process integrity level: {il_name} (token query failed)\n\
                 UIA accessibility: available (no special permission needed)\n\
                 PostMessage injection: available"
            ),
        };
        ToolResult::text(status_text).with_structured(json!({
            "elevated": is_elevated,
            "integrity_level": il_name,
            "integrity_level_rid": il_rid,
            "uia": true,
            "post_message": true
        }))
    }
}

