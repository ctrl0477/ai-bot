# ADR-0001: 4-Crate Workspace & Hybrid Narrow-Seam / Ergonomic-Facade Interfaces

## Status
Accepted

## Context
We need a lean native desktop app (GPUI), a 24/7 headless Linux daemon with zero GUI dependencies, shared client logic reusable by future thin mobile shells, and TypeScript bindings for Pi extensions—without shallow pass-through crates or wide, churn-prone transport traits.

## Decision
1. **4-crate Cargo workspace + 1 TS package:**
   - `crates/ai-bot-protocol`: pure wire/SDUI/`ThemeToken` types + `ts-rs` export (zero runtime deps).
   - `crates/ai-bot-client`: deep shared client module combining `DaemonTransport` seam, pure `SessionState::apply` fold, ergonomic `DaemonClient` / `LiveSession` / `UiCardHandle` facade, and TOML Colourscheme loader/presets (`one-dark`, `gruvbox`, `bamboo`).
   - `crates/ai-bot-daemon`: deep headless server (`SessionEngine`, `ExtensionGatekeeper`, `TriggerScheduler`, thin Axum `ServerTransport`). Zero GPUI deps.
   - `crates/ai-bot-desktop`: thin native GPUI shell; auto-spawns local `ai-bot-daemon` over loopback WS when no remote URL is configured so local and remote run 100% identical codepaths.
   - `packages/pi-bridge`: Node.js LTS `@ai-bot/sdk` + built-in Pi extensions.
2. **Narrow 3-verb daemon & transport seam:** `SessionEngine` (`execute`, `attach`, `query`) and `DaemonTransport` (`execute`, `attach`, `query`) mirror each other with two real transport adapters (`WsHttpAdapter` and `InMemoryAdapter`).
3. **Ergonomic client facade over pure fold:** `ai-bot-client` folds frames via a pure, zero-I/O `SessionState::apply` function and exposes `DaemonClient`, `LiveSession` (`watch::Receiver<Arc<SessionView>>`), and consuming `UiCardHandle` to GPUI and future mobile shells.
4. **Two-adapter seam discipline:** SQLite WAL, local secrets store, and the git-backed extensions repo are local-substitutable dependencies owned directly by their deep modules (no hypothetical traits).

## Consequences
- Adding a new domain command or Milestone touches `ai-bot-protocol` + `SessionEngine` + `SessionState::apply` without churning HTTP routes or transport adapters.
- `ai-bot-daemon` compiles cleanly on headless Linux with zero GUI crates.
- End-to-end client/daemon replay and catch-up tests run deterministically in milliseconds via `InMemoryAdapter` + real SQLite WAL + `FakeAgentAdapter`, complemented by thin loopback `WsHttpAdapter` wire tests.
