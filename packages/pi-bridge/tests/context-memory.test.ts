import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";

import {
  CORE_MEMORY_SECTION_KEY,
  createContextMemoryExtension,
} from "../src/extensions/context-memory.ts";
import type {
  BeforeAgentStartEvent,
  ExtensionAPI,
  ExtensionContext,
  ExtensionEventMap,
  SessionBeforeCompactEvent,
  SessionCompactEvent,
  ToolDefinition,
} from "../src/extensions/pi-types.ts";
import { MarkdownMemoryStore } from "../src/memory/store.ts";

class FakePiHost implements ExtensionAPI {
  readonly handlers: {
    [K in keyof ExtensionEventMap]?: Array<ExtensionEventMap[K]>;
  } = {};
  readonly tools = new Map<string, ToolDefinition<Record<string, unknown>, unknown>>();
  readonly statuses: Array<{ id: string; text: string | undefined }> = [];

  on<K extends keyof ExtensionEventMap>(event: K, handler: ExtensionEventMap[K]): void {
    const list = (this.handlers[event] ?? []) as Array<ExtensionEventMap[K]>;
    list.push(handler);
    this.handlers[event] = list as never;
  }

  registerTool<TParams = Record<string, unknown>, TDetails = unknown>(
    definition: ToolDefinition<TParams, TDetails>,
  ): void {
    this.tools.set(
      definition.name,
      definition as unknown as ToolDefinition<Record<string, unknown>, unknown>,
    );
  }

  context(sessionId = "home"): ExtensionContext {
    return {
      cwd: process.cwd(),
      ui: {
        setStatus: (id, text) => {
          this.statuses.push({ id, text });
        },
      },
      sessionManager: {
        getSessionId: () => sessionId,
      },
    };
  }

  async emitSessionStart(sessionId = "home"): Promise<void> {
    for (const h of this.handlers.session_start ?? []) {
      await h({ type: "session_start" }, this.context(sessionId));
    }
  }

  async emitBeforeAgentStart(sessionId = "home"): Promise<BeforeAgentStartEvent> {
    const event: BeforeAgentStartEvent = {
      type: "before_agent_start",
      systemPrompt: "base prompt",
      messageType: "user",
      prompt: "hi",
      systemPromptOptions: {
        sections: {},
        promptGuidelines: [],
        appendSystemPrompt: "",
        selectedTools: [],
        hiddenTools: [],
        toolSnippets: {},
        toolGuidelines: {},
        cwd: process.cwd(),
      },
    };
    for (const h of this.handlers.before_agent_start ?? []) {
      await h(event, this.context(sessionId));
    }
    return event;
  }

  async emitSessionBeforeCompact(
    reason: "manual" | "threshold" | "overflow" = "threshold",
  ): Promise<unknown> {
    const event: SessionBeforeCompactEvent = {
      type: "session_before_compact",
      preparation: {
        firstKeptEntryId: "entry-9",
        tokensBefore: 120_000,
        messagesToSummarize: [],
      },
      branchEntries: [],
      reason,
      willRetry: false,
      signal: new AbortController().signal,
    };
    let lastResult: unknown;
    for (const h of this.handlers.session_before_compact ?? []) {
      lastResult = await h(event, this.context());
    }
    return lastResult;
  }

  async emitSessionCompact(
    summary: string,
    reason: "manual" | "threshold" | "overflow" = "threshold",
  ): Promise<void> {
    const event: SessionCompactEvent = {
      type: "session_compact",
      compactionEntry: {
        type: "compaction",
        id: "cmp-1",
        summary,
        firstKeptEntryId: "entry-9",
        tokensBefore: 120_000,
      },
      fromExtension: false,
      reason,
      willRetry: false,
    };
    for (const h of this.handlers.session_compact ?? []) {
      await h(event, this.context("home"));
    }
  }

  async callTool(name: string, params: Record<string, unknown>) {
    const tool = this.tools.get(name);
    if (!tool) {
      throw new Error(`Tool "${name}" not registered`);
    }
    return await tool.execute("call-1", params, undefined, undefined, this.context());
  }
}

const tempDirs: string[] = [];

function makeTempMemoryDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "ai-bot-memory-"));
  tempDirs.push(dir);
  return dir;
}

afterEach(() => {
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop();
    if (dir) {
      rmSync(dir, { recursive: true, force: true });
    }
  }
});

describe("MarkdownMemoryStore", () => {
  it("enforces hard line and byte ceilings on memory/core.md", () => {
    const dir = makeTempMemoryDir();
    const store = new MarkdownMemoryStore(dir, {
      maxCoreLines: 3,
      maxCoreBytes: 64,
    });

    const ok = store.writeCore("# Core\n- Prefers concise answers\n- Theme: bamboo");
    expect(ok.lines).toBe(3);
    expect(store.readCore().content).toContain("Theme: bamboo");

    expect(() => store.writeCore("line 1\nline 2\nline 3\nline 4")).toThrow(
      /exceeds hard line ceiling/,
    );
    expect(() => store.writeCore("x".repeat(80))).toThrow(/exceeds hard byte ceiling/);
  });

  it("rejects path traversal slugs and enforces topic count & byte limits", () => {
    const dir = makeTempMemoryDir();
    const store = new MarkdownMemoryStore(dir, {
      maxTopicBytes: 40,
      maxTopics: 2,
    });

    expect(() => store.writeTopic("../escape", "# bad")).toThrow(/Invalid memory topic slug/);
    expect(() => store.writeTopic("foo/bar", "# bad")).toThrow(/Invalid memory topic slug/);

    store.writeTopic("homelab", "# Homelab\nTailscale");
    store.writeTopic("prefs", "# Prefs\nRust");

    expect(() => store.writeTopic("extra", "# Extra")).toThrow(/Topic limit reached/);
    expect(() => store.writeTopic("prefs", "a".repeat(60))).toThrow(/exceeds hard byte ceiling/);

    expect(store.listTopics().map((t) => t.slug)).toEqual(["homelab", "prefs"]);
    expect(store.search("tailscale")).toEqual([
      { source: "topic:homelab", line: 2, text: "Tailscale" },
    ]);

    expect(store.deleteTopic("prefs")).toBe(true);
    expect(store.readTopic("prefs")).toBeNull();
  });
});

describe("ai-bot-context-memory extension", () => {
  it("freezes memory/core.md in systemPromptOptions.sections across Turns until Epoch compaction", async () => {
    const dir = makeTempMemoryDir();
    const store = new MarkdownMemoryStore(dir);
    store.writeCore("# Profile\n- OS: macOS");
    store.writeTopic("deploy", "# Deployment\nHeadless Linux Podman");

    const host = new FakePiHost();
    const ext = createContextMemoryExtension({ memoryDir: dir, sessionId: "home" });
    ext(host);

    await host.emitSessionStart("home");

    // Turn 1 sees initial frozen core.md + topic index.
    const turn1 = await host.emitBeforeAgentStart("home");
    const sectionTurn1 = turn1.systemPromptOptions.sections[CORE_MEMORY_SECTION_KEY];
    expect(sectionTurn1).toContain("OS: macOS");
    expect(sectionTurn1).toContain("- deploy: Deployment");

    // Agent updates memory/core.md mid-Epoch via memory_write_core.
    const writeRes = await host.callTool("memory_write_core", {
      content: "# Profile\n- OS: macOS\n- Editor: Neovim",
    });
    expect(writeRes.isError).toBeUndefined();
    expect(store.readCore().content).toContain("Editor: Neovim");

    // Turn 2 within the same Epoch MUST keep the exact byte-identical section for prompt-cache hits.
    const turn2 = await host.emitBeforeAgentStart("home");
    expect(turn2.systemPromptOptions.sections[CORE_MEMORY_SECTION_KEY]).toBe(sectionTurn1);

    // Compaction opens a new Epoch, records summary metadata, and refreshes the frozen snapshot.
    await host.emitSessionBeforeCompact("threshold");
    await host.emitSessionCompact("## Goal\nKeep shipping ai-bot", "threshold");

    const recorded = store.readLatestEpochSummary("home");
    expect(recorded?.summary).toContain("Keep shipping ai-bot");
    expect(recorded?.reason).toBe("threshold");

    // Turn 3 in the new Epoch now sees the updated memory/core.md in the system prefix.
    const turn3 = await host.emitBeforeAgentStart("home");
    expect(turn3.systemPromptOptions.sections[CORE_MEMORY_SECTION_KEY]).toContain("Editor: Neovim");
  });

  it("registers all 4 memory tools and handles read/write/search/delete cleanly", async () => {
    const dir = makeTempMemoryDir();
    const host = new FakePiHost();
    createContextMemoryExtension({
      memoryDir: dir,
      bounds: { maxCoreLines: 5, maxCoreBytes: 256 },
    })(host);

    expect([...host.tools.keys()].sort()).toEqual([
      "memory_read",
      "memory_search",
      "memory_write_core",
      "memory_write_topic",
    ]);

    const overLimit = await host.callTool("memory_write_core", {
      content: "1\n2\n3\n4\n5\n6",
    });
    expect(overLimit.isError).toBe(true);
    expect(overLimit.content[0]?.text).toContain("exceeds hard line ceiling");

    const topicWrite = await host.callTool("memory_write_topic", {
      slug: "rust-style",
      content: "# Rust Style\nZero hardcoded UI colors.",
    });
    expect(topicWrite.isError).toBeUndefined();

    const searchRes = await host.callTool("memory_search", { query: "hardcoded" });
    expect(searchRes.content[0]?.text).toContain("[topic:rust-style:2]");

    const readTopic = await host.callTool("memory_read", {
      target: "topic",
      slug: "rust-style",
    });
    expect(readTopic.content[0]?.text).toContain("Zero hardcoded UI colors.");

    const delRes = await host.callTool("memory_write_topic", {
      slug: "rust-style",
      delete: true,
    });
    expect(delRes.content[0]?.text).toContain("Deleted");
  });
});
