// 云端 Token 用量上传 —— 前端包装层(2026-10-26,Task 4)。
//
// 口径(与 Rust 侧 `usage_upload_tauri` 对齐):
// - 命令顶层参数走 **camelCase**(Tauri 2 默认映射;Rust 侧是 snake_case
//   结构体参数,前端**不要**自己转)。JS 传 `{ enabled, consentVersion }`。
// - **绝不**在 IPC 上带任何用量数据(桶 / 事件 / 账号 / JWT):前端只发
//   「开关」与「同意版本」,上传内容全在 Rust 侧本地聚合。
// - 状态事件 `usage-upload:status` 的 payload 与 `usage_upload_get_status`
//   **同形**(同一个 `UsageUploadStatus` 类型),订阅返回 unlisten ——
//   组件卸载必须调用。
// - **无前端轮询**:状态变化由 Rust 侧事件推送;前端只在前端主动需要时
//   查一次(get_status)。
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type UsageUploadResult =
  | "synced"
  | "no_new_data"
  | "waiting_next_bucket"
  | "already_syncing"
  | "skipped"
  | "error";

/** 上传状态(Rust 侧 `UsageUploadStatus` 的镜像)。 */
export interface UsageUploadStatus {
  /** 是否已开启上传。 */
  enabled: boolean;
  /** 是否需要(重新)取得用户同意。 */
  consent_required: boolean;
  /** 已记录的同意版本(空串 = 从未同意)。 */
  consent_version: string;
  /** 设备标识(未落盘时为 null)。 */
  device_id: string | null;
  /** 当前桶粒度(未知时为 null)。 */
  bucket_size: "hour" | "day" | null;
  /** 首次回填是否还没跑完。 */
  backfill_pending: boolean;
  /** 上次成功同步时刻(RFC3339;从未同步过为 null)。 */
  last_sync_at: string | null;
  /** 上次失败的固定码(无失败为 null)。 */
  last_error: string | null;
  /** 最近一轮结果的固定短码。 */
  last_result: UsageUploadResult | null;
  /** 最近成功轮次服务端更新的桶数(仅 synced)。 */
  last_result_buckets: number | null;
  /**
   * `skipped` 的跳过原因固定短码(`cancelled` / `not_consented` /
   * `not_logged_in` / `account_mismatch` / `device_revoked` / `locked`;
   * 其它结果恒为 null)——`cancelled` 之前可能已发出部分批次,其余
   * 都是零发送,前端据此区分文案。
   */
  last_result_reason: string | null;
  /** 等待时的有效同步窗口下界(RFC3339)。 */
  waiting_until: string | null;
  /** 设备是否已被撤销(之后零网络)。 */
  revoked: boolean;
  /** 是否有一轮同步在途。 */
  syncing: boolean;
  /**
   * 上传被暂停的原因(固定短码;null = 未被暂停)。
   *
   * - `account_changed`:检测到账号切换 ⇒ 上传已停、同意作废,需重新
   *   确认开启(此前这条路径完全静默:开关自己变灰、历史不再上传)。
   * - `consent_version_changed`:用户同意过,但同意的是旧版数据说明
   *   (同意版本升级 ⇒ 旧同意作废)⇒ 升级后开关自己变灰。
   * - `revoked`:设备被撤销。
   */
  paused_reason: string | null;
  /**
   * 历史回填(最近 30 天)被抑制的原因(固定短码;null = 未抑制)。
   *
   * `toggle_off` / `account_change` / `revoked`。抑制期间每轮只传当前
   * 桶 —— 界面据此明说「最近 30 天未上传」,避免「已同步 N 个桶」被
   * 读成「历史也传了」。
   */
  backfill_suppression_reason: string | null;
  /**
   * 是否可以**显式要求**回填最近 30 天本机历史(界面据此显示按钮)。
   *
   * 为 true 时用户点了会解除「换账号」的身份隔离(回填抑制 + 事件下界)
   * ⇒ 30 天历史照常上传。**撤销态不会有这个入口**(撤销是明确动作,
   * 不再复活);`toggle_off` 也不会(重开开关本身就恢复回填资格)。
   */
  backfill_history_available: boolean;
  history_scope?: string | null;
  consent_scope?: string | null;
  history_not_before?: string | null;
}

/**
 * 同意版本(与 Rust 侧 `USAGE_UPLOAD_CONSENT_VERSION` 同值)。
 *
 * 换版本 = 旧同意作废(用户要重新点一次同意)。
 */
export const USAGE_UPLOAD_CONSENT_VERSION = "kaya-usage-upload-v2";

/** 查当前上传状态(零网络)。 */
export function usageUploadGetStatus(): Promise<UsageUploadStatus> {
  return invoke<UsageUploadStatus>("usage_upload_get_status");
}

/**
 * 开关云端用量上传。
 *
 * - `enabled = true` 必须带当前 `consentVersion`,否则后端返回
 *   `usage_upload_consent_required`;未登录返回
 *   `usage_upload_login_required`。
 * - `enabled = false` 只是本机停传(不删云端数据,也没有云端 DELETE)。
 */
export function usageUploadSetEnabled(
  enabled: boolean,
  consentVersion?: string,
  expectedScope?: string | null,
): Promise<UsageUploadStatus> {
  return invoke<UsageUploadStatus>("usage_upload_set_enabled", {
    enabled,
    consentVersion: consentVersion ?? null,
    expectedScope: expectedScope ?? null,
  });
}

/**
 * 手动同步一轮。
 *
 * 同一时刻只跑一轮(进程内单飞);失败码在返回状态的 `last_error` 里。
 */
export function usageUploadSyncNow(): Promise<UsageUploadStatus> {
  return invoke<UsageUploadStatus>("usage_upload_sync_now");
}

/**
 * **显式要求**回填最近 30 天本机历史(解除「换账号」身份隔离的回填
 * 抑制 + 事件下界)。
 *
 * 这是唯一能解除该隔离的用户动作入口 —— 调用方必须先向用户明示后果
 * (「这会上传本机记录的历史用量」),用户确认后才调它。
 *
 * 撤销态会被后端拒绝(`usage_upload_device_revoked`);未同意 / 未登录
 * 分别被拒(`usage_upload_consent_required` / `usage_upload_login_required`)。
 */
export function usageUploadBackfillHistory(expectedScope: string): Promise<UsageUploadStatus> {
  return invoke<UsageUploadStatus>("usage_upload_backfill_history", { expectedScope });
}

/**
 * 订阅上传状态事件。
 *
 * 返回 unlisten —— 组件卸载必须调用(否则监听器泄漏)。
 */
export function subscribeUsageUploadStatus(
  handler: (status: UsageUploadStatus) => void,
): Promise<UnlistenFn> {
  return listen<UsageUploadStatus>("usage-upload:status", (event) => {
    handler(event.payload);
  });
}
