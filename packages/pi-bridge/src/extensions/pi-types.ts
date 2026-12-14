/**
 * Grounded structural TypeScript definitions matching `@earendil-works/pi-coding-agent` v1.10.0
 * (`dist/core/extensions/types.d.ts` and `dist/core/system-prompt.d.ts`).
 *
 * Kept dependency-free so extensions run directly under Pi's host runtime (jiti) AND under Vitest
 * without listing host-provided packages in `dependencies`.
 */

export interface TextContentBlock {
  type: "text";
  text: string;
}

export interface AgentToolResult<TDetails = unknown> {
  content: TextContentBlock[];
  details?: TDetails;
  isError?: boolean;
}

export interface ExtensionUIContext {
  notify?(message: string, type?: "info" | "warning" | "error"): void;
  setStatus?(id: string, text: string | undefined): void;
}

export interface ExtensionContext {
  cwd: string;
  ui?: ExtensionUIContext;
  sessionManager?: {
    getSessionId?(): string | undefined;
  };
}

export interface NormalizedBuildSystemPromptOptions {
  sections: Record<string, string>;
  promptGuidelines: string[];
  appendSystemPrompt: string;
  selectedTools: string[];
  hiddenTools: string[];
  toolSnippets: Record<string, string>;
  toolGuidelines: Record<string, string[]>;
  cwd: string;
}

export interface BeforeAgentStartEvent {
  type: "before_agent_start";
  readonly systemPrompt: string;
  systemPromptOptions: NormalizedBuildSystemPromptOptions;
  messageType: "user" | "custom";
  prompt?: string;
}

export interface SessionStartEvent {
  type: "session_start";
  reason?: string;
}

export interface CompactionPreparation {
  firstKeptEntryId: string;
  tokensBefore: number;
  previousSummary?: string;
  messagesToSummarize: unknown[];
}

export interface CompactionResult {
  summary: string;
  firstKeptEntryId: string;
  tokensBefore: number;
  details?: unknown;
}

export interface SessionBeforeCompactEvent {
  type: "session_before_compact";
  preparation: CompactionPreparation;
  branchEntries: unknown[];
  customInstructions?: string;
  reason: "manual" | "threshold" | "overflow";
  willRetry: boolean;
  signal: AbortSignal;
}

export interface SessionBeforeCompactResult {
  cancel?: boolean;
  compaction?: CompactionResult;
}

export interface CompactionEntry {
  type: "compaction";
  id: string;
  summary: string;
  firstKeptEntryId: string;
  tokensBefore: number;
  fromHook?: boolean;
  details?: unknown;
}

export interface SessionCompactEvent {
  type: "session_compact";
  compactionEntry: CompactionEntry;
  fromExtension: boolean;
  reason: "manual" | "threshold" | "overflow";
  willRetry: boolean;
}

export interface JsonSchemaObject {
  type: "object";
  properties: Record<string, unknown>;
  required?: string[];
  additionalProperties?: boolean;
}

export interface ToolDefinition<TParams = Record<string, unknown>, TDetails = unknown> {
  name: string;
  label: string;
  description: string;
  promptSnippet?: string;
  promptGuidelines?: string[];
  parameters: JsonSchemaObject;
  execute(
    toolCallId: string,
    params: TParams,
    signal: AbortSignal | undefined,
    onUpdate: ((partial: AgentToolResult<TDetails>) => void) | undefined,
    ctx: ExtensionContext,
  ): Promise<AgentToolResult<TDetails>>;
}

export interface ExtensionEventMap {
  session_start: (event: SessionStartEvent, ctx: ExtensionContext) => void | Promise<void>;
  before_agent_start: (event: BeforeAgentStartEvent, ctx: ExtensionContext) => void | Promise<void>;
  session_before_compact: (
    event: SessionBeforeCompactEvent,
    ctx: ExtensionContext,
  ) => SessionBeforeCompactResult | undefined | Promise<SessionBeforeCompactResult | undefined>;
  session_compact: (event: SessionCompactEvent, ctx: ExtensionContext) => void | Promise<void>;
}

export interface ExtensionAPI {
  on<K extends keyof ExtensionEventMap>(event: K, handler: ExtensionEventMap[K]): void;
  registerTool<TParams = Record<string, unknown>, TDetails = unknown>(
    definition: ToolDefinition<TParams, TDetails>,
  ): void;
}
