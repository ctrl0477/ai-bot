# ADR-0003: Durable SQLite WAL Milestones + Ephemeral Deltas + Active-Turn Catch-Up

## Status
Accepted

## Context
Clients (local desktop, remote laptops over Tailscale/SSH, future mobile) disconnect and reconnect frequently, including mid-stream during long LLM Turns. Writing every token Delta as a SQLite transaction would bloat the database over years of 24/7 use, while dropping in-flight state would break seamless reconnect.

## Decision
1. Persist semantic **Milestones** (`TurnStarted`, `MessageCompleted`, `ToolStarted`, `ToolCompleted`, `EpochCutoff`, `UiCardEmitted`, `UiActionResolved`, `TurnFinished`, `SessionUpdated`) in SQLite WAL with strictly monotonic per-session `Seq`, committed before live fan-out.
2. Stream high-frequency **Deltas** ephemerally in memory while accumulating them in a per-session `ActiveTurnCatchUp` buffer.
3. Support two attach cursors: `StreamCursor::Tail { limit }` (instant cold-start returning the latest *N* Milestones plus all open Contextual Panels and pending UI dialogs) and `StreamCursor::After(Seq)` (exact reconnect catch-up).
4. Guarantee gapless, duplicate-free attach ordering: durable `ReplayBatch` -> optional `ActiveTurnCatchUp` -> `CaughtUp { watermark_seq }` -> live `Milestone` / `Delta` frames, with server-side lag self-healing if a slow subscriber overflows the broadcast buffer.
5. Store bulky tool stdout/stderr and diffs out-of-band as `Artifact`s fetched lazily via `ReadQuery::Artifact`.

## Consequences
- SQLite stays compact and fast across years of 24/7 Home Stream operation.
- Cold-starts are O(limit), not O(total_history).
- Reconnecting mid-Turn restores the exact streaming buffer with zero gaps and zero duplicated tokens.
