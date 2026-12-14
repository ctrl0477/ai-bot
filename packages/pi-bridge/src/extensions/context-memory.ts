import { homedir } from "node:os";
import { join } from "node:path";

import {
  MarkdownMemoryStore,
  type MemoryStoreBounds,
  parseBoundsFromEnv,
} from "../memory/store.ts";
import type {
  ExtensionAPI,
  SessionBeforeCompactEvent,
  SessionBeforeCompactResult,
} from "./pi-types.ts";

export const CORE_MEMORY_SECTION_KEY = "ai_bot_core_memory";

export interface ContextMemoryExtensionOptions {
  memoryDir?: string;
  bounds?: Partial<MemoryStoreBounds>;
  sessionId?: string;
  /** Optional hook override for deterministic tests or custom compaction summarizers. */
  onBeforeCompact?: (
    event: SessionBeforeCompactEvent,
    store: MarkdownMemoryStore,
  ) => SessionBeforeCompactResult | undefined | Promise<SessionBeforeCompactResult | undefined>;
}

function resolveMemoryDir(explicit?: string): string {
  if (explicit && explicit.trim().length > 0) {
    return explicit.trim();
  }
  const envDir = process.env.AI_BOT_MEMORY_DIR?.trim();
  if (envDir && envDir.length > 0) {
    return envDir;
  }
  const dataDir = process.env.AI_BOT_DATA_DIR?.trim();
  if (dataDir && dataDir.length > 0) {
    return join(dataDir, "memory");
  }
  return join(homedir(), ".ai-bot", "memory");
}

/**
 * Factory creating the built-in `ai-bot-context-memory` Pi extension (ADR-0005).
 *
 * Guarantees:
 * 1. **Epoch-frozen prompt prefix:** `memory/core.md` and the compact topic index are snapshotted
 *    once per Epoch (`session_start` / `session_compact`) and injected into
 *    `event.systemPromptOptions.sections.ai_bot_core_memory`. Mid-Epoch memory writes persist
 *    immediately to disk without mutating the leading system prompt prefix.
 * 2. **Hard bounds:** `memory_write_core` and `memory_write_topic` enforce configurable line/byte
 *    and topic-count ceilings so long-term memory stays lean and bounded.
 * 3. **Compaction lifecycle:** Hooks `session_before_compact` and `session_compact` to record
 *    Epoch summary handoffs and refresh the frozen memory snapshot at the new Epoch boundary.
 */
export function createContextMemoryExtension(options: ContextMemoryExtensionOptions = {}) {
  const memoryDir = resolveMemoryDir(options.memoryDir);
  const envBounds = parseBoundsFromEnv(process.env);
  const store = new MarkdownMemoryStore(memoryDir, {
    ...envBounds,
    ...options.bounds,
  });

  return function aiBotContextMemory(pi: ExtensionAPI): void {
    // Captured once per Epoch so every Turn in the Epoch sees a byte-identical system prompt section.
    let frozenSection: string | null = null;
    let coreDirtySinceSnapshot = false;

    const captureEpochSnapshot = (): string => {
      frozenSection = store.renderFrozenPromptSection();
      coreDirtySinceSnapshot = false;
      return frozenSection;
    };

    pi.on("session_start", () => {
      captureEpochSnapshot();
    });

    pi.on("before_agent_start", (event) => {
      if (frozenSection === null) {
        captureEpochSnapshot();
      }
      if (frozenSection !== null) {
        event.systemPromptOptions.sections[CORE_MEMORY_SECTION_KEY] = frozenSection;
      }
    });

    pi.on("session_before_compact", async (event, ctx) => {
      if (options.onBeforeCompact) {
        return await options.onBeforeCompact(event, store);
      }
      ctx.ui?.setStatus?.("ai-bot-memory", `Compacting context (${event.reason})...`);
      return undefined;
    });

    pi.on("session_compact", (event, ctx) => {
      const sessionId =
        options.sessionId ??
        process.env.AI_BOT_SESSION_ID ??
        ctx.sessionManager?.getSessionId?.() ??
        "session";

      store.recordEpochSummary({
        sessionId,
        reason: event.reason,
        summary: event.compactionEntry.summary,
        tokensBefore: event.compactionEntry.tokensBefore,
        recordedAtIso: new Date().toISOString(),
      });

      // Compaction opens a fresh Epoch: refresh the frozen memory snapshot now.
      captureEpochSnapshot();
      ctx.ui?.setStatus?.("ai-bot-memory", undefined);
    });

    pi.registerTool<{ target?: "core" | "topics" | "topic"; slug?: string }>({
      name: "memory_read",
      label: "Read Memory",
      description:
        "Read persistent Markdown memory: 'core' for memory/core.md, 'topics' to list available topic files, or 'topic' with a slug to read memory/topics/<slug>.md.",
      promptSnippet: "Read memory/core.md, list memory topics, or load a topic file on demand",
      promptGuidelines: [
        "Use memory_read with target='topics' or target='topic' to retrieve detailed notes on demand instead of bloating memory/core.md.",
      ],
      parameters: {
        type: "object",
        properties: {
          target: {
            type: "string",
            enum: ["core", "topics", "topic"],
            description: "Which memory tier to inspect (defaults to 'core').",
          },
          slug: {
            type: "string",
            description: "Topic slug when target is 'topic' (e.g. 'preferences' or 'homelab').",
          },
        },
        additionalProperties: false,
      },
      async execute(_toolCallId, params) {
        const target = params.target ?? "core";
        if (target === "core") {
          const core = store.readCore();
          const note = coreDirtySinceSnapshot
            ? "\n\n(Note: core.md was updated during this Epoch; the system prompt prefix stays frozen until the next Epoch Cutoff or Compaction.)"
            : "";
          return {
            content: [
              {
                type: "text",
                text:
                  core.content.length > 0
                    ? `${core.content}\n[${core.lines}/${store.bounds.maxCoreLines} lines, ${core.bytes}/${store.bounds.maxCoreBytes} bytes]${note}`
                    : `(memory/core.md is empty; ceiling: ${store.bounds.maxCoreLines} lines / ${store.bounds.maxCoreBytes} bytes)`,
              },
            ],
            details: {
              target: "core",
              lines: core.lines,
              bytes: core.bytes,
              bounds: store.bounds,
            },
          };
        }

        if (target === "topics") {
          const topics = store.listTopics();
          const text =
            topics.length === 0
              ? "(no topic memory files yet)"
              : topics
                  .map((t) => `- ${t.slug}: ${t.title} (${t.lines} lines, ${t.bytes} bytes)`)
                  .join("\n");
          return {
            content: [{ type: "text", text }],
            details: { target: "topics", count: topics.length },
          };
        }

        if (!params.slug || params.slug.trim().length === 0) {
          return {
            content: [{ type: "text", text: "Error: 'slug' is required when target is 'topic'." }],
            isError: true,
          };
        }

        try {
          const topic = store.readTopic(params.slug);
          if (!topic) {
            return {
              content: [{ type: "text", text: `Memory topic "${params.slug}" not found.` }],
              isError: true,
            };
          }
          return {
            content: [{ type: "text", text: topic.content }],
            details: {
              target: "topic",
              slug: topic.slug,
              lines: topic.lines,
              bytes: Number(topic.bytes),
            },
          };
        } catch (err) {
          return {
            content: [
              {
                type: "text",
                text: `Error: ${err instanceof Error ? err.message : String(err)}`,
              },
            ],
            isError: true,
          };
        }
      },
    });

    pi.registerTool<{ content: string }>({
      name: "memory_write_core",
      label: "Update Core Memory",
      description: `Replace memory/core.md with concise, high-signal durable facts. Strictly capped at ${store.bounds.maxCoreLines} lines and ${store.bounds.maxCoreBytes} bytes.`,
      promptSnippet: "Persist concise long-term facts in strictly bounded memory/core.md",
      promptGuidelines: [
        "Keep memory_write_core concise and structured; move detailed reference notes into memory_write_topic files.",
      ],
      parameters: {
        type: "object",
        properties: {
          content: {
            type: "string",
            description: "Full Markdown content to write to memory/core.md.",
          },
        },
        required: ["content"],
        additionalProperties: false,
      },
      async execute(_toolCallId, params) {
        try {
          const written = store.writeCore(params.content);
          coreDirtySinceSnapshot = true;
          return {
            content: [
              {
                type: "text",
                text: `Updated memory/core.md (${written.lines}/${store.bounds.maxCoreLines} lines, ${written.bytes}/${store.bounds.maxCoreBytes} bytes). Prompt prefix stays frozen for this Epoch and refreshes on the next Cutoff or Compaction.`,
              },
            ],
            details: {
              lines: written.lines,
              bytes: written.bytes,
              bounds: store.bounds,
            },
          };
        } catch (err) {
          return {
            content: [
              {
                type: "text",
                text: `Error: ${err instanceof Error ? err.message : String(err)}`,
              },
            ],
            isError: true,
          };
        }
      },
    });

    pi.registerTool<{ slug: string; content?: string; delete?: boolean }>({
      name: "memory_write_topic",
      label: "Update Topic Memory",
      description: `Create, update, or delete an on-demand Markdown topic file under memory/topics/<slug>.md (max ${store.bounds.maxTopicBytes} bytes per topic, ${store.bounds.maxTopics} topics total).`,
      promptSnippet: "Create, update, or delete an on-demand memory/topics/<slug>.md file",
      promptGuidelines: [
        "Use memory_write_topic for project notes, detailed logs, or reference facts that should be retrieved on demand rather than injected on every Turn.",
      ],
      parameters: {
        type: "object",
        properties: {
          slug: {
            type: "string",
            description: "Topic identifier (lowercase letters, digits, '-' or '_').",
          },
          content: {
            type: "string",
            description: "Full Markdown content for the topic file (required unless delete=true).",
          },
          delete: {
            type: "boolean",
            description: "Set true to delete memory/topics/<slug>.md.",
          },
        },
        required: ["slug"],
        additionalProperties: false,
      },
      async execute(_toolCallId, params) {
        try {
          if (params.delete) {
            const removed = store.deleteTopic(params.slug);
            return {
              content: [
                {
                  type: "text",
                  text: removed
                    ? `Deleted memory/topics/${params.slug.trim().toLowerCase()}.md.`
                    : `Memory topic "${params.slug}" did not exist.`,
                },
              ],
              details: { deleted: removed },
            };
          }

          if (typeof params.content !== "string") {
            return {
              content: [
                {
                  type: "text",
                  text: "Error: 'content' is required unless 'delete' is true.",
                },
              ],
              isError: true,
            };
          }

          const saved = store.writeTopic(params.slug, params.content);
          return {
            content: [
              {
                type: "text",
                text: `Saved memory/topics/${saved.slug}.md (${saved.lines} lines, ${saved.bytes}/${store.bounds.maxTopicBytes} bytes).`,
              },
            ],
            details: {
              slug: saved.slug,
              lines: saved.lines,
              bytes: Number(saved.bytes),
            },
          };
        } catch (err) {
          return {
            content: [
              {
                type: "text",
                text: `Error: ${err instanceof Error ? err.message : String(err)}`,
              },
            ],
            isError: true,
          };
        }
      },
    });

    pi.registerTool<{ query: string; max_results?: number }>({
      name: "memory_search",
      label: "Search Memory",
      description:
        "Search across memory/core.md and all memory/topics/*.md files for a case-insensitive keyword or phrase.",
      promptSnippet: "Search across core and topic Markdown memory files",
      promptGuidelines: [
        "Use memory_search before creating duplicate topics or when recalling prior decisions across Epochs.",
      ],
      parameters: {
        type: "object",
        properties: {
          query: {
            type: "string",
            description: "Keyword or phrase to search for.",
          },
          max_results: {
            type: "number",
            description: "Maximum matching lines to return (default 25, max 100).",
          },
        },
        required: ["query"],
        additionalProperties: false,
      },
      async execute(_toolCallId, params) {
        const hits = store.search(params.query, params.max_results ?? 25);
        if (hits.length === 0) {
          return {
            content: [{ type: "text", text: `No memory matches for "${params.query}".` }],
            details: { hits: [] },
          };
        }
        const formatted = hits.map((h) => `[${h.source}:${h.line}] ${h.text}`).join("\n");
        return {
          content: [{ type: "text", text: formatted }],
          details: { hits },
        };
      },
    });
  };
}

/**
 * Default export loaded directly by Pi via `pi --extension <path>/context-memory.ts`.
 */
export default createContextMemoryExtension();
