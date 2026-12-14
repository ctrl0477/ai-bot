# GLOSSARY.md — ai-bot Domain Vocabulary

Use these canonical domain names consistently across code, tests, wire schemas, and architecture reviews.

- **Session:** An isolated conversational workspace with a unique `SessionId`, optional working directory (`cwd`), model/thinking settings, monotonic per-session `Seq`, and an independently supervised Pi runtime. Multiple clients may attach to the same Session simultaneously.
- **Home Stream:** The guaranteed, immutable default Session (`SessionId::HOME`) serving as the user's continuous personal assistant timeline. Created automatically on daemon boot; cannot be archived or deleted.
- **Turn:** A single prompt-to-completion execution cycle inside a Session (`TurnId`), initiated by a `User` or `Trigger`. At most one Turn is active per Session at a time.
- **Milestone:** A durable, ordered semantic event persisted in SQLite WAL with a strictly monotonic per-session `Seq` (e.g., `TurnStarted`, `MessageCompleted`, `ToolStarted`, `ToolCompleted`, `EpochCutoff`, `UiCardEmitted`, `UiActionResolved`, `TurnFinished`, `SessionUpdated`).
- **Delta:** An ephemeral, high-frequency streaming chunk (`Text`, `Thinking`, `ToolOutput`) with a per-turn `delta_seq`. Broadcast live and held in an in-memory `ActiveTurnCatchUp` buffer until the Turn completes; not stored row-by-row in SQLite.
- **Artifact:** A bulky payload (tool stdout/stderr, raw diff, attachment) stored out-of-band in SQLite under an `ArtifactId` and fetched lazily via `ReadQuery::Artifact` to preserve breathable minimalism and lean live streams.
- **Epoch:** A discrete active-context window within a Session (`EpochId`, starting at 1). All Turns in an Epoch share a stable prompt prefix to maximize LLM provider prompt-cache hit rates.
- **Cutoff:** A user-placed or compaction-triggered divider (`EpochCutoff` Milestone) that advances `EpochId`. Full history stays visible in SQLite and the UI, while active LLM context starts fresh from the new Epoch + bounded Memory.
- **Memory Tier:** Structured long-term Markdown memory split into a strictly size-capped core file (`memory/core.md`, always injected in the immutable system prefix) and topic files (`memory/topics/*.md`, retrieved/updated on demand via tools).
- **UI Card:** A declarative, interactive SDUI element (`UiNode` tree or mapped Pi `extension_ui_request` dialog) rendered inline inside a Session stream using semantic `ThemeToken` keys.
- **Contextual Panel:** An optional, dismissible side/overlay UI surface owned by an extension (`PanelId`) for persistent widgets (e.g., extension diff approval, live status) without cluttering the single-stream canvas.
- **Extension Proposal:** A staged TypeScript extension change written by the agent, verified (`tsc`/lint), presented as an inline diff approval card, and—only upon explicit user approval—committed to the git-backed extensions repo with automatic crash rollback.
- **Trigger:** A persisted autonomous initiator (cron/interval schedule or authenticated inbound webhook) managed by `TriggerScheduler` that dispatches a Turn into a target Session (defaulting to Home Stream).
- **Colourscheme:** A validated TOML file mapping semantic `ThemeToken` keys (`bg.canvas`, `fg.primary`, `accent.primary`, `diff.add`, etc.) to concrete colors. Built-in presets: `one-dark`, `gruvbox`, `bamboo`. Zero hardcoded UI colors are permitted.
