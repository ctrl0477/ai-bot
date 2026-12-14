# ADR-0005: Prompt-Cache-Friendly Discrete Epoch Cutoffs & Tiered Bounded Markdown Memory

## Status
Accepted

## Context
Naive per-turn sliding context windows mutate the start of the prompt on every Turn, invalidating LLM provider prompt caches and inflating token cost. Conversely, unbounded conversation or memory growth degrades quality and cost in a 24/7 personal agent.

## Decision
1. Decouple full visible history (retained indefinitely in SQLite WAL and browsable via `ReadQuery::HistoryPage`) from active LLM context.
2. Use discrete **Epoch Cutoffs**: active LLM context starts strictly from `[System Prompt + memory/core.md] + [Latest Epoch Summary (if any)] + [Messages since Epoch Cutoff]`. Users can insert a visual Cutoff divider manually, or Pi's auto-compaction (`session_before_compact` hook) advances the Epoch at a configurable token threshold.
3. Structure long-term Markdown memory in two tiers managed by a built-in Pi extension:
   - `memory/core.md`: strictly size-capped (configurable token/line ceiling) and injected into the immutable system prefix.
   - `memory/topics/*.md`: retrieved and updated on demand via tools so detailed notes never bloat every Turn's prompt.

## Consequences
- Prompt prefixes remain immutable across Turns within an Epoch, maximizing provider prompt-cache hit rates.
- Users can start fresh context Epochs freely without losing scrollable chat history or long-term continuity.
