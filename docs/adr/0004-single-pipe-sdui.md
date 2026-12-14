# ADR-0004: Single-Pipe JSONL SDUI & Semantic TOML Colourschemes

## Status
Accepted

## Context
GPUI is statically compiled Rust, yet TypeScript extensions and agents need to present structured, interactive UI (inline UI Cards, approval diffs, forms, and optional Contextual Panels) while strictly preserving breathable minimalism and semantic theming.

## Decision
1. Define a minimal, Rust-owned declarative `UiNode` AST and `ThemeToken` enum in `ai-bot-protocol`, exported to TypeScript via `ts-rs` in the same commit as any schema change.
2. Forbid raw hex/RGB colors anywhere in SDUI schemas or GPUI views; every visual property resolves through semantic `ThemeToken` keys backed by TOML Colourschemes (`one-dark`, `gruvbox`, `bamboo`).
3. Keep all Pi ↔ daemon UI traffic on the **single stdin/stdout JSONL pipe** per Pi sidecar:
   - Native Pi `extension_ui_request` dialogs (`confirm`, `select`, `input`, `editor`, `notify`, `setStatus`, `setWidget`) map automatically to `UiCardEmitted` Milestones and native GPUI primitives.
   - Rich `@ai-bot/sdk` UI Cards and Contextual Panels travel over structured JSONL envelopes on the same pipe and dispatch user actions back as `UiActionResolved` Milestones.

## Consequences
- Zero extra IPC sockets, auth tokens, or sequencing races between Pi extensions and `SessionEngine`.
- Every standard upstream Pi extension works out of the box in GPUI, while `ai-bot` extensions gain rich semantic cards and panels.
- Theme consistency is enforced by the type system across native UI and extension-rendered UI.
