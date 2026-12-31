// SettingsDataSharing —— 云端 Token 用量上传(consent / 状态 / 撤销)Task 5。
//
// 口径(与 brief 一致):
// - **未登录不渲染开启卡**(上传需要登录态 + 账号绑定);
// - **确认预览前零调用**:勾选开关只展开数据范围预览,不得调
//   `usage_upload_set_enabled`;用户点「确认并开启」才调;
// - **关闭与开启一样容易**:关开关是一次点击立即生效(不等确认),
//   且**不宣称删除了云端数据**(网站当前无撤销入口，历史设备清理另待外部跟进);
// - 状态事件(`usage-upload:status`)更新视图;**旧响应不得覆盖新操作**
//   (异步代际闸);
// - **设备注册字段也进预览清单**:`platform`(OS 家族 macos / windows /
//   linux)与 `app_version` 实际随 `POST /user/devices` 发出,必须在
//   **确认之前**的「会上传」清单里逐字列出,并注明只随设备注册发送;
// - 组件卸载必须 unlisten(监听器不泄漏)。
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import {
  render,
  screen,
  fireEvent,
  cleanup,
  waitFor,
  act,
  within,
} from "@testing-library/react";

const usageMocks = vi.hoisted(() => ({
  getStatus: vi.fn(),
  setEnabled: vi.fn(),
  syncNow: vi.fn(),
  backfillHistory: vi.fn(),
  subscribe: vi.fn(),
}));

vi.mock("../../lib/usageUpload", () => ({
  USAGE_UPLOAD_CONSENT_VERSION: "kaya-usage-upload-v2",
  usageUploadGetStatus: usageMocks.getStatus,
  usageUploadSetEnabled: usageMocks.setEnabled,
  usageUploadSyncNow: usageMocks.syncNow,
  usageUploadBackfillHistory: usageMocks.backfillHistory,
  subscribeUsageUploadStatus: usageMocks.subscribe,
}));

vi.mock("../../lib/tauri", async () => {
  const actual =
    await vi.importActual<typeof import("../../lib/tauri")>("../../lib/tauri");
  return { ...actual, STAGING: false as boolean };
});

const storeState = { analyticsEnabled: true };
const setAnalyticsEnabled = vi.fn();
vi.mock("../../lib/store", () => ({
  useStore: <T,>(selector: (s: unknown) => T): T =>
    selector({ analyticsEnabled: storeState.analyticsEnabled, setAnalyticsEnabled }),
}));

const confirmMock = vi.hoisted(() =>
  vi.fn(async (_opts: { message: string; title?: string }) => true),
);
vi.mock("../../lib/confirmDialog", () => ({ askConfirm: confirmMock }));

import { useAuth } from "../../lib/auth";
import { setTestLocale } from "../../test/setup";
import { SettingsDataSharing } from "../SettingsDataSharing";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

type Status = {
  enabled: boolean;
  consent_required: boolean;
  consent_version: string;
  device_id: string | null;
  bucket_size: string | null;
  backfill_pending: boolean;
  last_sync_at: string | null;
  last_error: string | null;
  last_result: string | null;
  last_result_buckets: number | null;
  last_result_reason: string | null;
  waiting_until: string | null;
  revoked: boolean;
  syncing: boolean;
  paused_reason: string | null;
  backfill_suppression_reason: string | null;
  backfill_history_available: boolean;
  history_scope?: string | null;
  consent_scope?: string | null;
  history_not_before?: string | null;
};

/** brief 给定的状态 fixture 形状 + Rust wire 的可空字段。 */
function statusFixture(patch: Partial<Status> = {}): Status {
  return {
    enabled: false,
    consent_required: true,
    consent_version: "kaya-usage-upload-v2",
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
    paused_reason: null,
    backfill_suppression_reason: null,
    backfill_history_available: false,
    history_scope: "fixture-history-scope",
    consent_scope: "fixture-consent-scope",
    history_not_before: null,
    ...patch,
  };
}

/**
 * 组件期望的展示形态:UTC RFC3339 → **本机时区**的可读本地时间。
 *
 * 与组件同款口径(`new Date(iso).toLocaleString()`),但断言必须**自己**
 * 算一遍 —— 不能引用组件内部函数,否则实现与断言会一起漂。
 */
function localTime(iso: string): string {
  return new Date(iso).toLocaleString();
}

function mockStatus(patch: Partial<Status>) {
  usageMocks.getStatus.mockResolvedValue(statusFixture(patch));
}

/** 挂载查询与订阅补查共用可控响应，显式区分占位与状态落定。 */
function mockPendingStatus(patch: Partial<Status>) {
  let resolveStatus!: (status: Status) => void;
  const response = new Promise<Status>((resolve) => {
    resolveStatus = resolve;
  });
  usageMocks.getStatus.mockReturnValue(response);
  return () => resolveStatus(statusFixture(patch));
}

type Snapshot = NonNullable<ReturnType<typeof useAuth.getState>["snapshot"]>;

function setLoggedIn() {
  const snapshot: Snapshot = {
    user_id: "usr_test",
    provider: "wechat",
    nickname: "test",
    email: "user-Dx8BYHWO@example.com",
    plan: "monthly",
    status: "active",
    has_access: true,
    trial_started_at: null,
    trial_expires_at: null,
    subscription_expires_at: "2099-01-01T00:00:00Z",
    verified_at: new Date().toISOString(),
  };
  useAuth.setState({
    snapshot,
    lastFetchedAt: Date.now(),
    requestSettingsOpen: false,
  });
}

function setLoggedOut() {
  useAuth.setState({
    snapshot: null,
    lastFetchedAt: null,
    requestSettingsOpen: false,
  });
}

/** 事件订阅的 handler(用于推 `usage-upload:status` 事件)。 */
let eventHandler: ((s: Status) => void) | null = null;
let unlistenMock = vi.fn();

describe("SettingsDataSharing 云端 Token 用量上传卡", () => {
  beforeEach(() => {
    cleanup();
    storeState.analyticsEnabled = true;
    setAnalyticsEnabled.mockClear();
    usageMocks.getStatus.mockReset();
    usageMocks.setEnabled.mockReset();
    usageMocks.syncNow.mockReset();
    usageMocks.subscribe.mockReset();
    usageMocks.backfillHistory.mockReset();
    confirmMock.mockReset();
    confirmMock.mockResolvedValue(true);
    eventHandler = null;
    unlistenMock = vi.fn();
    usageMocks.subscribe.mockImplementation(async (handler) => {
      eventHandler = handler;
      return unlistenMock;
    });
    mockStatus({ enabled: false, consent_required: true });
    setLoggedIn();
  });

  afterEach(() => {
    resolveDraftLeave("continue");
    cleanup();
    setLoggedOut();
  });

  it("离开上传预览只有放弃，不隐式开启或回填历史", async () => {
    render(<SettingsNavigationHarness><SettingsDataSharing /></SettingsNavigationHarness>);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(() => expect(getDraftLeave()?.canSave).toBe(false));
    await act(async () => resolveDraftLeave("continue"));
    expect(screen.getByTestId("usage-upload-preview")).toBeVisible();
    fireEvent.click(screen.getByText("Leave editor"));
    await act(async () => resolveDraftLeave("discard"));
    expect(screen.getByText("Destination reached")).toBeVisible();
    expect(usageMocks.setEnabled).not.toHaveBeenCalled();
    expect(usageMocks.backfillHistory).not.toHaveBeenCalled();
    expect(usageMocks.syncNow).not.toHaveBeenCalled();
  });

  it("未登录的数据共享不加载上传状态或订阅", () => {
    setLoggedOut();
    render(<SettingsDataSharing />);
    expect(screen.getByTestId("settings-analytics-enabled")).toBeEnabled();
    expect(screen.queryByTestId("usage-upload-card")).toBeNull();
    expect(usageMocks.getStatus).not.toHaveBeenCalled();
    expect(usageMocks.subscribe).not.toHaveBeenCalled();
  });

  it("does not enable until the user confirms the data preview", async () => {
    mockStatus({ enabled: false, consent_required: true });
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    expect(screen.getByText(/prompt|回复内容/)).toBeInTheDocument();
    expect(usageMocks.setEnabled).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    await waitFor(() =>
      expect(usageMocks.setEnabled).toHaveBeenCalledWith(
        true,
        "kaya-usage-upload-v2",
        "fixture-consent-scope",
      ),
    );
  });

  it("revoked state explains that a new device needs explicit consent", async () => {
    mockStatus({ enabled: false, revoked: true, consent_required: true });
    render(<SettingsDataSharing />);
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-revoked")).toBeVisible(),
    );
  });

  it("点击开关:预览与展开反馈可见;再点不会误关;确认才开启", async () => {
    mockStatus({ enabled: false, consent_required: true });
    usageMocks.setEnabled.mockResolvedValue(
      statusFixture({ enabled: true, consent_required: false }),
    );
    render(<SettingsDataSharing />);
    const toggle = screen.getByTestId("usage-upload-enabled");
    // 展开语义对辅助技术可见(aria-expanded / aria-controls 指向面板 id)。
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveAttribute("aria-controls", "usage-upload-preview");

    // 点击 → 预览 + 展开反馈可见(开关呈「待确认」选中态,不再是「点了没反应」)。
    await waitFor(() => expect(toggle).toBeEnabled());
    fireEvent.click(toggle);
    expect(screen.getByTestId("usage-upload-preview")).toBeVisible();
    expect(screen.getByTestId("usage-upload-toggle-feedback")).toBeVisible();
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(toggle).toBeChecked();
    expect(usageMocks.setEnabled).not.toHaveBeenCalled();

    // 再点一次 → **不得**误判成「关闭上传」(按真实 enabled 分支)。
    await waitFor(() => expect(toggle).toBeEnabled());
    fireEvent.click(toggle);
    expect(usageMocks.setEnabled).not.toHaveBeenCalled();
    expect(screen.getByTestId("usage-upload-preview")).toBeVisible();

    // 确认才真正开启。
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    await waitFor(() =>
      expect(usageMocks.setEnabled).toHaveBeenCalledWith(
        true,
        "kaya-usage-upload-v2",
        "fixture-consent-scope",
      ),
    );
  });

  it("操作失败只展示干净的固定错误码,不泄露原始错误串", async () => {
    mockStatus({ enabled: false, consent_required: true });
    usageMocks.setEnabled.mockRejectedValueOnce(
      new Error("usage_upload_state_io raw-body=/Users/me/secret-token-abc"),
    );
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    const err = await screen.findByTestId("usage-upload-error");
    expect(err).toHaveAttribute("data-error-code", "usage_upload_state_io");
    // 可见文本不得含 `Error:` 前缀,也不得含原始错误体 / 路径 / 令牌。
    expect(err).not.toHaveTextContent(/Error:/);
    expect(err).not.toHaveTextContent(/raw-body/);
    expect(err).not.toHaveTextContent(/secret-token-abc/);
    expect(err).not.toHaveTextContent(/\/Users\/me/);
  });

  it("未登录错误给出可读原因(只显示固定码)", async () => {
    mockStatus({ enabled: false, consent_required: true });
    usageMocks.setEnabled.mockRejectedValueOnce(
      new Error("usage_upload_login_required"),
    );
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    const err = await screen.findByTestId("usage-upload-error");
    expect(err).toHaveAttribute("data-error-code", "usage_upload_login_required");
    expect(err).toHaveTextContent(/登录/);
    expect(err).not.toHaveTextContent(/Error:/);
  });

  it("同意版本不符给出可读原因(只显示固定码)", async () => {
    mockStatus({ enabled: false, consent_required: true });
    usageMocks.setEnabled.mockRejectedValueOnce(
      new Error("usage_upload_consent_required"),
    );
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    const err = await screen.findByTestId("usage-upload-error");
    expect(err).toHaveAttribute("data-error-code", "usage_upload_consent_required");
    expect(err).not.toHaveTextContent(/Error:/);
  });

  it("未知错误归通用固定码,原始消息不外泄", async () => {
    mockStatus({ enabled: false, consent_required: true });
    usageMocks.setEnabled.mockRejectedValueOnce(
      new Error("boom arbitrary internal message"),
    );
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    const err = await screen.findByTestId("usage-upload-error");
    expect(err).toHaveAttribute("data-error-code", "usage_upload_unknown");
    expect(err).not.toHaveTextContent(/boom/);
    expect(err).not.toHaveTextContent(/arbitrary/);
    expect(err).not.toHaveTextContent(/Error:/);
  });

  it("未登录不渲染开启卡", async () => {
    setLoggedOut();
    render(<SettingsDataSharing />);
    expect(screen.queryByTestId("usage-upload-card")).toBeNull();
    expect(screen.queryByTestId("usage-upload-enabled")).toBeNull();
    expect(usageMocks.getStatus).not.toHaveBeenCalled();
  });

  it("预览说明上传与不上传的清单、30 天回填、关闭不删云端、本地统计不受影响", async () => {
    mockStatus({ enabled: false, consent_required: true });
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    await act(async () => {
      await Promise.resolve();
    });
    const preview = screen.getByTestId("usage-upload-preview");
    // 上传清单:桶 / source / agent / 供应商键 / 模型 id / token 计数 / 设备 id
    expect(preview).toHaveTextContent(/UTC/);
    expect(preview).toHaveTextContent(/source/i);
    expect(preview).toHaveTextContent(/agent/i);
    expect(preview).toHaveTextContent(/preset/i);
    expect(preview).toHaveTextContent(/JWT/);
    // 不上传清单:对话 / 文件 / 路径 / cwd / base_url / token / hostname
    expect(preview).toHaveTextContent(/cwd/i);
    expect(preview).toHaveTextContent(/base_url/);
    expect(preview).toHaveTextContent(/hostname/i);
    // 30 天回填受保留期限制
    expect(preview).toHaveTextContent(/30/);
    // 关闭不删云端 + website 操作
    expect(preview).toHaveTextContent(/website|网站/i);
    // 本地 180 天与本地统计不受影响
    expect(preview).toHaveTextContent(/180/);
  });

  it("预览在确认前就列明设备注册会带的 OS 平台与应用版本", async () => {
    // 设备注册(`POST /user/devices`)实际带 `platform` 与 `app_version`
    // —— consent 预览必须**逐字列出来源与范围**(只随设备注册发送),
    // 且确认之前就能看到(用户据此判断要不要同意)。
    mockStatus({ enabled: false, consent_required: true });
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    await act(async () => {
      await Promise.resolve();
    });
    const preview = screen.getByTestId("usage-upload-preview");
    // OS 平台家族(macos / windows / linux)
    expect(preview).toHaveTextContent(/macos\s*\/\s*windows\s*\/\s*linux/);
    // 应用版本
    expect(preview).toHaveTextContent(/应用版本/);
    // 两个字段都注明「只随设备注册一起发送」
    expect(preview).toHaveTextContent(/只随设备注册一起发送/);
    // 确认之前可见 ⇒ 此时仍未调用开启命令
    expect(usageMocks.setEnabled).not.toHaveBeenCalled();
    // 硬件面仍声明不上传
    expect(preview).toHaveTextContent(/硬件指纹/);
  });

  it.each(["zh-CN", "en"] as const)("未来状态版本给出友好升级说明(%s)", async (locale) => {
    await setTestLocale(locale);
    mockStatus({ last_error: "usage_upload_state_unsupported" });
    render(<SettingsDataSharing />);
    const error = await screen.findByTestId("usage-upload-last-error");
    expect(error).toHaveTextContent(locale === "zh-CN" ? /升级/ : /upgrade/i);
    expect(error).not.toHaveTextContent("usage_upload_state_unsupported");
    expect(error).toHaveAttribute("data-error-code", "usage_upload_state_unsupported");
  });

  it("状态展示 last_sync_at / last_error(友好说明 + 固定码)/ backfill_pending", async () => {
    mockStatus({
      enabled: true,
      consent_required: false,
      last_sync_at: "2026-10-26T08:00:00Z",
      last_error: "usage_upload_network",
      backfill_pending: true,
      device_id: "d_aaaa1111",
    });
    render(<SettingsDataSharing />);
    const status = await screen.findByTestId("usage-upload-status");
    // 展示层把 UTC RFC3339 换算成本机时区的可读时间(2026-10-28)。
    await waitFor(() =>
      expect(status).toHaveTextContent(localTime("2026-10-26T08:00:00Z")),
    );
    expect(status).not.toHaveTextContent("2026-10-26T08:00:00Z");
    // last_error 走友好双语说明,原始固定码只留在 data-error-code(诊断用)。
    const lastError = screen.getByTestId("usage-upload-last-error");
    expect(lastError).toHaveTextContent(/网络错误/);
    expect(lastError).toHaveTextContent(/本轮同步未完成/);
    expect(lastError).not.toHaveTextContent(/没有上传任何数据/);
    expect(lastError).toHaveAttribute("data-error-code", "usage_upload_network");
    expect(lastError).not.toHaveTextContent("usage_upload_network");
    expect(status).toHaveTextContent(/回填|backfill/i);
  });

  it("新增的两个固定码也有友好双语说明(模型库读不动 / 登录凭证拿不到)", async () => {
    // 模型库读不动(可重试):文案必须说清「没上传 + 会自动重试」。
    mockStatus({
      enabled: true,
      consent_required: false,
      last_error: "usage_upload_model_library_unreadable",
      device_id: "d_aaaa1111",
    });
    const first = render(<SettingsDataSharing />);
    const modelLibError = await screen.findByTestId("usage-upload-last-error");
    expect(modelLibError).toHaveTextContent(/模型库/);
    expect(modelLibError).toHaveTextContent(/重试/);
    expect(modelLibError).toHaveAttribute(
      "data-error-code",
      "usage_upload_model_library_unreadable",
    );
    expect(modelLibError).not.toHaveTextContent(
      "usage_upload_model_library_unreadable",
    );
    first.unmount();
    cleanup();

    // 登录凭证拿不到:引导重新登录。
    mockStatus({
      enabled: true,
      consent_required: false,
      last_error: "usage_upload_token_unavailable",
      device_id: "d_aaaa1111",
    });
    render(<SettingsDataSharing />);
    const tokenError = await screen.findByTestId("usage-upload-last-error");
    expect(tokenError).toHaveTextContent(/登录凭证/);
    expect(tokenError).toHaveAttribute(
      "data-error-code",
      "usage_upload_token_unavailable",
    );
    expect(tokenError).not.toHaveTextContent("usage_upload_token_unavailable");
  });

  it("状态事件更新视图", async () => {
    // 订阅落定后会补查一次(漏事件窗口收口,2026-10-26 review):补查读的是
    // Rust 最新状态,这里让它返回与事件一致的值 —— 事件先到、补查后到,
    // 最终视图仍由事件内容决定。
    usageMocks.getStatus.mockResolvedValueOnce(
      statusFixture({ enabled: false, consent_required: true }),
    );
    usageMocks.getStatus.mockResolvedValue(
      statusFixture({
        enabled: true,
        consent_required: false,
        last_sync_at: "2026-10-26T09:00:00Z",
      }),
    );
    render(<SettingsDataSharing />);
    await waitFor(() => expect(eventHandler).not.toBeNull());
    await act(async () => {
      eventHandler!(
        statusFixture({
          enabled: true,
          consent_required: false,
          last_sync_at: "2026-10-26T09:00:00Z",
        }),
      );
    });
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-status")).toHaveTextContent(
        localTime("2026-10-26T09:00:00Z"),
      ),
    );
  });

  it("旧的状态响应不得覆盖更新的操作", async () => {
    // get_status 迟迟不返回;用户先完成一次「确认并开启」。
    // 订阅落定后的补查(2026-10-26 review)读的是 Rust 最新状态(已开启),
    // 这里按生产口径让它返回已开启;只有**首次**查询迟到。
    let resolveStatus: ((s: Status) => void) | null = null;
    usageMocks.getStatus.mockReturnValueOnce(
      new Promise<Status>((resolve) => {
        resolveStatus = resolve;
      }),
    );
    usageMocks.getStatus.mockResolvedValue(
      statusFixture({ enabled: false, consent_required: true }),
    );
    usageMocks.setEnabled.mockResolvedValue(
      statusFixture({ enabled: true, consent_required: false }),
    );
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    await waitFor(() => expect(usageMocks.setEnabled).toHaveBeenCalled());
    // 迟到的旧响应(enabled=false)不得把已开启的状态打回去。
    await act(async () => {
      resolveStatus!(statusFixture({ enabled: false, consent_required: true }));
      await Promise.resolve();
    });
    expect(screen.getByTestId("usage-upload-enabled")).toBeChecked();
  });

  it("较新的状态事件不得被较旧的开启命令响应覆盖", async () => {
    const initialStatus = statusFixture({ enabled: false, consent_required: true });
    usageMocks.getStatus.mockResolvedValue(initialStatus);
    let resolveEnable: ((s: Status) => void) | null = null;
    usageMocks.setEnabled.mockReturnValue(
      new Promise<Status>((resolve) => {
        resolveEnable = resolve;
      }),
    );
    // 本夹具先完成挂载查询与订阅后的补查，再单独测试事件/开启回包竞态。
    // 两次读取是这里的初始化前置条件，不是通用请求次数预算；否则补查可能
    // 在 11Z 事件后才发起，却仍由固定 mock 返回旧 disabled/null 状态。
    await act(async () => {
      render(<SettingsDataSharing />);
    });
    expect(usageMocks.getStatus).toHaveBeenCalledTimes(2);
    for (const read of usageMocks.getStatus.mock.results) {
      await expect(read.value).resolves.toEqual(initialStatus);
    }
    expect(eventHandler).not.toBeNull();
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    await waitFor(() => expect(usageMocks.setEnabled).toHaveBeenCalled());
    await waitFor(() => expect(eventHandler).not.toBeNull());

    await act(async () => {
      eventHandler!(
        statusFixture({
          enabled: true,
          consent_required: false,
          last_sync_at: "2026-10-26T11:00:00Z",
        }),
      );
    });
    expect(screen.getByTestId("usage-upload-last-sync")).toHaveTextContent(
      localTime("2026-10-26T11:00:00Z"),
    );
    await act(async () => {
      resolveEnable!(
        statusFixture({
          enabled: true,
          consent_required: false,
          last_sync_at: "2026-10-26T10:00:00Z",
        }),
      );
      await Promise.resolve();
    });

    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-last-sync")).toHaveTextContent(
        localTime("2026-10-26T11:00:00Z"),
      ),
    );
  });

  it("较新的状态事件不得被较旧的手动同步响应覆盖", async () => {
    mockStatus({ enabled: true, consent_required: false });
    let resolveSync: ((s: Status) => void) | null = null;
    usageMocks.syncNow.mockReturnValue(
      new Promise<Status>((resolve) => {
        resolveSync = resolve;
      }),
    );
    render(<SettingsDataSharing />);
    const btn = await screen.findByTestId("usage-upload-sync-now");
    await waitFor(() => expect(btn).toBeEnabled());
    fireEvent.click(btn);
    await waitFor(() => expect(usageMocks.syncNow).toHaveBeenCalled());
    await waitFor(() => expect(eventHandler).not.toBeNull());

    await act(async () => {
      eventHandler!(
        statusFixture({
          enabled: true,
          consent_required: false,
          last_sync_at: "2026-10-26T11:00:00Z",
        }),
      );
    });
    await act(async () => {
      resolveSync!(
        statusFixture({
          enabled: true,
          consent_required: false,
          last_sync_at: "2026-10-26T10:00:00Z",
        }),
      );
      await Promise.resolve();
    });

    expect(screen.getByTestId("usage-upload-last-sync")).toHaveTextContent(
      localTime("2026-10-26T11:00:00Z"),
    );
  });

  it("确认开启在途时不把同步按钮显示为同步中", async () => {
    mockStatus({ enabled: false, consent_required: true });
    let resolveEnable: ((s: Status) => void) | null = null;
    usageMocks.setEnabled.mockReturnValue(
      new Promise<Status>((resolve) => {
        resolveEnable = resolve;
      }),
    );
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    await waitFor(() => expect(usageMocks.setEnabled).toHaveBeenCalled());

    const btn = screen.getByTestId("usage-upload-sync-now");
    expect(btn).toHaveTextContent(/立即同步/);
    expect(btn).not.toHaveTextContent(/同步中/);
    expect(btn).not.toHaveAttribute("title");

    await act(async () => {
      resolveEnable!(statusFixture({ enabled: true, consent_required: false }));
      await Promise.resolve();
    });
  });

  it("关闭在途时显示「关闭中」,落定后才呈现关闭态", async () => {
    mockStatus({ enabled: true, consent_required: false });
    let resolveDisable: ((s: Status) => void) | null = null;
    usageMocks.setEnabled.mockReturnValue(
      new Promise<Status>((resolve) => {
        resolveDisable = resolve;
      }),
    );
    render(<SettingsDataSharing />);
    const toggle = await screen.findByTestId("usage-upload-enabled");
    await waitFor(() => expect(toggle).toBeChecked());
    await waitFor(() => expect(toggle).toBeEnabled());
    fireEvent.click(toggle);
    await waitFor(() => expect(usageMocks.setEnabled).toHaveBeenCalledWith(false));

    // 关闭命令在途(Rust 要等已在飞行中的请求发完才返回)⇒ 不得宣称
    // 「未开启」,显示独立的「关闭中」(2026-10-26 发版 review)。
    expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/关闭中/);
    const btn = screen.getByTestId("usage-upload-sync-now");
    expect(btn).toHaveTextContent(/立即同步/);
    expect(btn).not.toHaveTextContent(/同步中/);
    expect(btn).not.toHaveAttribute("title");
    expect(screen.queryByTestId("usage-upload-syncing")).toBeNull();

    await act(async () => {
      resolveDisable!(statusFixture({ enabled: false, consent_required: false }));
      await Promise.resolve();
    });
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/未开启/),
    );
  });

  it("关闭在途且同步在途时保留「同步中」徽标(在途请求可能仍会完成)", async () => {
    mockStatus({ enabled: true, consent_required: false, syncing: true });
    let resolveDisable: ((s: Status) => void) | null = null;
    usageMocks.setEnabled.mockReturnValue(
      new Promise<Status>((resolve) => {
        resolveDisable = resolve;
      }),
    );
    render(<SettingsDataSharing />);
    const toggle = await screen.findByTestId("usage-upload-enabled");
    await waitFor(() => expect(toggle).toBeChecked());
    expect(screen.getByTestId("usage-upload-syncing")).toBeInTheDocument();

    await waitFor(() => expect(toggle).toBeEnabled());
    fireEvent.click(toggle);
    await waitFor(() => expect(usageMocks.setEnabled).toHaveBeenCalledWith(false));
    // 关闭在途:状态是「关闭中」,同步徽标**不得**随乐观关闭一起消失。
    expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/关闭中/);
    expect(screen.getByTestId("usage-upload-syncing")).toBeInTheDocument();

    await act(async () => {
      resolveDisable!(
        statusFixture({ enabled: false, consent_required: false, syncing: false }),
      );
      await Promise.resolve();
    });
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/未开启/),
    );
    expect(screen.queryByTestId("usage-upload-syncing")).toBeNull();
  });

  it("订阅落定后补查一次状态,收起首次查询与订阅注册之间的漏事件窗口", async () => {
    // 首次 get_status 读到「未开启」;订阅尚未注册完成期间状态变为
    // 「已开启」(事件收不到)。订阅落定后组件必须补查一次拿到新状态。
    usageMocks.getStatus.mockResolvedValueOnce(
      statusFixture({ enabled: false, consent_required: true }),
    );
    usageMocks.getStatus.mockResolvedValue(
      statusFixture({ enabled: true, consent_required: false }),
    );
    let resolveSubscribe: ((stop: () => void) => void) | null = null;
    usageMocks.subscribe.mockImplementation(
      (handler: (s: Status) => void) =>
        new Promise<() => void>((resolve) => {
          eventHandler = handler;
          resolveSubscribe = resolve;
        }),
    );
    render(<SettingsDataSharing />);
    // 首次查询落定:未开启。
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/未开启/),
    );
    // 订阅落定 ⇒ 触发补查 ⇒ 呈现新状态。
    await act(async () => {
      resolveSubscribe!(unlistenMock);
      await Promise.resolve();
    });
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/已开启/),
    );
  });

  it("初始状态查询的迟到失败不得覆盖已完成的操作", async () => {
    // 首次查询迟迟不定;订阅落定后的补查(2026-10-26 review)按生产口径
    // 读到已开启的最新状态。只有**首次**的迟到失败参与断言。
    let rejectStatus: ((e: Error) => void) | null = null;
    usageMocks.getStatus.mockReturnValueOnce(
      new Promise<Status>((_resolve, reject) => {
        rejectStatus = reject;
      }),
    );
    usageMocks.getStatus.mockResolvedValue(
      statusFixture({ enabled: false, consent_required: true }),
    );
    usageMocks.setEnabled.mockResolvedValue(
      statusFixture({ enabled: true, consent_required: false }),
    );
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/已开启/),
    );

    await act(async () => {
      rejectStatus!(new Error("usage_upload_state_invalid"));
      await Promise.resolve();
    });
    expect(screen.queryByTestId("usage-upload-load-error")).toBeNull();
    expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/已开启/);
  });

  it("有效状态事件会清除此前的加载失败", async () => {
    usageMocks.getStatus.mockRejectedValueOnce(new Error("usage_upload_state_invalid"));
    render(<SettingsDataSharing />);
    await screen.findByTestId("usage-upload-load-error");
    await waitFor(() => expect(eventHandler).not.toBeNull());

    await act(async () => {
      eventHandler!(statusFixture({ enabled: true, consent_required: false }));
    });
    expect(screen.queryByTestId("usage-upload-load-error")).toBeNull();
  });

  it("成功的操作结果会清除此前的加载失败", async () => {
    usageMocks.getStatus.mockRejectedValueOnce(new Error("usage_upload_state_invalid"));
    usageMocks.setEnabled.mockResolvedValue(
      statusFixture({ enabled: true, consent_required: false }),
    );
    render(<SettingsDataSharing />);
    await screen.findByTestId("usage-upload-load-error");
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));

    await waitFor(() =>
      expect(screen.queryByTestId("usage-upload-load-error")).toBeNull(),
    );
  });

  it("关闭立即生效,且不宣称删除云端数据", async () => {
    mockStatus({
      enabled: true,
      consent_required: false,
      last_sync_at: "2026-10-26T08:00:00Z",
    });
    usageMocks.setEnabled.mockResolvedValue(
      statusFixture({ enabled: false, consent_required: false }),
    );
    render(<SettingsDataSharing />);
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-enabled")).toBeChecked(),
    );
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    // 一次点击即关闭(不需要二次确认),且立刻反映到 UI。
    expect(usageMocks.setEnabled).toHaveBeenCalledWith(false);
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-enabled")).not.toBeChecked(),
    );
    // 不触发任何同步调用(关闭不是同步),也不宣称云端数据已删除。
    expect(usageMocks.syncNow).not.toHaveBeenCalled();
    const note = screen.getByTestId("usage-upload-disable-note");
    expect(note).toHaveTextContent(/不会删除|不删除|does not delete/i);
    expect(note).not.toHaveTextContent(/已删除/);
    expect(note).toHaveTextContent(/website|网站/i);
  });

  it("加载失败可重试", async () => {
    // 首次查询与订阅落定后的补查(2026-10-26 review)都失败 ⇒ 重试入口仍在。
    usageMocks.getStatus.mockRejectedValueOnce(new Error("boom"));
    usageMocks.getStatus.mockRejectedValueOnce(new Error("boom"));
    render(<SettingsDataSharing />);
    const retry = await screen.findByTestId("usage-upload-retry");
    await waitFor(() => expect(usageMocks.getStatus).toHaveBeenCalledTimes(2));
    mockStatus({ enabled: false, consent_required: true });
    fireEvent.click(retry);
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-card")).toBeVisible(),
    );
    expect(usageMocks.getStatus).toHaveBeenCalledTimes(3);
  });

  it("操作失败后可重试(预览保持打开)", async () => {
    mockStatus({ enabled: false, consent_required: true });
    usageMocks.setEnabled.mockRejectedValueOnce(new Error("usage_upload_state_io"));
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-error")).toBeVisible(),
    );
    // 失败后预览仍在,可以再点一次。
    expect(screen.getByTestId("usage-upload-consent-confirm")).toBeVisible();
    usageMocks.setEnabled.mockResolvedValue(
      statusFixture({ enabled: true, consent_required: false }),
    );
    fireEvent.click(screen.getByTestId("usage-upload-consent-confirm"));
    await waitFor(() => expect(usageMocks.setEnabled).toHaveBeenCalledTimes(2));
  });

  it("组件卸载必须 unlisten", async () => {
    mockStatus({ enabled: false, consent_required: true });
    const { unmount } = render(<SettingsDataSharing />);
    await waitFor(() => expect(usageMocks.subscribe).toHaveBeenCalled());
    unmount();
    await waitFor(() => expect(unlistenMock).toHaveBeenCalled());
  });

  it("手动同步走 usage_upload_sync_now 并回填最近同步", async () => {
    mockStatus({ enabled: true, consent_required: false });
    // 用「手动 resolve 的 promise」把在途窗口钉死 —— 不靠墙钟猜测
    // (慢机器上命令早返回的话,busy 窗口就抓不到了)。
    let resolveSync: ((s: Status) => void) | null = null;
    usageMocks.syncNow.mockReturnValue(
      new Promise<Status>((resolve) => {
        resolveSync = resolve;
      }),
    );
    render(<SettingsDataSharing />);
    const btn = await screen.findByTestId("usage-upload-sync-now");
    await waitFor(() => expect(btn).not.toBeDisabled());
    fireEvent.click(btn);
    await waitFor(() => expect(usageMocks.syncNow).toHaveBeenCalled());
    // 手动同步在途(等 Rust 事件)时:主 pill 不被顶替,按钮显示「同步中…」。
    await waitFor(() => expect(btn).toHaveTextContent(/同步中/));
    expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/已开启/);
    // 同步结束后按钮恢复「立即同步」,并回填最近成功同步时刻。
    await act(async () => {
      resolveSync!(
        statusFixture({
          enabled: true,
          consent_required: false,
          last_sync_at: "2026-10-26T10:00:00Z",
        }),
      );
      await Promise.resolve();
    });
    await waitFor(() => expect(btn).toHaveTextContent(/立即同步/));
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-status")).toHaveTextContent(
        localTime("2026-10-26T10:00:00Z"),
      ),
    );
  });

  it.each([
    [{ last_result: "synced", last_result_buckets: 3 }, "同步完成，服务端更新了 3 个用量桶"],
    [{ last_result: "no_new_data" }, "已是最新"],
    [{ last_result: "synced", last_result_buckets: 0 }, "服务端更新了 0 个用量桶"],
    [{ last_result: "skipped", last_result_reason: "locked_manual" }, "未发送任何数据，请稍后重试"],
    [
      {
        last_result: "waiting_next_bucket",
        waiting_until: "2026-10-27T10:00:00+00:00",
      },
      "等待有效同步起点",
    ],
    [{ last_result: "already_syncing" }, "已在同步"],
    [{ last_result: "skipped" }, "本轮同步未完成"],
    [
      { last_result: "skipped", last_result_reason: "cancelled" },
      "本轮同步已取消",
    ],
    [
      { last_result: "skipped", last_result_reason: "not_logged_in" },
      "没有数据发送到云端",
    ],
    [{ last_result: "error" }, "同步失败"],
  ])("最近结果 $last_result 在状态区可见", async (result, expected) => {
    mockStatus({ enabled: true, consent_required: false, ...result });
    render(<SettingsDataSharing />);
    expect(await screen.findByTestId("usage-upload-last-result")).toHaveTextContent(
      expected,
    );
  });

  it("等待游标缺失时显示无时间文案且不显示空括号", async () => {
    mockStatus({
      enabled: true,
      consent_required: false,
      last_result: "waiting_next_bucket",
      waiting_until: null,
    });
    render(<SettingsDataSharing />);
    const result = await screen.findByTestId("usage-upload-last-result");
    expect(result).toHaveTextContent("等待有效同步起点，届时自动同步");
    expect(result).not.toHaveTextContent("（）");
    expect(result).not.toHaveTextContent("()");
  });

  // ── 2026-10-26 文案与状态可见性完善(review 批准项)──────────────────

  it("purpose 准确描述上传范围:聚合计数与请求次数 / source / agent / 归一化供应商键与模型 id / 设备 id 随每次上传", async () => {
    mockStatus({ enabled: true, consent_required: false });
    render(<SettingsDataSharing />);
    const purpose = await screen.findByTestId("usage-upload-purpose");
    // 聚合计数与请求次数
    expect(purpose).toHaveTextContent(/聚合/);
    expect(purpose).toHaveTextContent(/计数/);
    expect(purpose).toHaveTextContent(/请求次数/);
    // 来源与 agent
    expect(purpose).toHaveTextContent(/source/);
    expect(purpose).toHaveTextContent(/agent/);
    // 归一化供应商键(四种形状)+ 模型 id —— 不泛称「供应商标识」
    expect(purpose).toHaveTextContent(/供应商键/);
    expect(purpose).toHaveTextContent(/preset/);
    expect(purpose).toHaveTextContent(/builtin/);
    expect(purpose).toHaveTextContent(/cli/);
    expect(purpose).toHaveTextContent(/custom/);
    expect(purpose).toHaveTextContent(/模型 id/);
    // 设备 id 随**每次上传**发送(不是只随注册)
    expect(purpose).toHaveTextContent(/设备/);
    expect(purpose).toHaveTextContent(/每次上传/);
    // OS / kaya 版本 / 同意版本 只随设备注册发送
    expect(purpose).toHaveTextContent(/操作系统/);
    expect(purpose).toHaveTextContent(/kaya 版本/);
    expect(purpose).toHaveTextContent(/同意版本/);
    expect(purpose).toHaveTextContent(/只随设备注册/);
    // 不含对话 / 文件 / 路径
    expect(purpose).toHaveTextContent(/不包含[^。]*对话[^。]*文件[^。]*路径/);
    // 不再写不完整的「只上传计数与模型标识」。
    expect(purpose).not.toHaveTextContent(/只上传计数与模型标识/);
  });

  it("自动同步说明常驻可见:自动同步 / 分批上传 / 无需手动 / 网络异常自动重试", async () => {
    mockStatus({ enabled: true, consent_required: false });
    render(<SettingsDataSharing />);
    const note = await screen.findByTestId("usage-upload-auto-sync-note");
    expect(note).toHaveTextContent(/自动同步/);
    // 零散事件通常几秒内同步;持续用量会**合并成若干轮**上传,
    // 轮次之间可能相隔几分钟 —— 两种调度节奏都要如实说明。
    expect(note).toHaveTextContent(/通常几秒内/);
    expect(note).toHaveTextContent(/合并成若干轮上传/);
    expect(note).toHaveTextContent(/相隔几分钟/);
    expect(note).toHaveTextContent(/无需手动/);
    expect(note).toHaveTextContent(/自动重试/);
    // 按钮用 aria-describedby 指向这段说明(可访问技术读得到)。
    expect(screen.getByTestId("usage-upload-sync-now")).toHaveAttribute(
      "aria-describedby",
      "usage-upload-auto-sync-note",
    );
    expect(note).toHaveAttribute("id", "usage-upload-auto-sync-note");
  });

  it("同步中按钮带说明:自动同步完成后可再手动同步", async () => {
    mockStatus({ enabled: true, consent_required: false, syncing: true });
    render(<SettingsDataSharing />);
    const btn = await screen.findByTestId("usage-upload-sync-now");
    await waitFor(() => expect(btn).toBeDisabled());
    // title 兜底(鼠标悬停可见)+ aria-describedby(屏幕阅读器可读)。
    expect(btn).toHaveAttribute("title");
    expect(btn.getAttribute("title")).toMatch(/自动同步|手动同步/);
    expect(btn).toHaveAttribute(
      "aria-describedby",
      "usage-upload-auto-sync-note",
    );
  });

  it("自动同步在途:主 pill 仍是开/关态,另显示独立「同步中…」徽标,按钮禁用", async () => {
    mockStatus({ enabled: true, consent_required: false, syncing: true });
    render(<SettingsDataSharing />);
    const pill = await screen.findByTestId("usage-upload-state");
    await waitFor(() => expect(pill).toHaveTextContent(/已开启/));
    // 主 pill **不被**同步态替换 —— 用户始终看得到「上传到底开没开」。
    expect(pill).not.toHaveTextContent(/同步中/);
    // 同步中另用独立徽标。
    const badge = screen.getByTestId("usage-upload-syncing");
    expect(badge).toHaveTextContent(/同步中/);
    const btn = screen.getByTestId("usage-upload-sync-now");
    expect(btn).toHaveTextContent(/同步中/);
    // 自动同步在途时禁用手动按钮(点了也没有额外反馈)。
    expect(btn).toBeDisabled();
    // 状态行(aria-live 区域)保留可访问的同步信息。
    expect(screen.getByTestId("usage-upload-status")).toHaveTextContent(/同步中/);
  });

  it("顶部 pill 与同步徽标对辅助技术隐藏(避免重复朗读),状态行保留可读信息", async () => {
    mockStatus({ enabled: true, consent_required: false, syncing: true });
    render(<SettingsDataSharing />);
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-syncing")).toBeVisible(),
    );
    expect(screen.getByTestId("usage-upload-state")).toHaveAttribute(
      "aria-hidden",
      "true",
    );
    expect(screen.getByTestId("usage-upload-syncing")).toHaveAttribute(
      "aria-hidden",
      "true",
    );
    // 状态行仍然把「已开启」与「同步中」讲给辅助技术听。
    const status = screen.getByTestId("usage-upload-status");
    expect(status).toHaveTextContent(/已开启/);
    expect(status).toHaveTextContent(/同步中/);
  });

  it("未开启的卡片即便状态 syncing=true 也不显示「同步中」(状态竞争)", async () => {
    mockStatus({ enabled: false, consent_required: true, syncing: true });
    render(<SettingsDataSharing />);
    // 等状态真正落到 UI(consent_required 提示只在状态加载后出现)。
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-consent-required")).toBeVisible(),
    );
    const pill = screen.getByTestId("usage-upload-state");
    expect(pill).toHaveTextContent(/未开启/);
    expect(pill).not.toHaveTextContent(/同步中/);
    expect(screen.queryByTestId("usage-upload-syncing")).toBeNull();
    expect(screen.getByTestId("usage-upload-status")).not.toHaveTextContent(
      /同步中/,
    );
    const btn = screen.getByTestId("usage-upload-sync-now");
    expect(btn).not.toHaveTextContent(/同步中/);
    expect(btn).toBeDisabled();
  });

  it("同步结束后手动兜底按钮恢复可用(「立即同步」仍可点)", async () => {
    mockStatus({ enabled: true, consent_required: false, syncing: true });
    render(<SettingsDataSharing />);
    await waitFor(() => expect(eventHandler).not.toBeNull());
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-sync-now")).toBeDisabled(),
    );
    await act(async () => {
      eventHandler!(
        statusFixture({
          enabled: true,
          consent_required: false,
          syncing: false,
        }),
      );
      await Promise.resolve();
    });
    const btn = screen.getByTestId("usage-upload-sync-now");
    await waitFor(() => expect(btn).toBeEnabled());
    expect(btn).toHaveTextContent(/立即同步/);
    // 同步结束 ⇒ 独立徽标消失,主 pill 仍是「已开启」。
    expect(screen.queryByTestId("usage-upload-syncing")).toBeNull();
    expect(screen.getByTestId("usage-upload-state")).toHaveTextContent(/已开启/);
  });

  it("最近同步标签改为「最近成功同步」,状态区带 aria-live=polite(默认非原子)", async () => {
    mockStatus({ enabled: true, consent_required: false });
    render(<SettingsDataSharing />);
    const status = await screen.findByTestId("usage-upload-status");
    expect(status).toHaveAttribute("aria-live", "polite");
    // aria-atomic=false 是**默认值**(非原子播报),显式写出只为表意。
    expect(status).toHaveAttribute("aria-atomic", "false");
    expect(screen.getByText("最近成功同步")).toBeInTheDocument();
  });

  it("JWT 鉴权说明独立于上传清单:清单 9 项,JWT 只出现在独立安全说明里", async () => {
    mockStatus({ enabled: false, consent_required: true });
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    await act(async () => {
      await Promise.resolve();
    });
    const list = screen.getByTestId("usage-upload-uploaded");
    // 9 项 = 8 项数据字段 + 同意版本号(设备注册带)。
    expect(within(list).getAllByRole("listitem")).toHaveLength(9);
    // JWT 不再混在「会上传」清单里。
    expect(list).not.toHaveTextContent(/JWT/);
    const note = screen.getByTestId("usage-upload-auth-note");
    expect(note).toHaveTextContent(/JWT/);
    expect(note).toHaveTextContent(/鉴权/);
  });

  it("上传清单逐字列出同意版本号(设备注册实际发送的字段)", async () => {
    mockStatus({ enabled: false, consent_required: true });
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    await act(async () => {
      await Promise.resolve();
    });
    const list = screen.getByTestId("usage-upload-uploaded");
    // 插值出的同意版本号必须出现在清单里(与 Rust 的 consent_version 一致)。
    expect(list).toHaveTextContent("kaya-usage-upload-v2");
    // 该项注明「只随设备注册发送」。
    expect(list).toHaveTextContent(/只随设备注册/);
  });

  it("last_error 未命中已知固定码时只给通用说明,不显示裸码(诊断码仍在 data 属性)", async () => {
    mockStatus({
      enabled: true,
      consent_required: false,
      last_error: "token_unavailable",
    });
    render(<SettingsDataSharing />);
    const el = await screen.findByTestId("usage-upload-last-error");
    await waitFor(() => expect(el).toHaveTextContent(/失败/));
    // 未命中的码不得原样显示(裸码对用户无意义)。
    expect(el).not.toHaveTextContent("token_unavailable");
    // 诊断用的原始码仍在 data 属性里。
    expect(el).toHaveAttribute("data-error-code", "token_unavailable");
  });

  it.each(["zh-CN", "en"] as const)("首次无上传状态预览在确认前披露未观察换号历史(%s)", async (locale) => {
    await setTestLocale(locale);
    mockStatus({
      enabled: false, consent_required: true, device_id: null,
      backfill_pending: false, paused_reason: null,
      backfill_suppression_reason: null, backfill_history_available: false,
      history_scope: null, consent_scope: "first-install-preview",
    });
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    const preview = screen.getByTestId("usage-upload-preview");
    const note = within(preview).getByTestId("usage-upload-backfill-note");
    if (locale === "zh-CN") {
      expect(note).toHaveTextContent(/没有旧上传状态的首次确认/);
      expect(note).toHaveTextContent(/可能立即回填本机历史/);
      expect(note).toHaveTextContent(/无法识别未被观察到的账号切换/);
      expect(note).toHaveTextContent(/可能包含此前账号期间的用量/);
      expect(note).toHaveTextContent(/已有 v1 旧上传状态/);
      expect(note).toHaveTextContent(/仅上传新同意后的新用量/);
    } else {
      expect(note).toHaveTextContent(/first confirmation with no previous upload state/i);
      expect(note).toHaveTextContent(/may immediately backfill local history/i);
      expect(note).toHaveTextContent(/cannot identify unobserved account switches/i);
      expect(note).toHaveTextContent(/may include usage from a previous account/i);
      expect(note).toHaveTextContent(/existing v1 upload state/i);
      expect(note).toHaveTextContent(/only newly authorized usage/i);
    }
    expect(usageMocks.setEnabled).not.toHaveBeenCalled();
    expect(usageMocks.backfillHistory).not.toHaveBeenCalled();
  });

  it("回填说明:可信同账号可回填，旧身份未知须独立确认且撤销边界不放宽", async () => {
    mockStatus({ enabled: false, consent_required: true });
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    await act(async () => {
      await Promise.resolve();
    });
    const note = screen.getByTestId("usage-upload-backfill-note");
    expect(note).toHaveTextContent(/符合回填条件/);
    expect(note).toHaveTextContent(/新到旧/);
    expect(note).toHaveTextContent(/30 天/);
    expect(note).toHaveTextContent(/保留期/);
    expect(note).toHaveTextContent(/当前桶无需等整点/);
    expect(note).toHaveTextContent(/可信同账号关闭后重开/);
    expect(note).toHaveTextContent(/旧状态的身份归属无法核验/);
    expect(note).toHaveTextContent(/仅上传新同意后的新用量/);
    expect(note).toHaveTextContent(/既有历史须另行明确确认/);
    expect(note).toHaveTextContent(/已知撤销前及撤销后未重新授权期间/);
    expect(note).toHaveTextContent(/永不回填/);
    expect(note).toHaveTextContent(/未记录或已滚动删除/);
  });

  it("预览引言不再声称「全部内容」,改为按数据类别说明上传范围", async () => {
    mockStatus({ enabled: false, consent_required: true });
    render(<SettingsDataSharing />);
    await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
    await act(async () => {
      await Promise.resolve();
    });
    const intro = screen.getByTestId("usage-upload-preview-intro");
    // 协议元数据(schema_version / batch_id 等)不逐条罗列 ⇒ 不能声称
    // 「全部内容」,改说「按数据类别说明上传范围」。
    expect(intro).toHaveTextContent(/按数据类别/);
    expect(intro).not.toHaveTextContent(/全部内容/);
    // 「确认前不会上传任何内容」这句硬承诺必须保留。
    expect(intro).toHaveTextContent(/确认前不会上传任何内容/);
  });

  it("同步按钮的 title 只在同步在途时出现(空闲时不挂悬停提示)", async () => {
    mockStatus({ enabled: true, consent_required: false });
    render(<SettingsDataSharing />);
    const btn = await screen.findByTestId("usage-upload-sync-now");
    await waitFor(() => expect(btn).not.toBeDisabled());
    // 空闲:不带 title —— 「自动同步完成后可以再手动同步」在空闲时是噪音。
    expect(btn).not.toHaveAttribute("title");
    // aria-describedby 常驻(自动同步说明始终可读)。
    expect(btn).toHaveAttribute(
      "aria-describedby",
      "usage-upload-auto-sync-note",
    );
    // 同步在途 ⇒ title 说明自动同步完成后仍可手动同步。
    await waitFor(() => expect(eventHandler).not.toBeNull());
    await act(async () => {
      eventHandler!(
        statusFixture({
          enabled: true,
          consent_required: false,
          syncing: true,
        }),
      );
      await Promise.resolve();
    });
    await waitFor(() =>
      expect(btn.getAttribute("title")).toMatch(/自动同步|手动同步/),
    );
    expect(btn).toBeDisabled();
  });

  // ── 时间展示:本机时区的可读时间(2026-10-28)────────────────────────
  //
  // Rust 侧给的是 UTC RFC3339(wire 口径不变);界面必须换算成**本机
  // 时区**的可读本地时间 —— 裸 UTC 串对用户没有意义。无法解析的值
  // **保留原文**(不得出现 `Invalid Date`);`null` 仍显示「尚未同步」。

  it("last_sync_at 按本机时区展示(不是裸 RFC3339)", async () => {
    const iso = "2026-10-27T17:00:00+00:00";
    const resolveStatus = mockPendingStatus({
      enabled: true,
      consent_required: false,
      last_sync_at: iso,
    });
    render(<SettingsDataSharing />);
    const el = await screen.findByTestId("usage-upload-last-sync");
    expect(el).toHaveTextContent("尚未同步");
    resolveStatus();
    await waitFor(() =>
      expect(el).toHaveTextContent(new Date(iso).toLocaleString()),
    );
    expect(el).not.toHaveTextContent(iso);
  });

  it("waiting_until 按本机时区展示(不是裸 RFC3339)", async () => {
    const iso = "2026-10-27T17:00:00+00:00";
    const resolveStatus = mockPendingStatus({
      enabled: true,
      consent_required: false,
      last_result: "waiting_next_bucket",
      waiting_until: iso,
    });
    render(<SettingsDataSharing />);
    expect(screen.queryByTestId("usage-upload-last-result")).toBeNull();
    resolveStatus();
    const el = await screen.findByTestId("usage-upload-last-result");
    await waitFor(() =>
      expect(el).toHaveTextContent(new Date(iso).toLocaleString()),
    );
    expect(el).not.toHaveTextContent(iso);
  });

  it("无法解析的时间保留原文(不显示 Invalid Date)", async () => {
    const resolveStatus = mockPendingStatus({
      enabled: true,
      consent_required: false,
      last_sync_at: "not-a-timestamp",
    });
    render(<SettingsDataSharing />);
    const el = await screen.findByTestId("usage-upload-last-sync");
    expect(el).toHaveTextContent("尚未同步");
    resolveStatus();
    await waitFor(() => expect(el).toHaveTextContent("not-a-timestamp"));
    expect(el).not.toHaveTextContent(/Invalid Date/);
  });

  it("尚未同步时仍显示「尚未同步」而不是空值", async () => {
    const resolveStatus = mockPendingStatus({
      enabled: true,
      consent_required: false,
      last_sync_at: null,
    });
    render(<SettingsDataSharing />);
    const el = await screen.findByTestId("usage-upload-last-sync");
    expect(screen.getByTestId("usage-upload-enabled")).toBeDisabled();
    resolveStatus();
    // 最终文案与占位相同，先证明真实状态已落定，不能只断言占位。
    await waitFor(() =>
      expect(screen.getByTestId("usage-upload-enabled")).toBeChecked(),
    );
    expect(el).toHaveTextContent("尚未同步");
  });

  it("en locale:purpose 与上传清单走英文(防 en 漏键 / 漏插值)", async () => {
    // setup.ts 的 t() 在 en 缺键时会**回退中文** ⇒ 这里断言具体英文片段
    // 就等于锁住「en 目录真的有这条键」;同时锁 uploaded9 的插值。
    setTestLocale("en");
    try {
      mockStatus({ enabled: false, consent_required: true });
      render(<SettingsDataSharing />);
      const purpose = await screen.findByTestId("usage-upload-purpose");
      expect(purpose).toHaveTextContent(/token counts/i);
      expect(purpose).toHaveTextContent(/request counts/i);
      expect(purpose).toHaveTextContent(/normalized provider key/i);
      expect(purpose).toHaveTextContent(/preset/);
      expect(purpose).toHaveTextContent(/model id/i);
      expect(purpose).toHaveTextContent(/every upload/i);
      expect(purpose).toHaveTextContent(/consent version/i);
      // 不能是中文兜底。
      expect(purpose).not.toHaveTextContent(/聚合/);

      // 预览清单:英文 + 插值出的同意版本号。
      await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
      await act(async () => {
        await Promise.resolve();
      });
      // 引言同样是英文(en 缺键会回退中文 ⇒ 这里锁住)。
      const intro = screen.getByTestId("usage-upload-preview-intro");
      expect(intro).toHaveTextContent(/by data category/i);
      expect(intro).not.toHaveTextContent(/complete list/i);
      const list = screen.getByTestId("usage-upload-uploaded");
      expect(within(list).getAllByRole("listitem")).toHaveLength(9);
      expect(list).toHaveTextContent("kaya-usage-upload-v2");
      expect(list).toHaveTextContent(/consent version/i);
      expect(list).not.toHaveTextContent(/同意版本号/);
      // 独立安全说明也必须是英文(JWT 鉴权)。
      const authNote = screen.getByTestId("usage-upload-auth-note");
      expect(authNote).toHaveTextContent(/JWT/);
      expect(authNote).not.toHaveTextContent(/鉴权/);

      // 自动同步与回填说明必须披露旧身份未知、独立历史确认和不可放宽的撤销边界。
      const autoNote = screen.getByTestId("usage-upload-auto-sync-note");
      expect(autoNote).toHaveTextContent(/Unverified legacy identity/i);
      expect(autoNote).toHaveTextContent(/history needs a separate confirmation/i);
      expect(autoNote).toHaveTextContent(/Known revocation limits remain/i);

      const backfillNote = screen.getByTestId("usage-upload-backfill-note");
      expect(backfillNote).toHaveTextContent(/legacy ownership cannot be verified/i);
      expect(backfillNote).toHaveTextContent(/only newly authorized usage/i);
      expect(backfillNote).toHaveTextContent(/separate explicit confirmation/i);
      expect(backfillNote).toHaveTextContent(/revoked-but-not-yet-reauthorized usage is never backfilled/i);
    } finally {
      setTestLocale("zh-CN");
    }
  });

  it("en locale:撤销后的重新同意预览走英文(防 en 漏键 / 口径漂移)", async () => {
    // setup.ts 的 t() 在 en 缺键时会**回退中文** ⇒ 这里断言具体英文片段
    // 就等于锁住「en 目录真的有这条键」。
    setTestLocale("en");
    try {
      mockStatus({ enabled: false, consent_required: true, revoked: true });
      render(<SettingsDataSharing />);
      await waitFor(() => expect(screen.getByTestId("usage-upload-enabled")).toBeEnabled());
    fireEvent.click(screen.getByTestId("usage-upload-enabled"));
      await act(async () => {
        await Promise.resolve();
      });
      const revokedPreview = screen.getByTestId("usage-upload-revoked-preview");
      expect(revokedPreview).toHaveTextContent(/new device/i);
      expect(revokedPreview).toHaveTextContent(/does not backfill history/i);
      // 2026-10-28:撤销前的用量不会被补传(身份隔离的如实说明)。
      expect(revokedPreview).toHaveTextContent(
        /usage from before the revoke is never uploaded/i,
      );
      // 不能是中文兜底。
      expect(revokedPreview).not.toHaveTextContent(/重新同意/);
    } finally {
      setTestLocale("zh-CN");
    }
  });

  // ── 2026-10-30:「与事实不符」与「静默关闭」的可见性 ────────────────────

  it("账号切换导致上传暂停时明说原因(不再静默变灰)", async () => {
    mockStatus({
      enabled: false,
      consent_required: true,
      paused_reason: "account_changed",
      backfill_suppression_reason: "account_change",
    });
    render(<SettingsDataSharing />);
    const paused = await screen.findByTestId("usage-upload-paused-account-changed");
    expect(paused).toHaveTextContent(/账号/);
    expect(paused).toHaveTextContent(/暂停期间不会上传/);
  });

  it("用户主动关闭时不算「被暂停」(不误报账号切换)", async () => {
    mockStatus({
      enabled: false,
      consent_required: false,
      consent_version: "kaya-usage-upload-v2",
      paused_reason: null,
      backfill_suppression_reason: "toggle_off",
    });
    render(<SettingsDataSharing />);
    await screen.findByTestId("usage-upload-card");
    expect(screen.queryByTestId("usage-upload-paused-account-changed")).toBeNull();
  });

  it("同意版本升级导致暂停时明说原因(升级后开关自己变灰不再无解)", async () => {
    mockStatus({
      enabled: false,
      consent_required: true,
      consent_version: "kaya-usage-upload-v1",
      paused_reason: "consent_version_changed",
    });
    render(<SettingsDataSharing />);
    const paused = await screen.findByTestId("usage-upload-paused-consent-changed");
    expect(paused).toHaveTextContent(/同意/);
    expect(paused).toHaveTextContent(/重新.*确认/);
    expect(screen.queryByTestId("usage-upload-paused-account-changed")).toBeNull();
  });

  it("回填被抑制时明说「最近 30 天未上传」及原因(不只说「已同步」)", async () => {
    mockStatus({
      enabled: true,
      consent_required: false,
      backfill_pending: false,
      backfill_suppression_reason: "account_change",
    });
    render(<SettingsDataSharing />);
    const note = await screen.findByTestId("usage-upload-backfill-suppressed");
    expect(note).toHaveTextContent(/最近 30 天/);
    expect(note).toHaveTextContent(/账号切换/);
  });

  it("回填被抑制时「已同步 N 个桶」必须限定为「不含最近 30 天历史」", async () => {
    mockStatus({
      enabled: true,
      consent_required: false,
      last_result: "synced",
      last_result_buckets: 3,
      backfill_suppression_reason: "account_change",
    });
    render(<SettingsDataSharing />);
    const note = await screen.findByTestId("usage-upload-backfill-suppressed");
    expect(note).toHaveTextContent(/最近 30 天/);
    // 「同步完成，服务端更新了 3 个用量桶」不得单独出现(会被读成「历史也传了」)。
    expect(screen.getByText(/同步完成，服务端更新了 3 个用量桶/)).toHaveTextContent(
      /不含最近 30 天历史/,
    );
  });

  it("显式回填入口只在后端说可用时出现,且点击才调命令", async () => {
    usageMocks.backfillHistory.mockResolvedValue(
      statusFixture({
        enabled: true,
        consent_required: false,
        backfill_history_available: false,
      }),
    );
    mockStatus({
      enabled: true,
      consent_required: false,
      backfill_suppression_reason: "account_change",
    });
    render(<SettingsDataSharing />);
    await screen.findByTestId("usage-upload-backfill-suppressed");
    expect(screen.queryByTestId("usage-upload-backfill-history")).toBeNull();
    expect(usageMocks.backfillHistory).not.toHaveBeenCalled();
  });

  it("显式回填:先明示后果,再确认,确认后才调命令", async () => {
    usageMocks.backfillHistory.mockResolvedValue(
      statusFixture({
        enabled: true,
        consent_required: false,
        backfill_history_available: true,
      history_scope: "history-scope-a",
      }),
    );
    mockStatus({
      enabled: true,
      consent_required: false,
      backfill_suppression_reason: "account_change",
      backfill_history_available: true,
      history_scope: "history-scope-a",
    });
    render(<SettingsDataSharing />);
    const note = await screen.findByTestId("usage-upload-backfill-history-note");
    expect(note).toHaveTextContent(/历史/);
    const btn = screen.getByTestId("usage-upload-backfill-history");
    expect(usageMocks.backfillHistory).not.toHaveBeenCalled();
    fireEvent.click(btn);
    await waitFor(() => {
      expect(usageMocks.backfillHistory).toHaveBeenCalledWith("history-scope-a");
    });
    // 确认弹窗必须带上后果说明(不是一句干巴巴的「确定吗」)。
    expect(confirmMock).toHaveBeenCalledTimes(1);
    expect(confirmMock.mock.calls[0]?.[0]?.message ?? "").toMatch(/历史/);
  });

  it("历史确认等待期间状态换代仍提交原范围，不能自动改为新范围", async () => {
    let confirm!: (yes: boolean) => void;
    confirmMock.mockImplementationOnce(() => new Promise<boolean>((resolve) => { confirm = resolve; }));
    mockStatus({ enabled: true, consent_required: false, backfill_history_available: true, history_scope: "scope-a" });
    usageMocks.backfillHistory.mockRejectedValue(new Error("usage_upload_history_scope_changed"));
    render(<SettingsDataSharing />);
    fireEvent.click(await screen.findByTestId("usage-upload-backfill-history"));
    await act(async () => {
      eventHandler?.(statusFixture({ enabled: true, consent_required: false, backfill_history_available: true, history_scope: "scope-b" }));
      confirm(true);
    });
    await waitFor(() => expect(usageMocks.backfillHistory).toHaveBeenCalledWith("scope-a"));
    expect(usageMocks.backfillHistory).not.toHaveBeenCalledWith("scope-b");
  });

  it("显式回填:用户取消确认 ⇒ 零调用", async () => {
    confirmMock.mockResolvedValueOnce(false);
    usageMocks.backfillHistory.mockResolvedValue(
      statusFixture({
        enabled: true,
        consent_required: false,
        backfill_history_available: true,
      }),
    );
    mockStatus({
      enabled: true,
      consent_required: false,
      backfill_suppression_reason: "account_change",
      backfill_history_available: true,
    });
    render(<SettingsDataSharing />);
    await screen.findByTestId("usage-upload-backfill-history");
    fireEvent.click(screen.getByTestId("usage-upload-backfill-history"));
    await waitFor(() => {
      expect(confirmMock).toHaveBeenCalledTimes(1);
    });
    expect(usageMocks.backfillHistory).not.toHaveBeenCalled();
  });

  it("en locale:暂停原因与回填抑制说明走英文(防 en 漏键)", async () => {
    setTestLocale("en");
    try {
      mockStatus({
        enabled: false,
        consent_required: true,
        paused_reason: "account_changed",
        backfill_suppression_reason: "account_change",
      });
      render(<SettingsDataSharing />);
      const paused = await screen.findByTestId("usage-upload-paused-account-changed");
      expect(paused).toHaveTextContent(/account changed/i);
      const note = await screen.findByTestId("usage-upload-backfill-suppressed");
      expect(note).toHaveTextContent(/not been backfilled/i);
      // 不能是中文兜底。
      expect(paused).not.toHaveTextContent(/账号/);
    } finally {
      setTestLocale("zh-CN");
    }
  });
});
