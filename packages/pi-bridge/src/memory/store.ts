import { randomUUID } from "node:crypto";
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";

import type { MemoryBounds } from "../generated/MemoryBounds.ts";
import type { MemoryOverview } from "../generated/MemoryOverview.ts";
import type { MemoryTopicContent } from "../generated/MemoryTopicContent.ts";
import type { MemoryTopicSummary } from "../generated/MemoryTopicSummary.ts";

export interface MemoryStoreBounds {
  maxCoreLines: number;
  maxCoreBytes: number;
  maxTopicBytes: number;
  maxTopics: number;
}

export const DEFAULT_MEMORY_BOUNDS: Readonly<MemoryStoreBounds> = Object.freeze({
  maxCoreLines: 120,
  maxCoreBytes: 8_192,
  maxTopicBytes: 32_768,
  maxTopics: 64,
});

export interface MemorySearchHit {
  source: "core" | `topic:${string}`;
  line: number;
  text: string;
}

export interface EpochSummaryRecord {
  sessionId: string;
  reason: "manual" | "threshold" | "overflow";
  summary: string;
  tokensBefore: number;
  recordedAtIso: string;
}

const SLUG_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;

export function parseBoundsFromEnv(env: NodeJS.ProcessEnv = process.env): MemoryStoreBounds {
  return {
    maxCoreLines: parsePositiveInt(
      env.AI_BOT_CORE_MEMORY_MAX_LINES,
      DEFAULT_MEMORY_BOUNDS.maxCoreLines,
    ),
    maxCoreBytes: parsePositiveInt(
      env.AI_BOT_CORE_MEMORY_MAX_BYTES,
      DEFAULT_MEMORY_BOUNDS.maxCoreBytes,
    ),
    maxTopicBytes: parsePositiveInt(
      env.AI_BOT_TOPIC_MEMORY_MAX_BYTES,
      DEFAULT_MEMORY_BOUNDS.maxTopicBytes,
    ),
    maxTopics: parsePositiveInt(env.AI_BOT_MAX_MEMORY_TOPICS, DEFAULT_MEMORY_BOUNDS.maxTopics),
  };
}

function parsePositiveInt(raw: string | undefined, fallback: number): number {
  if (!raw) return fallback;
  const parsed = Number.parseInt(raw.trim(), 10);
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : fallback;
}

export function normalizeMarkdown(raw: string): string {
  const normalized = raw.replace(/\r\n/g, "\n").replace(/\r/g, "\n");
  if (normalized.trim().length === 0) {
    return "";
  }
  return normalized.endsWith("\n") ? normalized : `${normalized}\n`;
}

export function countLines(content: string): number {
  if (content.length === 0) return 0;
  const trimmedTrailing = content.endsWith("\n") ? content.slice(0, -1) : content;
  if (trimmedTrailing.length === 0) return 0;
  return trimmedTrailing.split("\n").length;
}

export function byteLength(content: string): number {
  return Buffer.byteLength(content, "utf8");
}

export function validateTopicSlug(raw: string): string {
  const slug = raw.trim().toLowerCase();
  if (!SLUG_RE.test(slug)) {
    throw new Error(
      `Invalid memory topic slug "${raw}". Slugs must match ${SLUG_RE.source} (lowercase letters, digits, '-' or '_').`,
    );
  }
  return slug;
}

export function extractMarkdownTitle(slug: string, content: string): string {
  for (const rawLine of content.split("\n")) {
    const line = rawLine.trim();
    if (!line) continue;
    if (line.startsWith("#")) {
      const heading = line.replace(/^#+\s*/, "").trim();
      if (heading.length > 0) return heading;
    }
    return line.length > 80 ? `${line.slice(0, 77)}...` : line;
  }
  return slug;
}

function atomicWriteUtf8(targetPath: string, content: string): void {
  mkdirSync(dirname(targetPath), { recursive: true });
  const tmpPath = `${targetPath}.${randomUUID()}.tmp`;
  try {
    writeFileSync(tmpPath, content, { encoding: "utf8", mode: 0o600 });
    renameSync(tmpPath, targetPath);
  } catch (err) {
    try {
      rmSync(tmpPath, { force: true });
    } catch {
      // ignore cleanup failure
    }
    throw err;
  }
}

/**
 * Deep local-filesystem module owning ai-bot's two-tier bounded Markdown Memory:
 * - `<root>/core.md`: strictly bounded persistent core memory injected once per Epoch.
 * - `<root>/topics/<slug>.md`: bounded on-demand topic notes loaded/searched via tools.
 * - `<root>/epochs/<session>.json`: latest compaction summary handoff per Session.
 */
export class MarkdownMemoryStore {
  readonly rootDir: string;
  readonly bounds: MemoryStoreBounds;

  constructor(rootDir: string, bounds: Partial<MemoryStoreBounds> = {}) {
    this.rootDir = resolve(rootDir);
    this.bounds = {
      ...DEFAULT_MEMORY_BOUNDS,
      ...bounds,
    };
  }

  get corePath(): string {
    return join(this.rootDir, "core.md");
  }

  get topicsDir(): string {
    return join(this.rootDir, "topics");
  }

  get epochsDir(): string {
    return join(this.rootDir, "epochs");
  }

  toWireBounds(): MemoryBounds {
    return {
      max_core_lines: this.bounds.maxCoreLines,
      max_core_bytes: BigInt(this.bounds.maxCoreBytes),
      max_topic_bytes: BigInt(this.bounds.maxTopicBytes),
      max_topics: this.bounds.maxTopics,
    };
  }

  readCore(): { content: string; lines: number; bytes: number } {
    if (!existsSync(this.corePath)) {
      return { content: "", lines: 0, bytes: 0 };
    }
    const content = readFileSync(this.corePath, "utf8");
    return {
      content,
      lines: countLines(content),
      bytes: byteLength(content),
    };
  }

  writeCore(rawContent: string): { content: string; lines: number; bytes: number } {
    const content = normalizeMarkdown(rawContent);
    const lines = countLines(content);
    const bytes = byteLength(content);

    if (lines > this.bounds.maxCoreLines) {
      throw new Error(
        `memory/core.md exceeds hard line ceiling (${lines} > ${this.bounds.maxCoreLines} lines). Condense core.md or move detailed notes to a topic file via memory_write_topic.`,
      );
    }
    if (bytes > this.bounds.maxCoreBytes) {
      throw new Error(
        `memory/core.md exceeds hard byte ceiling (${bytes} > ${this.bounds.maxCoreBytes} bytes). Condense core.md or move detailed notes to a topic file via memory_write_topic.`,
      );
    }

    atomicWriteUtf8(this.corePath, content);
    return { content, lines, bytes };
  }

  listTopics(): MemoryTopicSummary[] {
    if (!existsSync(this.topicsDir)) {
      return [];
    }
    const entries = readdirSync(this.topicsDir, { withFileTypes: true });
    const topics: MemoryTopicSummary[] = [];

    for (const entry of entries) {
      if (!entry.isFile() || !entry.name.endsWith(".md")) continue;
      const slug = entry.name.slice(0, -3);
      if (!SLUG_RE.test(slug)) continue;
      const content = readFileSync(join(this.topicsDir, entry.name), "utf8");
      topics.push({
        slug,
        title: extractMarkdownTitle(slug, content),
        lines: countLines(content),
        bytes: BigInt(byteLength(content)),
      });
    }

    topics.sort((a, b) => a.slug.localeCompare(b.slug));
    return topics;
  }

  readTopic(rawSlug: string): MemoryTopicContent | null {
    const slug = validateTopicSlug(rawSlug);
    const filePath = join(this.topicsDir, `${slug}.md`);
    if (!existsSync(filePath)) {
      return null;
    }
    const content = readFileSync(filePath, "utf8");
    return {
      slug,
      title: extractMarkdownTitle(slug, content),
      content,
      lines: countLines(content),
      bytes: BigInt(byteLength(content)),
    };
  }

  writeTopic(rawSlug: string, rawContent: string): MemoryTopicContent {
    const slug = validateTopicSlug(rawSlug);
    const content = normalizeMarkdown(rawContent);
    const bytes = byteLength(content);

    if (bytes > this.bounds.maxTopicBytes) {
      throw new Error(
        `memory/topics/${slug}.md exceeds hard byte ceiling (${bytes} > ${this.bounds.maxTopicBytes} bytes). Trim or split the topic.`,
      );
    }

    const filePath = join(this.topicsDir, `${slug}.md`);
    const alreadyExists = existsSync(filePath);
    if (!alreadyExists) {
      const existingCount = this.listTopics().length;
      if (existingCount >= this.bounds.maxTopics) {
        throw new Error(
          `Topic limit reached (${existingCount} / ${this.bounds.maxTopics}). Delete or consolidate an existing topic before creating "${slug}".`,
        );
      }
    }

    atomicWriteUtf8(filePath, content);
    return {
      slug,
      title: extractMarkdownTitle(slug, content),
      content,
      lines: countLines(content),
      bytes: BigInt(bytes),
    };
  }

  deleteTopic(rawSlug: string): boolean {
    const slug = validateTopicSlug(rawSlug);
    const filePath = join(this.topicsDir, `${slug}.md`);
    if (!existsSync(filePath)) {
      return false;
    }
    unlinkSync(filePath);
    return true;
  }

  overview(): MemoryOverview {
    const core = this.readCore();
    return {
      core_content: core.content,
      core_lines: core.lines,
      core_bytes: BigInt(core.bytes),
      bounds: this.toWireBounds(),
      topics: this.listTopics(),
    };
  }

  search(rawQuery: string, maxResults = 25): MemorySearchHit[] {
    const needle = rawQuery.trim().toLowerCase();
    if (!needle) return [];
    const limit = Math.max(1, Math.min(maxResults, 100));
    const hits: MemorySearchHit[] = [];

    const scan = (source: MemorySearchHit["source"], content: string) => {
      const lines = content.split("\n");
      for (let idx = 0; idx < lines.length; idx += 1) {
        const line = lines[idx] ?? "";
        if (line.toLowerCase().includes(needle)) {
          hits.push({
            source,
            line: idx + 1,
            text: line.trim(),
          });
          if (hits.length >= limit) return;
        }
      }
    };

    const core = this.readCore();
    if (core.content.length > 0) {
      scan("core", core.content);
    }
    if (hits.length >= limit) return hits;

    for (const topic of this.listTopics()) {
      const full = this.readTopic(topic.slug);
      if (full) {
        scan(`topic:${topic.slug}`, full.content);
        if (hits.length >= limit) break;
      }
    }
    return hits;
  }

  /**
   * Formats the Epoch-frozen system prompt section injected into Pi's
   * `systemPromptOptions.sections.ai_bot_core_memory`.
   */
  renderFrozenPromptSection(): string {
    const core = this.readCore();
    const topics = this.listTopics();
    const parts: string[] = [];

    parts.push(
      `Persistent core memory (frozen for this Epoch for prompt-cache stability; ceiling: ${this.bounds.maxCoreLines} lines / ${this.bounds.maxCoreBytes} bytes; current: ${core.lines} lines / ${core.bytes} bytes).`,
    );

    if (core.content.trim().length > 0) {
      parts.push(`\n## memory/core.md\n${core.content.trim()}`);
    } else {
      parts.push(
        "\n## memory/core.md\n(empty — use memory_write_core to store durable user preferences, profile facts, and standing conventions)",
      );
    }

    if (topics.length > 0) {
      const topicLines = topics.map((t) => `- ${t.slug}: ${t.title} (${t.lines} lines)`).join("\n");
      parts.push(`\n## On-Demand Topic Files (use memory_read / memory_search)\n${topicLines}`);
    }

    return parts.join("\n");
  }

  recordEpochSummary(record: EpochSummaryRecord): void {
    const safeSession = record.sessionId.replace(/[^a-zA-Z0-9._-]/g, "-") || "session";
    const filePath = join(this.epochsDir, `${safeSession}.json`);
    atomicWriteUtf8(filePath, `${JSON.stringify(record, null, 2)}\n`);
  }

  readLatestEpochSummary(sessionId: string): EpochSummaryRecord | null {
    const safeSession = sessionId.replace(/[^a-zA-Z0-9._-]/g, "-") || "session";
    const filePath = join(this.epochsDir, `${safeSession}.json`);
    if (!existsSync(filePath)) {
      return null;
    }
    try {
      const parsed = JSON.parse(readFileSync(filePath, "utf8")) as EpochSummaryRecord;
      if (typeof parsed.summary === "string") {
        return parsed;
      }
      return null;
    } catch {
      return null;
    }
  }
}
