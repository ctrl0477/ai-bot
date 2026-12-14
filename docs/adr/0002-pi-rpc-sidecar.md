# ADR-0002: Supervised Per-Session Pi RPC Sidecar on Node.js LTS

## Status
Accepted

## Context
`ai-bot` relies on Pi (`@earendil-works/pi-coding-agent`) for the agent loop, multi-provider LLM catalog, native auto-compaction, and TypeScript extension ecosystem. We must integrate Pi reliably with the 24/7 headless Rust daemon while protecting sessions from extension crashes and provider secret leaks.

## Decision
1. Run one supervised `pi --mode rpc` subprocess on Node.js LTS per **active** Session behind `SessionEngine`'s `AgentRuntime` seam (`PiRpcAdapter` in production, `FakeAgentAdapter` in tests).
2. Frame stdin/stdout strictly on `\n`-delimited JSONL (never generic Unicode line splitters).
3. Hibernate idle sidecars transparently after a configurable timeout (when no Turn or blocking UI dialog is active) and respawn against the Session's current Epoch on the next Turn or Trigger.
4. Store provider API keys and Pi OAuth credentials in a restricted daemon secrets store, injecting them only into the Pi LLM runtime and stripping them from agent shell/tool subprocesses.

## Consequences
- 100% compatibility with upstream Pi TypeScript extensions, compaction hooks (`session_before_compact`), and multi-provider adapters.
- Process isolation prevents a misbehaving extension in one Session from crashing other Sessions or the daemon.
- Idle hibernation keeps 24/7 memory overhead bounded even with many named Sessions.
