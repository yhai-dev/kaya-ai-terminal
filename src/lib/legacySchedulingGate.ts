import {
  coordinationSchedulingAuthority,
  type SchedulingAuthoritySnapshot,
} from "./coordination";

export const LEGACY_WRITER_GATE_VERSION = "legacy-writer-gate-v1";
export const LEGACY_WRITE_DENIED = "legacy_write_denied";
export const REMOTE_WRITE_DENIED = "remote_write_denied";

// 本地 cutover 在发送 begin 之前冻结旧写者；已在途的 authority 读取也
// 必须在返回后复核，避免旧许可在迁移快照截取之后才写进 localStorage。
let freezeCount = 0;
export function freezeLegacySchedulingWriter(): () => void {
  freezeCount += 1;
  let released = false;
  return () => {
    if (released) return;
    released = true;
    freezeCount -= 1;
  };
}

function isValidWriterEpoch(epoch: unknown): epoch is number {
  return typeof epoch === "number" && Number.isSafeInteger(epoch) && epoch >= 0;
}

export async function requireLegacySchedulingWriter(expectedWriterEpoch?: number): Promise<SchedulingAuthoritySnapshot> {
  try {
    if (freezeCount > 0) throw new Error(LEGACY_WRITE_DENIED);
    const snapshot = await coordinationSchedulingAuthority();
    if (
      freezeCount > 0 ||
      snapshot.authority !== "legacy" || snapshot.tombstone !== false ||
      !isValidWriterEpoch(snapshot.writer_epoch) ||
      (expectedWriterEpoch !== undefined && snapshot.writer_epoch !== expectedWriterEpoch)
    ) {
      throw new Error(LEGACY_WRITE_DENIED);
    }
    return snapshot;
  } catch (error) {
    if (error instanceof Error && error.message === LEGACY_WRITE_DENIED) throw error;
    throw new Error(LEGACY_WRITE_DENIED);
  }
}

export async function gatedLegacyTodoWrite<T>(fallback: T, write: () => T, expectedWriterEpoch?: number): Promise<T> {
  try {
    await requireLegacySchedulingWriter(expectedWriterEpoch);
  } catch {
    console.warn(`[todoList] ${LEGACY_WRITE_DENIED}`);
    return fallback;
  }
  if (freezeCount > 0) return fallback;
  return write();
}

export async function requireRemoteTodoWriter(expectedWriterEpoch?: number): Promise<SchedulingAuthoritySnapshot> {
  try {
    if (freezeCount > 0) throw new Error(REMOTE_WRITE_DENIED);
    const snapshot = await coordinationSchedulingAuthority();
    const allowedAuthority =
      (snapshot.authority === "legacy" && snapshot.tombstone === false) ||
      snapshot.authority === "coordination";
    if (
      freezeCount > 0 ||
      !snapshot ||
      typeof snapshot !== "object" ||
      typeof snapshot.tombstone !== "boolean" ||
      !isValidWriterEpoch(snapshot.writer_epoch) ||
      !allowedAuthority ||
      (expectedWriterEpoch !== undefined && snapshot.writer_epoch !== expectedWriterEpoch)
    ) {
      throw new Error(REMOTE_WRITE_DENIED);
    }
    return snapshot;
  } catch (error) {
    if (error instanceof Error && error.message === REMOTE_WRITE_DENIED) throw error;
    throw new Error(REMOTE_WRITE_DENIED);
  }
}

export async function gatedRemoteTodoWrite<T>(
  fallback: T,
  write: (snapshot: SchedulingAuthoritySnapshot) => T,
  expectedWriterEpoch?: number,
): Promise<T> {
  let snapshot: SchedulingAuthoritySnapshot;
  try {
    snapshot = await requireRemoteTodoWriter(expectedWriterEpoch);
  } catch {
    console.warn(`[todoList] ${REMOTE_WRITE_DENIED}`);
    return fallback;
  }
  if (freezeCount > 0) return fallback;
  return write(snapshot);
}
