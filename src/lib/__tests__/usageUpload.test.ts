// 云端 Token 用量上传的前端包装层(Task 4)。
//
// 口径:
// - 命令顶层参数走 camelCase(Tauri 2 默认映射;Rust 侧是 snake_case
//   结构体参数,不要在前端自己转);
// - **绝不**在 IPC 上带任何用量数据(桶 / 事件 / 账号 / JWT):前端只发
//   「开关」与「同意版本」;
// - 状态事件 `usage-upload:status` 的 payload 与 `usage_upload_get_status`
//   同形;订阅返回 unlisten(组件卸载必须调用)。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { invokeMock, listenMock } from "../../test/setup";
import {
  USAGE_UPLOAD_CONSENT_VERSION,
  subscribeUsageUploadStatus,
  usageUploadBackfillHistory,
  usageUploadGetStatus,
  usageUploadSetEnabled,
  usageUploadSyncNow,
  type UsageUploadStatus,
} from "../usageUpload";

function statusFixture(overrides: Partial<UsageUploadStatus> = {}): UsageUploadStatus {
  return {
    enabled: false,
    consent_required: true,
    consent_version: "",
    // Rust `UsageUploadStatus` 的八个可空字段在 wire 上恒为 `null`
    // (serde 的 Option 序列化),不是「键不存在」—— 前端按 null 读。
    device_id: null,
    bucket_size: null,
    backfill_pending: false,
    last_sync_at: null,
    last_error: null,
    last_result: null,
    last_result_buckets: null,
    last_result_reason: null,
    waiting_until: null,
    revoked: false,
    syncing: false,
    // 2026-10-30 新增的两个固定短码字段(暂停原因 / 回填抑制原因)。
    paused_reason: null,
    backfill_suppression_reason: null,
    backfill_history_available: false,
    ...overrides,
  };
}

describe("usage upload wrappers", () => {
  beforeEach(() => {
    invokeMock.mockReset();
    invokeMock.mockResolvedValue(undefined);
    listenMock.mockReset();
    listenMock.mockImplementation(async () => () => {});
  });

  it("uses camelCase command args and never sends raw usage", async () => {
    await usageUploadSetEnabled(true, "kaya-usage-upload-v2", "reviewed-consent-scope");
    expect(invokeMock).toHaveBeenCalledWith("usage_upload_set_enabled", {
      enabled: true,
      consentVersion: "kaya-usage-upload-v2",
      expectedScope: "reviewed-consent-scope",
    });
    expect(invokeMock).not.toHaveBeenCalledWith(
      "usage_upload_set_enabled",
      expect.objectContaining({ buckets: expect.anything() }),
    );
  });

  it("set_enabled without a consent version sends an explicit null", async () => {
    await usageUploadSetEnabled(false);
    expect(invokeMock).toHaveBeenCalledWith("usage_upload_set_enabled", {
      enabled: false,
      consentVersion: null,
      expectedScope: null,
    });
  });

  it("get_status and sync_now carry no arguments", async () => {
    invokeMock.mockResolvedValue(statusFixture());
    await usageUploadGetStatus();
    await usageUploadSyncNow();
    // setup 里的 invoke mock 恒以 (cmd, args) 两参记录;无参命令的
    // 第二参是 undefined —— 这里断言「没有额外参数」。
    expect(invokeMock).toHaveBeenCalledWith("usage_upload_get_status", undefined);
    expect(invokeMock).toHaveBeenCalledWith("usage_upload_sync_now", undefined);
    expect(invokeMock).toHaveBeenCalledTimes(2);
  });

  it("exposes the consent version constant used by the backend", () => {
    expect(USAGE_UPLOAD_CONSENT_VERSION).toBe("kaya-usage-upload-v2");
  });

  it("backfill_history carries only the reviewed opaque scope", async () => {
    invokeMock.mockResolvedValue(statusFixture());
    await usageUploadBackfillHistory("reviewed-scope");
    // 无参命令:第二参是 undefined —— 绝不带任何用量 / 账号数据。
    expect(invokeMock).toHaveBeenCalledWith("usage_upload_backfill_history", { expectedScope: "reviewed-scope" });
    const [, args] = invokeMock.mock.calls[0]!;
    expect(Object.keys((args ?? {}) as Record<string, unknown>)).toEqual(["expectedScope"]);
  });

  it("passes the backfill availability flag through unchanged", async () => {
    invokeMock.mockResolvedValue(statusFixture({ backfill_history_available: true }));
    const status = await usageUploadGetStatus();
    expect(status.backfill_history_available).toBe(true);
  });

  it("subscribe returns an unlisten and forwards the status payload", async () => {
    const unlisten = vi.fn();
    const handlers: Array<(e: { payload: unknown }) => void> = [];
    listenMock.mockImplementation(async (_event, h) => {
      handlers.push(h);
      return unlisten;
    });
    const seen: UsageUploadStatus[] = [];
    const stop = await subscribeUsageUploadStatus((s) => seen.push(s));
    expect(listenMock).toHaveBeenCalledWith("usage-upload:status", expect.any(Function));
    expect(handlers).toHaveLength(1);
    handlers[0]!({
      payload: statusFixture({ enabled: true, consent_version: USAGE_UPLOAD_CONSENT_VERSION }),
    });
    expect(seen).toHaveLength(1);
    expect(seen[0]!.enabled).toBe(true);
    expect(seen[0]!.consent_version).toBe(USAGE_UPLOAD_CONSENT_VERSION);
    // 组件卸载必须调用 unlisten
    stop();
    expect(unlisten).toHaveBeenCalledTimes(1);
  });

  it("never puts usage payload fields on the wire", async () => {
    await usageUploadSetEnabled(true, USAGE_UPLOAD_CONSENT_VERSION);
    const [, args] = invokeMock.mock.calls[0]!;
    const keys = Object.keys((args ?? {}) as Record<string, unknown>);
    expect(keys.sort()).toEqual(["consentVersion", "enabled", "expectedScope"]);
    for (const forbidden of ["buckets", "events", "accountId", "account_id", "jwt", "token"]) {
      expect(keys).not.toContain(forbidden);
    }
  });

  it("passes the nullable status fields through unchanged (Rust wire 用 null)", async () => {
    invokeMock.mockResolvedValue(
      statusFixture({
        enabled: true,
        consent_version: USAGE_UPLOAD_CONSENT_VERSION,
        device_id: "d_aaaa1111",
        bucket_size: "hour",
        last_sync_at: "2026-10-26T08:00:00Z",
        last_error: "usage_upload_network",
      }),
    );
    const status = await usageUploadGetStatus();
    expect(status.device_id).toBe("d_aaaa1111");
    expect(status.bucket_size).toBe("hour");
    expect(status.last_sync_at).toBe("2026-10-26T08:00:00Z");
    expect(status.last_error).toBe("usage_upload_network");

    // 缺省态:七个可空字段恒为 null(不是 undefined)——
    // Rust serde 的 Option 序列化成 null,前端按 null 判「无」。
    invokeMock.mockResolvedValue(statusFixture());
    const empty = await usageUploadGetStatus();
    expect(empty.device_id).toBeNull();
    expect(empty.bucket_size).toBeNull();
    expect(empty.last_sync_at).toBeNull();
    expect(empty.last_error).toBeNull();
    expect(empty.last_result).toBeNull();
    expect(empty.last_result_buckets).toBeNull();
    expect(empty.waiting_until).toBeNull();
  });
});
