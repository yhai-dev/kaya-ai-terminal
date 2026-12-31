// 前端只读 Git 身份异步缓存（2026-11-30 项目维度侧栏归组）。
// 按原始 cwd 字符串索引，单飞合并在途请求、30s TTL、换代防旧请求乱序覆写。

import { gitProjectResolve, type GitDirIdentity } from "./tauri";

const CACHE_TTL_MS = 30_000;
const CACHE_MAX_ENTRIES = 256;
// 与 Rust `git_project_tauri::RESOLVE_BATCH_MAX` 对齐：单次 IPC 最多 64 条去重路径，
// 超过时前端按 64 分批并合并结果，避免尾部路径被静默丢弃或触发超限拒绝。
const RESOLVE_BATCH_SIZE = 64;
const RESOLVE_RETRY_DELAYS_MS = [1_000, 3_000] as const;

interface CacheEntry {
  identity: GitDirIdentity;
  fetchedAt: number;
  generation: number;
}

const cache = new Map<string, CacheEntry>();
const pathGenerations = new Map<string, number>();
const inFlight = new Map<string, Promise<void>>();
const retryCounts = new Map<string, number>();
const retryTimers = new Map<string, ReturnType<typeof setTimeout>>();
const subscribers = new Set<() => void>();

function clearPathRetry(path: string, resetCount = true): void {
  const timer = retryTimers.get(path);
  if (timer !== undefined) {
    clearTimeout(timer);
    retryTimers.delete(path);
  }
  if (resetCount) {
    retryCounts.delete(path);
  }
}

function clearAllRetries(): void {
  for (const timer of retryTimers.values()) {
    clearTimeout(timer);
  }
  retryTimers.clear();
  retryCounts.clear();
}
let version = 0;
let snapshotCache: ReadonlyMap<string, GitDirIdentity> | null = null;

function notify(): void {
  version++;
  snapshotCache = null;
  for (const fn of Array.from(subscribers)) fn();
}

export function subscribeGitProjectCache(fn: () => void): () => void {
  subscribers.add(fn);
  return () => {
    subscribers.delete(fn);
  };
}

export function gitProjectCacheVersion(): number {
  return version;
}

export function getCachedGitIdentity(cwd: string): GitDirIdentity | undefined {
  const entry = cache.get(cwd);
  if (!entry) return undefined;
  cache.delete(cwd);
  cache.set(cwd, entry);
  return entry.identity;
}

export function getGitProjectCacheSnapshot(): ReadonlyMap<string, GitDirIdentity> {
  if (!snapshotCache) {
    const next = new Map<string, GitDirIdentity>();
    for (const [k, v] of cache) next.set(k, v.identity);
    snapshotCache = next;
  }
  return snapshotCache;
}

export function invalidateGitProjectCache(cwd?: string): void {
  if (cwd === undefined) {
    for (const k of new Set([
      ...cache.keys(),
      ...inFlight.keys(),
      ...pathGenerations.keys(),
      ...retryTimers.keys(),
      ...retryCounts.keys(),
    ])) {
      pathGenerations.set(k, (pathGenerations.get(k) ?? 0) + 1);
    }
    clearAllRetries();
    cache.clear();
    inFlight.clear();
    notify();
    return;
  }
  const key = cwd.trim();
  if (!key) return;
  pathGenerations.set(key, (pathGenerations.get(key) ?? 0) + 1);
  clearPathRetry(key, true);
  const hadEntry = cache.delete(key);
  const hadFlight = inFlight.delete(key);
  if (hadEntry || hadFlight) {
    notify();
  }
}

function sameIdentity(a: GitDirIdentity | undefined, b: GitDirIdentity): boolean {
  if (!a || a.kind !== b.kind) return false;
  switch (a.kind) {
    case "git_repo":
      return (
        b.kind === "git_repo" &&
        a.repo_key === b.repo_key &&
        a.repo_name === b.repo_name &&
        a.display_url === b.display_url &&
        a.top_level === b.top_level &&
        a.branch === b.branch
      );
    case "local_git":
      return b.kind === "local_git" && a.top_level === b.top_level && a.branch === b.branch;
    case "directory":
      return b.kind === "directory" && a.canonical_dir === b.canonical_dir;
    case "unavailable":
      return b.kind === "unavailable";
  }
}

export function requestGitProjectResolve(
  cwds: readonly string[],
  options?: { force?: boolean },
): Promise<void> {
  return requestGitProjectResolveInternal(cwds, options, false);
}

async function requestGitProjectResolveInternal(
  cwds: readonly string[],
  options?: { force?: boolean },
  fromRetry = false,
): Promise<void> {
  const now = Date.now();
  const force = options?.force === true;
  const unique = Array.from(new Set(cwds.map((c) => c.trim()).filter(Boolean)));
  if (unique.length === 0) return;

  const waitPromises: Promise<void>[] = [];
  const toFetch: string[] = [];

  for (const path of unique) {
    const existingFlight = inFlight.get(path);
    if (existingFlight && !force) {
      waitPromises.push(existingFlight);
      continue;
    }
    const existing = cache.get(path);
    if (!force && existing && now - existing.fetchedAt < CACHE_TTL_MS) {
      cache.delete(path);
      cache.set(path, existing);
      continue;
    }
    toFetch.push(path);
  }

  if (toFetch.length > 0) {
    for (let offset = 0; offset < toFetch.length; offset += RESOLVE_BATCH_SIZE) {
      const chunk = toFetch.slice(offset, offset + RESOLVE_BATCH_SIZE);
      const requestGen = new Map<string, number>();
      for (const path of chunk) {
        clearPathRetry(path, !fromRetry);
        const nextGen = (pathGenerations.get(path) ?? 0) + 1;
        pathGenerations.set(path, nextGen);
        requestGen.set(path, nextGen);
      }

      let chunkPromise!: Promise<void>;
      chunkPromise = (async () => {
        try {
          const resolved = force
            ? await gitProjectResolve(chunk, { force: true })
            : await gitProjectResolve(chunk);
          let changed = false;
          const doneAt = Date.now();
          for (const path of chunk) {
            const gen = requestGen.get(path) ?? 0;
            if ((pathGenerations.get(path) ?? 0) !== gen) {
              continue; // 旧请求迟到，忽略
            }
            clearPathRetry(path, true);
            const identity = resolved[path];
            if (!identity) continue;
            const prev = cache.get(path);
            if (!prev || !sameIdentity(prev.identity, identity)) {
              changed = true;
            }
            if (prev) {
              cache.delete(path);
            } else if (cache.size >= CACHE_MAX_ENTRIES) {
              const oldestKey = cache.keys().next().value;
              if (oldestKey !== undefined) cache.delete(oldestKey);
            }
            cache.set(path, { identity, fetchedAt: doneAt, generation: gen });
          }
          if (changed) notify();
        } catch {
          // IPC 失败时保持原目录回落，并在代际未变更时按有界退避（1s/3s，最多 2 次）自动重试
          for (const path of chunk) {
            const gen = requestGen.get(path) ?? 0;
            if ((pathGenerations.get(path) ?? 0) !== gen) {
              continue;
            }
            const attempts = retryCounts.get(path) ?? 0;
            if (attempts >= RESOLVE_RETRY_DELAYS_MS.length) {
              continue;
            }
            const delay = RESOLVE_RETRY_DELAYS_MS[attempts]!;
            retryCounts.set(path, attempts + 1);
            clearPathRetry(path, false);
            const timer = setTimeout(() => {
              if (retryTimers.get(path) === timer) {
                retryTimers.delete(path);
              }
              if ((pathGenerations.get(path) ?? 0) !== gen) {
                return;
              }
              void requestGitProjectResolveInternal(
                [path],
                force ? { force: true } : undefined,
                true,
              );
            }, delay);
            retryTimers.set(path, timer);
          }
        } finally {
          for (const path of chunk) {
            if (inFlight.get(path) === chunkPromise) {
              inFlight.delete(path);
            }
          }
        }
      })();

      for (const path of chunk) {
        inFlight.set(path, chunkPromise);
      }
      waitPromises.push(chunkPromise);
    }
  }

  if (waitPromises.length > 0) {
    await Promise.all(waitPromises);
  }
}

export function __resetGitProjectCacheForTests(): void {
  clearAllRetries();
  cache.clear();
  pathGenerations.clear();
  inFlight.clear();
  subscribers.clear();
  version = 0;
  snapshotCache = null;
}
