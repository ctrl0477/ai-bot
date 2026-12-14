# AGENTS.md — ai-bot

## Standing Rules
- **Consult before deciding:** Always consult the user whenever meaningful architectural, design, UX, dependency, or scope decisions need to be made. Never guess silently on consequential trade-offs.
- **Curate this file:** Keep `AGENTS.md` lean and current. Prune obsolete notes and avoid boilerplate.
- **Commit in clean increments:** Commit and push regularly to `ctrl0477/ai-bot` in logical increments.
- **Architecture & domain vocabulary:** Use [GLOSSARY.md](GLOSSARY.md) for domain names and `codebase-design` vocabulary (**module**, **interface**, **implementation**, **depth**, **seam**, **adapter**, **leverage**, **locality**). Avoid "component", "service", "API", or "boundary". Respect settled trade-offs in [docs/adr/](docs/adr/).

## Project Vision
**ai-bot** is a persistent, 24/7 personal AI agent platform grounded in breathable minimalism, native performance, self-extending TypeScript hackability, token efficiency, and semantic TOML theming.

## Workspace Layout
- `crates/ai-bot-protocol` — Wire envelopes, durable Milestones, ephemeral Deltas, SDUI `UiNode` AST, `ThemeToken` enum, and `ts-rs` TypeScript binding export (zero runtime deps).
- `crates/ai-bot-client` — Shared headless client module (GPUI desktop + future mobile): `DaemonTransport` seam (`WsHttpAdapter` + `InMemoryAdapter`), pure `SessionState` replay fold, ergonomic `DaemonClient` / `LiveSession` / `UiCardHandle` facade, and TOML Colourscheme loader (`one-dark`, `gruvbox`, `bamboo`).
- `crates/ai-bot-daemon` — Headless 24/7 server (zero GUI/GPUI deps): `SessionEngine` (SQLite WAL + `AgentRuntime` seam), `ExtensionGatekeeper`, `TriggerScheduler`, and thin Axum `ServerTransport` adapter.
- `crates/ai-bot-desktop` — Native Rust + GPUI desktop shell (macOS & Linux desktop first), auto-spawning local `ai-bot-daemon` over loopback WS when no remote URL is configured.
- `packages/pi-bridge` — Node.js LTS workspace for `@ai-bot/sdk` (consuming `ts-rs` types) and built-in Pi extensions (context/epoch/memory, staging, SDUI helpers).
- `themes/` — Built-in TOML Colourscheme presets (`one-dark.toml`, `gruvbox.toml`, `bamboo.toml`).
- `deploy/` — Headless Linux `Containerfile` and `systemd` unit templates.

## Key Seams (Two-Adapter Discipline)
- **`AgentRuntime` seam** (`ai-bot-daemon`): `PiRpcAdapter` (production single-pipe `\n`-JSONL `pi --mode rpc`) and `FakeAgentAdapter` (tests).
- **`DaemonTransport` seam** (`ai-bot-client`): `WsHttpAdapter` (production local loopback & remote Tailscale/SSH) and `InMemoryAdapter` (in-process tests against real `SessionEngine` + SQLite WAL).
- **`UiRenderer` seam** (`ai-bot-desktop` / future mobile): GPUI desktop adapter and headless snapshot test adapter.
- **No hypothetical seams:** SQLite WAL, local secrets store, and git-backed extensions repo are local-substitutable dependencies owned directly by their deep modules.

## Settled Decisions (ADRs)
- [ADR-0001](docs/adr/0001-workspace-and-seams.md) — 4-crate workspace & hybrid narrow-seam / ergonomic-facade interfaces
- [ADR-0002](docs/adr/0002-pi-rpc-sidecar.md) — Supervised per-session `pi --mode rpc` sidecar on Node.js LTS
- [ADR-0003](docs/adr/0003-sqlite-milestone-log.md) — Durable SQLite WAL Milestones + ephemeral Deltas + ActiveTurnCatchUp
- [ADR-0004](docs/adr/0004-single-pipe-sdui.md) — Single-pipe JSONL SDUI + semantic TOML Colourscheme tokens
- [ADR-0005](docs/adr/0005-epoch-cutoffs-and-memory.md) — Prompt-cache-friendly Epoch Cutoffs & tiered bounded Markdown Memory
