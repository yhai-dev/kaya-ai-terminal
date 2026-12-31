import type {
  CoordinationAgentInstanceKey,
  CoordinationEvidence,
  LegacyAcceptance,
  LegacyMandateEvidence,
  LegacyMigrationBatch,
  LegacyMigrationRecord,
} from "./coordination";
import { scrubText } from "./scrubber";
import type { AgentTodo } from "./store";

export const LEGACY_MIGRATION_BATCH_STORAGE_KEY = "kaya.coordination.legacy-migration-batch.v1";
export const MAX_LEGACY_MIGRATION_RECORDS = 512;

export interface LegacyMigrationContext {
  project_id?: string;
  agent_instance?: CoordinationAgentInstanceKey;
  mandate?: LegacyMandateEvidence;
  declared_write_scope?: string[];
  required_resources?: string[];
  terminal_evidence?: CoordinationEvidence;
  acceptance?: LegacyAcceptance;
}

function truncateUtf8(value: string, maxBytes: number): string {
  let bytes = 0;
  let end = 0;
  for (const ch of value) {
    const point = ch.codePointAt(0)!;
    bytes += point < 0x80 ? 1 : point < 0x800 ? 2 : point < 0x10000 ? 3 : 4;
    if (bytes > maxBytes) break;
    end += ch.length;
  }
  return value.slice(0, end);
}

function cleanSummary(value: string): string {
  return truncateUtf8(scrubText(value.trim(), { level: "strict" }).text, 512);
}

async function sha256(value: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(value));
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function legacyState(item: AgentTodo): LegacyMigrationRecord["state"] {
  if (item.state !== "failed") return item.state;
  if (item.failCause === "sensing_failed") return "sensing_failed";
  if (item.failCause === "env_blocked") return "env_blocked";
  return "failed";
}

function isCleanPending(item: AgentTodo): boolean {
  return (
    (item.state === "pending" || item.state === "done") &&
    item.everDispatched === false &&
    item.attempts === 0 &&
    item.dispatchedAt === undefined &&
    item.remoteTaskId === undefined &&
    item.remoteAttempt === undefined &&
    item.adopted !== true &&
    item.adoptedAt === undefined
  );
}

async function migrateRecord(
  item: AgentTodo,
  context: LegacyMigrationContext | undefined,
): Promise<LegacyMigrationRecord> {
  const instance = context?.agent_instance ?? null;
  // 旧 failCause / verdictSummary 可能来自推断、单个 hook 或任务记录丢失，
  // 不能证明进程退出、执行终止或验收。只有本地对账提供的显式证据可导入。
  const terminal = context?.terminal_evidence ?? null;
  const acceptance = context?.acceptance ?? null;
  return {
    source_record_id: item.id,
    goal_summary: cleanSummary(item.title),
    project_id: context?.project_id ?? null,
    agent_instance: instance,
    state: legacyState(item),
    delivery: isCleanPending(item) ? "never_dispatched" : "maybe_delivered",
    adopted: item.adopted === true,
    remote_link: item.remoteLink?.linkState ?? null,
    remote_task_id: item.remoteTaskId ?? null,
    dispatched_at_ms: item.dispatchedAt ?? null,
    attempts: item.attempts,
    fail_cause: item.failCause ?? null,
    declared_write_scope: context?.declared_write_scope ?? [],
    required_resources: context?.required_resources ?? [],
    mandate: context?.mandate ?? null,
    terminal_evidence: terminal,
    acceptance,
  };
}

async function migrationBatchId(records: LegacyMigrationRecord[]): Promise<string> {
  const canonical = [...records]
    .sort((a, b) => a.source_record_id.localeCompare(b.source_record_id))
    .map((record) => JSON.stringify(record))
    .join("\n");
  const fingerprint = await sha256(canonical);
  const persisted = localStorage.getItem(LEGACY_MIGRATION_BATCH_STORAGE_KEY);
  if (persisted) {
    try {
      const value = JSON.parse(persisted) as { fingerprint?: unknown; id?: unknown };
      if (value.fingerprint === fingerprint && typeof value.id === "string" && value.id) {
        return value.id;
      }
    } catch {
      // 损坏的本地批次元数据不能阻断迁移；服务端源哈希仍负责幂等。
    }
  }
  const id = `mig_${crypto.randomUUID()}`;
  localStorage.setItem(LEGACY_MIGRATION_BATCH_STORAGE_KEY, JSON.stringify({ fingerprint, id }));
  return id;
}

export async function buildLegacyMigrationBatch(
  todos: readonly AgentTodo[],
  contexts: Readonly<Record<string, LegacyMigrationContext>> = {},
): Promise<LegacyMigrationBatch> {
  if (todos.length > MAX_LEGACY_MIGRATION_RECORDS) throw new Error("migration_too_large");
  const records = await Promise.all(todos.map((item) => migrateRecord(item, contexts[item.id])));
  return { migration_batch_id: await migrationBatchId(records), records };
}
