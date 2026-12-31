import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("../tauri", async () => {
  const actual = await vi.importActual<typeof import("../tauri")>("../tauri");
  return {
    ...actual,
    gitProjectResolve: vi.fn(),
  };
});

import { gitProjectResolve, type GitDirIdentity } from "../tauri";
import {
  __resetGitProjectCacheForTests,
  getCachedGitIdentity,
  getGitProjectCacheSnapshot,
  gitProjectCacheVersion,
  invalidateGitProjectCache,
  requestGitProjectResolve,
  subscribeGitProjectCache,
} from "../gitProjectCache";

describe("gitProjectCache", () => {
  beforeEach(() => {
    __resetGitProjectCacheForTests();
    vi.mocked(gitProjectResolve).mockReset();
  });

  afterEach(() => {
    __resetGitProjectCacheForTests();
    vi.useRealTimers();
  });

  it("合并在途并发请求并在返回后通知订阅方", async () => {
    let resolveDeferred!: (v: Record<string, GitDirIdentity>) => void;
    vi.mocked(gitProjectResolve).mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveDeferred = resolve;
        }),
    );

    const listener = vi.fn();
    const unsub = subscribeGitProjectCache(listener);
    const v0 = gitProjectCacheVersion();

    const p1 = requestGitProjectResolve(["/work/a", "/work/a"]);
    const p2 = requestGitProjectResolve(["/work/a"]);
    expect(gitProjectResolve).toHaveBeenCalledTimes(1);
    expect(gitProjectResolve).toHaveBeenCalledWith(["/work/a"]);

    resolveDeferred({
      "/work/a": {
        kind: "git_repo",
        repo_key: "github.com/org/a",
        repo_name: "a",
        display_url: "https://github.com/org/a",
        top_level: "/work/a",
        branch: "main",
      },
    });
    await Promise.all([p1, p2]);

    expect(gitProjectCacheVersion()).toBeGreaterThan(v0);
    expect(listener).toHaveBeenCalledTimes(1);
    expect(getCachedGitIdentity("/work/a")?.kind).toBe("git_repo");

    // TTL 内再次请求命中缓存，不再发 IPC
    await requestGitProjectResolve(["/work/a"]);
    expect(gitProjectResolve).toHaveBeenCalledTimes(1);

    unsub();
  });

  it("乱序返回的旧 force 刷新不得覆盖较新的解析结果", async () => {
    let resolveSlow!: (v: Record<string, GitDirIdentity>) => void;
    let resolveFast!: (v: Record<string, GitDirIdentity>) => void;
    vi.mocked(gitProjectResolve)
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveSlow = resolve;
          }),
      )
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveFast = resolve;
          }),
      );

    const pSlow = requestGitProjectResolve(["/work/a"], { force: true });
    invalidateGitProjectCache("/work/a");
    const pFast = requestGitProjectResolve(["/work/a"], { force: true });

    resolveFast({
      "/work/a": {
        kind: "git_repo",
        repo_key: "github.com/org/a",
        repo_name: "a",
        display_url: "https://github.com/org/a",
        top_level: "/work/a",
        branch: "new-branch",
      },
    });
    await pFast;

    resolveSlow({
      "/work/a": {
        kind: "git_repo",
        repo_key: "github.com/org/a",
        repo_name: "a",
        display_url: "https://github.com/org/a",
        top_level: "/work/a",
        branch: "stale-branch",
      },
    });
    await pSlow;

    const cached = getCachedGitIdentity("/work/a");
    expect(cached?.kind === "git_repo" ? cached.branch : null).toBe("new-branch");
  });

  it("按路径 invalidateGitProjectCache(cwd) 同步清空 snapshot 并通知订阅者，force=true 透传后端", async () => {
    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/work/a": { kind: "directory", canonical_dir: "/work/a" },
    });
    await requestGitProjectResolve(["/work/a"]);
    expect(getGitProjectCacheSnapshot().has("/work/a")).toBe(true);

    const listener = vi.fn();
    const unsub = subscribeGitProjectCache(listener);
    const verBefore = gitProjectCacheVersion();
    invalidateGitProjectCache("/work/a");
    unsub();

    expect(getGitProjectCacheSnapshot().has("/work/a")).toBe(false);
    expect(gitProjectCacheVersion()).toBeGreaterThan(verBefore);
    expect(listener).toHaveBeenCalledTimes(1);

    vi.mocked(gitProjectResolve).mockResolvedValueOnce({
      "/work/a": { kind: "local_git", top_level: "/work/a", branch: "feat/new" },
    });
    await requestGitProjectResolve(["/work/a"], { force: true });
    expect(gitProjectResolve).toHaveBeenLastCalledWith(["/work/a"], { force: true });
  });

  it("超过 64 条路径时按 64 分批调用并合并全部 70 条结果（普通与 force 均覆盖）", async () => {
    const paths = Array.from({ length: 70 }, (_, i) => `/work/repo-${i}`);
    vi.mocked(gitProjectResolve).mockImplementation(async (batch) => {
      expect(batch.length).toBeLessThanOrEqual(64);
      const out: Record<string, GitDirIdentity> = {};
      for (const p of batch) {
        out[p] = { kind: "directory", canonical_dir: p };
      }
      return out;
    });

    await requestGitProjectResolve(paths);
    expect(gitProjectResolve).toHaveBeenCalledTimes(2);
    expect(vi.mocked(gitProjectResolve).mock.calls[0]![0]).toHaveLength(64);
    expect(vi.mocked(gitProjectResolve).mock.calls[1]![0]).toHaveLength(6);

    const snap = getGitProjectCacheSnapshot();
    expect(snap.size).toBe(70);
    expect(snap.get("/work/repo-0")).toEqual({ kind: "directory", canonical_dir: "/work/repo-0" });
    expect(snap.get("/work/repo-69")).toEqual({
      kind: "directory",
      canonical_dir: "/work/repo-69",
    });

    // force=true 同样分批刷新全部 70 条
    vi.mocked(gitProjectResolve).mockClear();
    await requestGitProjectResolve(paths, { force: true });
    expect(gitProjectResolve).toHaveBeenCalledTimes(2);
    expect(vi.mocked(gitProjectResolve).mock.calls[0]![1]).toEqual({ force: true });
    expect(vi.mocked(gitProjectResolve).mock.calls[1]![1]).toEqual({ force: true });
  });

  it("读命中(getCachedGitIdentity)与更新命中均提升条目到 LRU 队尾，淘汰最久未使用的条目", async () => {
    vi.mocked(gitProjectResolve).mockImplementation(async (batch) => {
      const out: Record<string, GitDirIdentity> = {};
      for (const p of batch) {
        out[p] = { kind: "directory", canonical_dir: p };
      }
      return out;
    });

    const initialPaths = Array.from({ length: 256 }, (_, i) => `/lru/repo-${i}`);
    await requestGitProjectResolve(initialPaths);
    expect(getGitProjectCacheSnapshot().size).toBe(256);

    // 读命中 repo-0 与更新命中 repo-1，二者都应被提升；repo-2 与 repo-3 成为最久未使用
    expect(getCachedGitIdentity("/lru/repo-0")).toEqual({ kind: "directory", canonical_dir: "/lru/repo-0" });
    await requestGitProjectResolve(["/lru/repo-1"], { force: true });

    await requestGitProjectResolve(["/lru/repo-256", "/lru/repo-257"]);

    const snap = getGitProjectCacheSnapshot();
    expect(snap.size).toBe(256);
    expect(snap.has("/lru/repo-0")).toBe(true);
    expect(snap.has("/lru/repo-1")).toBe(true);
    expect(snap.has("/lru/repo-2")).toBe(false);
    expect(snap.has("/lru/repo-3")).toBe(false);
    expect(snap.has("/lru/repo-256")).toBe(true);
    expect(snap.has("/lru/repo-257")).toBe(true);
  });

  it("瞬态 IPC 失败按 1s/3s 有界退避自动重试并填充缓存，持续失败在 2 次重试后停止", async () => {
    vi.useFakeTimers();
    const listener = vi.fn();
    const unsub = subscribeGitProjectCache(listener);

    // 1. 瞬态失败 -> 1000ms 自动重试成功并填充缓存、通知订阅方
    vi.mocked(gitProjectResolve)
      .mockRejectedValueOnce(new Error("transient_ipc"))
      .mockResolvedValueOnce({
        "/work/transient": {
          kind: "local_git",
          top_level: "/work/transient",
          branch: "main",
        },
      });

    await requestGitProjectResolve(["/work/transient"]);
    expect(gitProjectResolve).toHaveBeenCalledTimes(1);
    expect(getCachedGitIdentity("/work/transient")).toBeUndefined();

    await vi.advanceTimersByTimeAsync(999);
    expect(gitProjectResolve).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(1);
    expect(gitProjectResolve).toHaveBeenCalledTimes(2);
    expect(getCachedGitIdentity("/work/transient")).toEqual({
      kind: "local_git",
      top_level: "/work/transient",
      branch: "main",
    });
    expect(listener).toHaveBeenCalledTimes(1);

    // 收敛后不再重试
    await vi.advanceTimersByTimeAsync(10_000);
    expect(gitProjectResolve).toHaveBeenCalledTimes(2);

    // 2. 持续失败最多重试 2 次（1000ms + 3000ms = 共 3 次调用）
    vi.mocked(gitProjectResolve).mockClear();
    vi.mocked(gitProjectResolve).mockRejectedValue(new Error("persistent_ipc"));

    await requestGitProjectResolve(["/work/broken"]);
    expect(gitProjectResolve).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(1_000);
    expect(gitProjectResolve).toHaveBeenCalledTimes(2);

    await vi.advanceTimersByTimeAsync(2_999);
    expect(gitProjectResolve).toHaveBeenCalledTimes(2);
    await vi.advanceTimersByTimeAsync(1);
    expect(gitProjectResolve).toHaveBeenCalledTimes(3);

    // 超过 2 次重试后彻底停止
    await vi.advanceTimersByTimeAsync(30_000);
    expect(gitProjectResolve).toHaveBeenCalledTimes(3);

    // 3. invalidateGitProjectCache 取消待重试定时器
    vi.mocked(gitProjectResolve).mockClear();
    vi.mocked(gitProjectResolve).mockRejectedValue(new Error("cancelled_ipc"));
    await requestGitProjectResolve(["/work/cancelled"]);
    expect(gitProjectResolve).toHaveBeenCalledTimes(1);
    invalidateGitProjectCache("/work/cancelled");
    await vi.advanceTimersByTimeAsync(10_000);
    expect(gitProjectResolve).toHaveBeenCalledTimes(1);

    unsub();
  });
});
