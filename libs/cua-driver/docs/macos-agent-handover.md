# macOS agent handover: input correctness and evidence contract

**Status:** handoff for a macOS-capable agent  
**Date:** 2026-12-02  
**Source branch:** `cua-plus`  
**Audience:** an agent running on a real macOS host and contributing pull requests

This handoff is not a claim that macOS behavior is currently broken. It is a map of the hardening lessons just proven on Windows, the macOS source areas most likely to need equivalent audit, and the evidence standard required before making behavioral claims.

## Do not port Windows specifics blindly

The immediate Windows work concerned Windows-only mechanisms: synthetic pen/touch devices, Shell Handwriting, Win32 posted input, UIPI, UIA/MSAA, WPF Wisp, Qt window classes, Chromium Windows input filtering, and mixed-DPI Win32 coordinates. None of those implementations should be copied to macOS.

The portable lessons are:

1. **Never report success merely because input was accepted by the OS.** Prove delivery through an app-owned oracle, semantic state, exact browser state, or independent visual evidence.
2. **Strict background must not mutate global user state.** Do not move the real cursor, steal foreground, activate the wrong window, or leak focus clicks before a refusal.
3. **Partial input must be cleaned up exactly.** If a batch fails midway, release only keys/buttons that were actually inserted and disclose uncertainty.
4. **Cursor restoration must be ownership-aware.** Restore only cursor displacement still owned by the driver; deliberate later user/application movement wins.
5. **Occlusion and sibling-window ambiguity are correctness issues.** A same-pid sibling is not proof of delivery to the requested window.
6. **Exact binaries matter.** Validate the same binary/hash that is installed or proposed, not only a debug build.

## Current Windows-line state at handoff

The Windows branch contains these latest local commits:

- `51dc262` — measure synthetic pointer injection from the virtual-desktop origin
- `894d6eb` — disclose drag cursor-restoration uncertainty
- `04c76bf` — describe synthetic pen/touch routes accurately
- `6a23fb1` — wait out transient Shell Handwriting occlusion
- `a2b50e2` — use touch for primary synthetic clicks
- `26d347b` — preserve cursor ownership during synthetic drags

Useful validation facts:

- Windows platform suite: **428 passed / 0 failed / 9 ignored** after the virtual-desktop injection correction.
- Exact installed Windows binary hash at handoff: `9f3deb7c037963700ff4445cfa9283f4dd3600e92b6ad5581f441efdfbef490b`.
- Exact-binary focused matrix after the virtual-desktop correction: **4 pass / 0 fail / 0 unknown** for browser click variants, Qt double-click, browser multi-stroke drag, and Electron embedded drag.
- Exact-binary pen-drag cursor proof passed: a normal right-button pen drag restored the parked cursor, while deliberate mid-stroke user movement was preserved.

The earlier multi-monitor failure was root-caused as a Windows injection-coordinate bug, not a harness-only issue: `InjectSyntheticPointerInput` measures `ptPixelLocation` from the virtual desktop's top-left rather than the primary monitor origin. Do not treat that pre-fix failure as macOS evidence, but do carry forward the lesson that negative-origin and scaled multi-monitor geometry must be tested explicitly.

## macOS architecture map

Start with these files:

- `libs/cua-driver/docs/macos-background-input-v1-plan.md` — canonical exact-window/background contract and non-goals.
- `libs/cua-driver/rust/crates/platform-macos/src/input/mod.rs` — input architecture overview.
- `libs/cua-driver/rust/crates/platform-macos/src/input/mouse.rs` — CGEvent click/drag/wheel routing, cursor warp/restoration, modifier clicks.
- `libs/cua-driver/rust/crates/platform-macos/src/input/keyboard.rs` — key/text/hotkey routing and modifier handling.
- `libs/cua-driver/rust/crates/platform-macos/src/input/interactive.rs` — interactive input session/event model.
- `libs/cua-driver/rust/crates/platform-macos/src/input/skylight.rs` — SkyLight/CGEvent posting routes.
- `libs/cua-driver/rust/crates/platform-macos/src/input/electron_drag.rs` — Electron-specific drag behavior.
- `libs/cua-driver/rust/crates/platform-macos/src/tools/drag.rs` — tool-level drag routing and fallback decisions.
- `libs/cua-driver/rust/crates/platform-macos/src/tools/click.rs`, `double_click.rs`, `right_click.rs`, `hotkey.rs`, `press_key.rs`, `type_text.rs` — tool-level admission/refusal boundaries.

## Highest-value macOS audit targets

Prioritize measurable correctness over feature breadth:

1. **Cursor ownership after desktop/foreground clicks and drags.** `mouse.rs` warps the real cursor for global HID input and often restores it afterward. Audit whether restoration is unconditional, whether later user movement can be overwritten, and whether failures are disclosed.
2. **Partial CGEvent batch cleanup.** Audit modifier-down/key/modifier-up and mouse-down/move/up sequences for early-return paths that can leave modifiers or buttons logically held.
3. **Exact double-click semantics.** Verify click-state/count behavior through an app-owned oracle, not event-posting success.
4. **Sibling-window exactness.** Chromium/Electron and multi-window native apps must not use process-level evidence or process-scoped input when the requested `CGWindowID` is unresolved.
5. **Keyboard admission atomicity.** A strict-background refusal must happen before any x/y focus click or other page mutation.
6. **Retina/multi-display coordinate translation.** Windows just exposed how destructive coordinate-space assumptions can be. Audit backing-store pixels, logical points, display scaling, and negative origins explicitly.
7. **Browser/Electron drag and click routes.** Compare semantic AX, CDP, exact window-local pointer, and SkyLight routes; measure which apps actually receive which events.
8. **Permissions and capture consent.** `check_permissions` should expose honest, fast, native diagnostics without shelling out or confusing screen-capture/accessibility states.

## Required evidence standard on the Mac

For every behavioral claim:

- run on a real macOS host;
- record the exact commit SHA and binary hash;
- use an app-owned oracle where possible;
- prove foreground ownership before/after;
- prove cursor position before/after when cursor preservation is part of the claim;
- test at least one negative control (occluded window, sibling window, strict refusal, or deliberate user cursor movement);
- separate product failures from harness/environment failures;
- do not use test-only hooks in production input code.

Useful evidence artifacts are small reproducible probes plus committed result JSON/markdown. A single pass is not enough for historically flaky double-click or timing-sensitive drag behavior; repeat focused rows before broad-matrix claims.

## Build and test starting points

From `libs/cua-driver/rust` on macOS:

```bash
cargo check -p platform-macos
cargo test -p platform-macos --lib
cargo build -p cua-driver
```

Before pushing, follow the repository's `bin/ci` policy in the root `AGENTS.md`. Do not treat a green Windows or Linux run as macOS behavioral evidence.

## First suggested milestone

A good first macOS milestone is small and measurable:

1. Build an oracle harness for one native test app or fixture.
2. Audit desktop/foreground click cursor restoration in `input/mouse.rs`.
3. Prove current behavior with exact cursor positions, including a deliberate user/app cursor move during the click.
4. If restoration is unconditional, implement ownership-aware restoration using macOS-appropriate evidence.
5. Validate the exact binary repeatedly and document both the normal restore and deliberate-move cases.

That mirrors the just-completed Windows cursor-ownership work, but the implementation and evidence must be native macOS evidence, not a port-by-analogy.
