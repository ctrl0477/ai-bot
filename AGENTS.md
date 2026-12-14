# AGENTS.md — ai-bot

## Standing Rules
- **Consult before deciding:** Always consult the user whenever meaningful architectural, design, UX, dependency, or scope decisions need to be made. Never guess silently on consequential trade-offs.
- **Curate this file:** Update `AGENTS.md` as architectural decisions, conventions, and project layout solidify. Prune obsolete notes and avoid boilerplate.
- **Commit in clean increments:** Commit and push regularly to `ctrl0477/ai-bot` in logical increments that document progress and design decisions.

## Project Vision
**ai-bot** is a persistent, 24/7 personal AI agent platform grounded in minimalism, performance, extensibility, and token efficiency.

### Core Principles
- **Breathable minimalism:** Show only what is needed right now; use progressive disclosure for noisy details (tool calls, diffs, reasoning traces) and strong keyboard ergonomics.
- **Uniform local & remote architecture:** A single headless 24/7 daemon (Linux-ready, zero GUI dependencies) serves both local desktop and remote clients identically.
- **Native performance:** Lean native foundations over Electron/WebView.
- **Hackable & self-extending:** TypeScript extensions authored by users or in-chat by the agent, guarded by explicit approval/rollback safety boundaries.
- **Token efficiency:** Decouple full visible history from active LLM context, favor prompt-cache-friendly compaction/cutoffs, and use structured, bounded Markdown memory.
- **Semantic theming:** Zero hardcoded UI colors; every native and extension-rendered element binds to semantic colour keys from a TOML colourscheme (`one-dark`, `gruvbox`, `bamboo`).

## Target Stack (Initial Anchors — Pending Design Alignment)
- **Headless daemon:** Rust (lifecycle, client connections, persistence/event replay, scheduling/triggers, security boundaries).
- **Agent loop:** Pi (RPC/extension model, native auto-compaction, TypeScript extensions).
- **Desktop client:** Rust + GPUI, including declarative server-driven UI primitives for agents/extensions.
- **Mobile (future):** Shared Rust protocol/state core reusable by thin native mobile shells.

## Architectural Decisions
*(To be populated as design decisions are locked in.)*
