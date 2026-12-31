// peerSync 单测(2026-10-15,跨机协同 Task 7):
// - hello/bye → 设备列表缓存(online 翻转 + 订阅通知);
// - agent_event → 合成 TuiInteractionPayload 注册远程实例
//   (paneId = remote:<deviceId>:<tabId>,带 origin);
// - bye / 设备离线 → 摘除该设备全部 remote: 实例;
// - 本地 agent_status_snapshot reconcile 不误删远程实例;
// - grant_request / task_state / grant_respond → 占位钩子(Task 8/10 接);
// - 未知 kind / 未知 event_kind 一律 fail-closed 忽略不抛。
import { describe, it, expect, vi, beforeEach } from "vitest";

type Handler = (e: { payload: unknown }) => void;
const handlers = new Map<string, Handler>();
const unlistens: ReturnType<typeof vi.fn>[] = [];

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (event: string, handler: Handler) => {
    handlers.set(event, handler);
    const u = vi.fn();
    unlistens.push(u);
    return u;
  }),
}));

import { invokeMock } from "../../test/setup";
import { useStore, type InteractionNotice } from "../store";
import {
  applyAgentStatusSnapshot,
  listRunningAgents,
  remotePaneId,
  parseRemotePaneId,
  __resetRunningAgentsForTests,
} from "../runningAgents";
import { listen } from "@tauri-apps/api/event";
import {
  initPeerSync,
  startPeerSync,
  listPeerDevices,
  peerDeviceLabel,
  subscribePeerDevices,
  onPeerGrantRequest,
  onPeerGrantSync,
  onPeerDeviceOffline,
  onPeerLiveAgentEvent,
  onPeerRemotePaneExit,
  __resetPeerSyncForTests,
} from "../peerSync";
import { sanitizePeerDeviceName } from "../peer";
import { __resetInteractionsForTests, answerInteraction } from "../interactionNotices";
import { decisionCategory } from "../pendingDecisions";

/** 向 peer:frame 注入一帧(模拟 Rust emit_peer_frame 的 payload)。 */
function emitPeerFrame(
  fromDeviceId: string,
  frame: Record<string, unknown>,
  direction: "incoming" | "local_exec" = "incoming",
): void {
  const h = handlers.get("peer:frame");
  if (!h) throw new Error("peer:frame listener 未注册(先 initPeerSync)");
  h({ payload: { from_device_id: fromDeviceId, direction, frame } });
}

/** 待决卡片读取:与 usePendingDecisions 同一判定(生产 decisionCategory),
 *  应答走生产入口 answerInteraction(MessageDecisionCard 同一条路径)。 */
function latestPendingNotice(): { messageId: string; notice: InteractionNotice } | null {
  const messages = useStore.getState().messages;
  for (let index = messages.length - 1; index >= 0; index -= 1) {
    const message = messages[index]!;
    const notice = message.interactionNotice;
    if (!notice || decisionCategory(message) !== "interaction" || !notice.options?.length) continue;
    return { messageId: message.id, notice };
  }
  return null;
}

beforeEach(() => {
  handlers.clear();
  unlistens.length = 0;
  __resetPeerSyncForTests();
  __resetRunningAgentsForTests();
  __resetInteractionsForTests();
  useStore.setState({ messages: [], agentTarget: null });
  useStore.getState().setTerminalTabs([]);
});

// 2026-11-16 用户截图:跨机设备名显示成 [REDACTED:entropy-string]。
// device_name 是显式共享的标识元数据(Rust 出站 hello 直接发
// device.device_name),接收端的通用内容 scrub 不提供任何出站隐私保护,
// 只会涂掉高熵 hostname。渲染前只做结构清洗:控制字符 + trim + 上限。
describe("sanitizePeerDeviceName —— 设备名只做结构清洗", () => {
  it("20+ 字符的高熵 hostname 原样保留(大写/小写/数字/连字符)", () => {
    // 旧实现对设备名跑 Balanced scrub:这一段 4 类字符多样性 + 含数字,
    // 会被 highEntropy 规则命中涂成 [REDACTED:entropy-string]。
    const name = "Lili-MacBook-Pro-M3-2026";
    expect(sanitizePeerDeviceName(name)).toBe(name);
  });

  it("清除 C0 / DEL / C1 控制字符后再 trim(与 Rust is_control 同口径)", () => {
    expect(sanitizePeerDeviceName("  Mac\u0000Book\u007f\u009b Pro\n ")).toBe("MacBook Pro");
  });

  // 展示欺骗纪律(与 Rust `is_forbidden_command_char` 同一份口径):这些字符
  // 不渲染,却能让设备名在列表里看起来是另一台设备(RLO/LRO 反转后续字符、
  // 隔离符改写显示方向)。设备名改走结构清洗后必须逐字删除它们。
  it("清除不可见双向 / 零宽格式字符(ALM、ZW*、bidi 嵌入与隔离、WJ、BOM)", () => {
    const invisible = [
      "\u061C", // ALM
      ...Array.from({ length: 5 }, (_, i) => String.fromCharCode(0x200b + i)), // ZWSP..RLM
      ...Array.from({ length: 5 }, (_, i) => String.fromCharCode(0x202a + i)), // LRE..RLO
      ...Array.from({ length: 5 }, (_, i) => String.fromCharCode(0x2060 + i)), // WJ..INVISIBLE SEPARATOR
      ...Array.from({ length: 4 }, (_, i) => String.fromCharCode(0x2066 + i)), // LRI..PDI
      "\uFEFF", // BOM
    ];
    for (const ch of invisible) {
      expect(sanitizePeerDeviceName(`Mac${ch}Book`)).toBe("MacBook");
      expect(sanitizePeerDeviceName(`  Mac${ch}Book  `)).toBe("MacBook");
    }
  });

  it("fixture:带 RLO 的伪装名清洗后不再与目标设备名视觉相同", () => {
    // 目标设备名,以及一个用 RLO 把尾部反转、想让列表里看起来是同名的对端。
    const target = "Lili-MacBook-Pro";
    const spoof = "\u202E" + target + "\u202C-kill";
    const cleaned = sanitizePeerDeviceName(spoof);
    // 清洗后就是它字面上的字符:没有任何不可见字符参与重排。
    expect(cleaned).toBe(`${target}-kill`);
    expect(cleaned).not.toBe(target);
    expect(cleaned).not.toMatch(/[\u061C\u200B-\u200F\u202A-\u202E\u2060-\u2064\u2066-\u2069\uFEFF]/);
    // 普通高熵 hostname(含同一团队常用的点 / 下划线形态)仍不 scrub。
    for (const name of [target, "Lili-MacBook-Pro-M3-2026", "lili_mac.local"]) {
      expect(sanitizePeerDeviceName(name)).toBe(name);
    }
    // 只剩不可见字符 / 空白 → 空串(不是一段「看起来像名字」的空壳)。
    expect(sanitizePeerDeviceName("\u202E\u200B \uFEFF")).toBe("");
  });

  it("最多 128 个 code point,不切断代理对", () => {
    expect(sanitizePeerDeviceName("a".repeat(200))).toBe("a".repeat(128));
    expect(Array.from(sanitizePeerDeviceName("机".repeat(200))).length).toBe(128);
    expect(sanitizePeerDeviceName("😀".repeat(200))).toBe("😀".repeat(128));
  });

  it("非字符串 / 空白输入 → 空串", () => {
    expect(sanitizePeerDeviceName(undefined)).toBe("");
    expect(sanitizePeerDeviceName(42)).toBe("");
    expect(sanitizePeerDeviceName("   ")).toBe("");
  });
});

describe("peerSync 设备列表缓存", () => {
  it("hello 帧 upsert 设备(online),订阅器收到通知", () => {
    initPeerSync();
    const seen: number[] = [];
    subscribePeerDevices(() => seen.push(1));
    emitPeerFrame("dev-b", {
      type: "hello",
      device_name: "公司 PC",
      protocol_v: 2,
    });
    const devices = listPeerDevices();
    expect(devices).toHaveLength(1);
    expect(devices[0].device_id).toBe("dev-b");
    expect(devices[0].device_name).toBe("公司 PC");
    expect(devices[0].online).toBe(true);
    expect(devices[0].protocol_v).toBe(2);
    expect(devices[0].incompatible_version).toBe(false);
    expect(seen.length).toBeGreaterThan(0);
  });

  it("对端 hello 的 device_name 只做结构清洗,不跑通用内容 scrub", () => {
    // 2026-11-16 用户截图:设备名是显式用于同账号 peer 发现的标识元数据
    // (Rust 出站 hello 直接发 device.device_name),接收端再 Balanced
    // scrub 不能提供任何出站隐私保护 —— 只会把高熵 hostname 涂成
    // [REDACTED:entropy-string]。渲染前只做结构清洗(去控制字符/trim/截断)。
    initPeerSync();
    emitPeerFrame("dev-b", {
      type: "hello", protocol_v: 2,
      device_name: `Lili-MacBook-Pro-M3-2026 ${"x".repeat(300)}`,
      agents: [],
    });
    const name = listPeerDevices()[0]?.device_name ?? "";
    expect(name.startsWith("Lili-MacBook-Pro-M3-2026")).toBe(true);
    expect(name).not.toContain("[REDACTED:");
    expect(Array.from(name).length).toBe(128);
  });

  it("空名 / 纯控制字符名的 hello 回落 device ID(缓存与展示标签一致)", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "\u200B\u202E", agents: [] });
    emitPeerFrame("dev-c", { type: "hello", protocol_v: 2, device_name: "   ", agents: [] });
    const devices = listPeerDevices();
    expect(devices.map((d) => [d.device_id, d.device_name])).toEqual([
      ["dev-b", "dev-b"],
      ["dev-c", "dev-c"],
    ]);
    expect(peerDeviceLabel("dev-b")).toBe("dev-b");
  });

  it("bye 帧标记离线(条目保留置灰)并通知", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "公司 PC", agents: [] });
    emitPeerFrame("dev-b", { type: "bye", reason: "shutdown" });
    const devices = listPeerDevices();
    expect(devices).toHaveLength(1);
    expect(devices[0].online).toBe(false);
  });

  it.each([false, true])("投影清空后移除旧设备并拒收旧帧（新帧先到=%s）", async (newFirst) => {
    const oldDevice = { device_id: "device-old", device_name: "旧账号设备", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 };
    const newDevice = { ...oldDevice, device_id: "device-new", device_name: "新账号设备" };
    const stamp = (revision: number) => ({ projection_epoch: "account-process", projection_revision: String(revision) });
    const newHello = { type: "hello", protocol_v: 2, device_name: newDevice.device_name, stream_id: "new-stream", stream_seq: "1", ...stamp(5) };
    const newAgent = {
      type: "agent_event", event_kind: "appeared", agent_id: "codex", pane_id: "new-pane",
      generation: "2:1", access_mode: "control", stream_id: "new-stream", stream_seq: "2", ...stamp(6),
    };
    let switched = false;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [switched ? newDevice : oldDevice];
      if (cmd === "peer_agent_snapshot") {
        return [
          { from_device_id: "", frame: { type: "projection_watermark", ...stamp(!switched ? 1 : newFirst ? 6 : 5) } },
          ...(switched ? [{ from_device_id: newDevice.device_id, frame: newHello }] : []),
          ...(switched && newFirst ? [{ from_device_id: newDevice.device_id, frame: newAgent }] : []),
        ];
      }
    });
    const stop = initPeerSync();
    const paneExited = vi.fn();
    const unsubscribe = onPeerRemotePaneExit(paneExited);
    try {
      await vi.waitFor(() => expect(listPeerDevices()).toEqual([oldDevice]));
      expect(invokeMock).toHaveBeenCalledWith("peer_agent_snapshot", undefined);
      emitPeerFrame(oldDevice.device_id, { type: "bye", synthetic_presence: true, ...stamp(2) });
      switched = true;
      if (newFirst) {
        emitPeerFrame(newDevice.device_id, newHello);
        emitPeerFrame(newDevice.device_id, newAgent);
        expect(listRunningAgents().map((agent) => agent.paneId)).toEqual(["remote:device-new:new-pane"]);
      }
      emitPeerFrame("", { type: "projection_reset", ...stamp(4) }, "local_exec");
      expect(peerDeviceLabel(oldDevice.device_id)).toBe(oldDevice.device_id);
      expect(paneExited).not.toHaveBeenCalled();

      emitPeerFrame(oldDevice.device_id, { type: "hello", protocol_v: 2, device_name: oldDevice.device_name, stream_id: "old-stream", stream_seq: "2", ...stamp(3) });
      if (!newFirst) emitPeerFrame(newDevice.device_id, newHello);
      await vi.waitFor(() => expect(listPeerDevices().map((d) => d.device_id)).toEqual([newDevice.device_id]));
      emitPeerFrame("", { type: "projection_reset", ...stamp(4) }, "local_exec");
      expect(listPeerDevices().map((d) => d.device_id)).toEqual([newDevice.device_id]);
    } finally {
      unsubscribe();
      stop();
    }
  });

  it("init 时从 peer_list 播种(失败按空表,不抛)", async () => {
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === "peer_list"
        ? [
            {
              device_id: "dev-c",
              device_name: "家里 Mac",
              agents: [],
              online: true,
              protocol_v: 2, incompatible_version: false, last_seen_ms: 1,
            },
          ]
        : undefined,
    );
    initPeerSync();
    await vi.waitFor(() => {
      expect(listPeerDevices().map((d) => d.device_id)).toEqual(["dev-c"]);
    });
  });
});

describe("peerSync agent_event → 远程实例", () => {
  it.each(["hello", "bye"])("synthetic %s采样前后按本机projection水位恢复，并继续接收waiting", async (kind) => {
    for (const included of [true, false]) {
      __resetPeerSyncForTests();
      __resetRunningAgentsForTests();
      __resetInteractionsForTests();
      useStore.setState({ messages: [], agentTarget: null });
      let finish!: (entries: unknown) => void;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
        if (cmd === "peer_agent_snapshot") return new Promise((resolve) => { finish = resolve; });
      });
      const stop = initPeerSync();
      await vi.waitFor(() => expect(finish).toBeTypeOf("function"));
      const revision = (n: number) => ({ projection_epoch: "process-1", projection_revision: String(n) });
      emitPeerFrame("dev-b", { type: kind, ...(kind === "hello" ? { protocol_v: 2 } : {}), device_name: "旧设备名", agents: [], synthetic_presence: true, ...revision(1) });
      emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "新设备名", agents: [], stream_id: "runtime-2", stream_seq: "6", ...revision(2) });
      const waiting = { type: "agent_event", access_mode: "control", event_kind: "waiting", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: "当前问题", options: [{ key: "1", label: "允许" }], waiting_token: "ticket", stream_id: "runtime-2", stream_seq: "7", ...revision(3) };
      emitPeerFrame("dev-b", waiting);
      const baseline = { stream_id: "runtime-2", stream_seq: included ? "7" : "5" };
      finish([
        { from_device_id: "", frame: { type: "projection_watermark", ...revision(included ? 3 : 0) } },
        { from_device_id: "dev-b", frame: { type: "hello", protocol_v: 2, device_name: included ? "新设备名" : "B", agents: [], ...baseline } },
        { from_device_id: "dev-b", frame: included ? waiting : { ...waiting, event_kind: "idle", excerpt: "旧屏幕", ...baseline } },
      ]);
      await new Promise<void>((resolve) => setTimeout(resolve, 0));
      expect(listRunningAgents()[0]?.state).toBe("waiting");
      expect(latestPendingNotice()?.notice.excerpt).toBe("当前问题");
      expect(listPeerDevices()[0]?.device_name).toBe("新设备名");
      emitPeerFrame("dev-b", { ...waiting, excerpt: "下一个问题", waiting_token: "ticket-2", stream_seq: "8", ...revision(4) });
      expect(latestPendingNotice()?.notice.excerpt).toBe("下一个问题");
      stop();
    }
  });

  it("projection缓冲溢出后重取水位吸收synthetic前缀，后续waiting继续生效", async () => {
    let finish!: (entries: unknown) => void;
    let reads = 0;
    const revision = (n: number) => ({ projection_epoch: "process-1", projection_revision: String(n) });
    const waiting = (seq: number, rev: number) => ({ type: "agent_event", access_mode: "control", event_kind: "waiting", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: `问题${rev}`, options: [{ key: "1", label: "允许" }], waiting_token: `ticket-${rev}`, stream_id: "runtime-2", stream_seq: String(seq), ...revision(rev) });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        reads += 1;
        return reads === 1 ? new Promise((resolve) => { finish = resolve; }) : [
          { from_device_id: "", frame: { type: "projection_watermark", ...revision(4100) } },
          { from_device_id: "dev-b", frame: { type: "hello", protocol_v: 2, device_name: "B", agents: [], stream_id: "runtime-2", stream_seq: "4105" } },
          { from_device_id: "dev-b", frame: waiting(4105, 4100) },
        ];
      }
    });
    initPeerSync();
    await vi.waitFor(() => expect(finish).toBeTypeOf("function"));
    for (let i = 1; i <= 4097; i++) emitPeerFrame("dev-b", waiting(i + 5, i));
    emitPeerFrame("dev-b", { type: "bye", synthetic_presence: true, ...revision(4098) });
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [], stream_id: "runtime-2", stream_seq: "4104", ...revision(4099) });
    emitPeerFrame("dev-b", waiting(4105, 4100));
    finish([{ from_device_id: "", frame: { type: "projection_watermark", ...revision(0) } }]);
    await vi.waitFor(() => expect(latestPendingNotice()?.notice.excerpt).toBe("问题4100"));
    expect(reads).toBe(2);
    emitPeerFrame("dev-b", waiting(4106, 4101));
    expect(latestPendingNotice()?.notice.excerpt).toBe("问题4101");
  });
  it.each(["waiting", "agent_exited", "bye"])("reload快照在途时的%s先到达，仍按权威基线衔接", async (kind) => {
    let finish!: (entries: unknown) => void;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: ["agent_access_v1"], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") return new Promise((resolve) => { finish = resolve; });
    });
    initPeerSync();
    await vi.waitFor(() => expect(finish).toBeTypeOf("function"));
    const stamp = { stream_id: "runtime-2", stream_seq: "6" };
    emitPeerFrame("dev-b", kind === "bye" ? { type: "bye", ...stamp } : {
      type: "agent_event", access_mode: "control", event_kind: kind, pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: "采样后问题", options: [{ key: "1", label: "允许" }], waiting_token: "new-ticket", ...stamp,
    });
    finish([
      { from_device_id: "dev-b", frame: { type: "hello", protocol_v: 2, device_name: "B", agents: [], caps: ["agent_access_v1"], stream_id: "runtime-2", stream_seq: "5", retired_stream_ids: ["runtime-1"] } },
      { from_device_id: "dev-b", frame: { type: "agent_event", access_mode: "control", event_kind: "idle", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: "采样时旧屏幕", stream_id: "runtime-2", stream_seq: "5" } },
    ]);
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    if (kind === "waiting") {
      expect(listRunningAgents()[0]?.state).toBe("waiting");
      expect(latestPendingNotice()?.notice.excerpt).toBe("采样后问题");
    } else {
      expect(listRunningAgents()).toEqual([]);
      expect(latestPendingNotice()).toBeNull();
      if (kind === "bye") expect(listPeerDevices()[0]?.online).toBe(false);
    }
  });

  it("reload空Agent快照仍播种设备stream，后续第一个appeared可恢复", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") return [{ from_device_id: "dev-b", frame: {
        type: "hello", protocol_v: 2, device_name: "B", agents: [], stream_id: "runtime-2", stream_seq: "5", retired_stream_ids: ["runtime-1"],
      } }];
    });
    initPeerSync();
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    emitPeerFrame("dev-b", { type: "agent_event", access_mode: "control", event_kind: "appeared", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: "", stream_id: "runtime-2", stream_seq: "6" });
    expect(listRunningAgents()[0]?.generation).toBe("2:2");
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [], stream_id: "runtime-1", stream_seq: "100" });
    emitPeerFrame("dev-b", { type: "agent_event", access_mode: "control", event_kind: "appeared", pane_id: "t1", agent_id: "kimi-code", generation: "1:1", stream_id: "runtime-1", stream_seq: "101" });
    expect(listRunningAgents()[0]?.generation).toBe("2:2");
  });

  it.each([12, 4097])("冷设备播种期间连续%d个增量可恢复最新等待，溢出可靠重取", async (count) => {
    let finish!: (entries: unknown) => void;
    let reads = 0;
    const baseline = (seq: number, waiting = false) => [
      { from_device_id: "dev-b", frame: { type: "hello", protocol_v: 2, device_name: "B", agents: [], stream_id: "runtime-2", stream_seq: String(seq), retired_stream_ids: ["runtime-1"] } },
      { from_device_id: "dev-b", frame: { type: "agent_event", access_mode: "control", event_kind: waiting ? "waiting" : "idle", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: waiting ? "最新问题" : "旧屏幕", options: [{ key: "1", label: "允许" }], waiting_token: "new-ticket", stream_id: "runtime-2", stream_seq: String(seq) } },
    ];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        reads += 1;
        return reads === 1 ? new Promise((resolve) => { finish = resolve; }) : baseline(count + 5, true);
      }
    });
    initPeerSync();
    await vi.waitFor(() => expect(finish).toBeTypeOf("function"));
    for (let index = 0; index < count; index++) emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", event_kind: "waiting", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: index === count - 1 ? "最新问题" : `问题${index}`, options: [{ key: "1", label: "允许" }], waiting_token: "new-ticket", stream_id: "runtime-2", stream_seq: String(index + 6),
    });
    // 退休stream的迟到hello也在窗口内；它不能越过权威退休清单。
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [], stream_id: "runtime-1", stream_seq: "99999" });
    finish(baseline(5));
    await vi.waitFor(() => expect(latestPendingNotice()?.notice.excerpt).toBe("最新问题"));
    expect(listRunningAgents()[0]?.generation).toBe("2:2");
    expect(reads).toBe(count > 4096 ? 2 : 1);
  });

  it.each([false, true])("remount权威快照对账窗口内退出/解决的实例，仍存活=%s", async (present) => {
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: ["agent_access_v1"], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        reads += 1;
        const first = reads === 1;
        const base = { stream_id: "runtime-2", stream_seq: first ? "5" : "8" };
        const control = { from_device_id: "dev-b", frame: { type: "hello", protocol_v: 2, device_name: "B", agents: [], ...base } };
        return [control, ...(first || present ? [{ from_device_id: "dev-b", frame: {
          type: "agent_event", access_mode: "control", event_kind: first ? "waiting" : "busy", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: "继续？", options: [{ key: "1", label: "允许" }], waiting_token: first ? "ticket" : undefined, ...base,
        } }] : [])];
      }
    });
    const stop = initPeerSync();
    await vi.waitFor(() => expect(latestPendingNotice()).not.toBeNull());
    useStore.getState().setAgentTarget({ tabId: "remote:dev-b:t1", agentId: "kimi-code", displayName: "Kimi", label: "Kimi #1", deviceId: "dev-b", generation: "2:2" });
    stop();
    initPeerSync();
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    expect(latestPendingNotice()).toBeNull();
    expect(listRunningAgents()).toHaveLength(present ? 1 : 0);
    if (present) expect(useStore.getState().agentTarget?.generation).toBe("2:2");
    else expect(useStore.getState().agentTarget).toBeNull();
  });

  it("remount同pane换代后waiting快照替换旧实例，旧Chat绑定失效", async () => {
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        reads += 1;
        const stamp = { stream_id: "runtime-2", stream_seq: String(reads + 4) };
        return [
          { from_device_id: "dev-b", frame: { type: "hello", protocol_v: 2, device_name: "B", agents: [], ...stamp } },
          { from_device_id: "dev-b", frame: { type: "agent_event", access_mode: "control", event_kind: "waiting", pane_id: "t1", agent_id: "kimi-code", generation: reads === 1 ? "1:1" : "2:2", excerpt: reads === 1 ? "旧实例" : "新实例", options: [{ key: "1", label: "允许" }], waiting_token: `ticket-${reads}`, ...stamp } },
        ];
      }
    });
    const stop = initPeerSync();
    await vi.waitFor(() => expect(listRunningAgents()[0]?.generation).toBe("1:1"));
    useStore.getState().setAgentTarget({ tabId: "remote:dev-b:t1", agentId: "kimi-code", displayName: "Kimi", label: "Kimi #1", deviceId: "dev-b", generation: "1:1" });
    stop();
    initPeerSync();
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    expect(listRunningAgents()[0]?.generation).toBe("2:2");
    expect(latestPendingNotice()?.notice.excerpt).toBe("新实例");
    expect(useStore.getState().agentTarget).toBeNull();
  });

  it("remount同设备B持续更新不阻止权威快照移除已退出A", async () => {
    let reads = 0;
    let remount = false;
    let sequence = 5;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        reads += 1;
        const sampled = sequence;
        const stamp = { stream_id: "runtime-2", stream_seq: String(sampled) };
        const snapshot = [
          { from_device_id: "dev-b", frame: { type: "hello", protocol_v: 2, device_name: "B", agents: [], ...stamp } },
          ...(!remount ? [{ from_device_id: "dev-b", frame: { type: "agent_event", access_mode: "control", event_kind: "waiting", pane_id: "a", agent_id: "kimi-code", generation: "1:1", excerpt: "A旧问题", options: [{ key: "1", label: "允许" }], waiting_token: "ticket", ...stamp } }] : []),
          { from_device_id: "dev-b", frame: { type: "agent_event", access_mode: "control", event_kind: "busy", pane_id: "b", agent_id: "kimi-code", generation: "2:2", excerpt: "B忙碌", ...stamp } },
        ];
        if (remount) {
          await Promise.resolve();
          sequence += 1;
          emitPeerFrame("dev-b", { type: "agent_event", access_mode: "control", event_kind: "status_update", pane_id: "b", agent_id: "kimi-code", generation: "2:2", excerpt: "", status: { model: `B-${sequence}` }, stream_id: "runtime-2", stream_seq: String(sequence) });
        }
        return snapshot;
      }
    });
    const stop = initPeerSync();
    await vi.waitFor(() => expect(listRunningAgents()).toHaveLength(2));
    useStore.getState().setAgentTarget({ tabId: "remote:dev-b:a", agentId: "kimi-code", displayName: "Kimi", label: "Kimi #1", deviceId: "dev-b", generation: "1:1" });
    stop();
    remount = true;
    initPeerSync();
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    expect(listRunningAgents().map((a) => a.paneId)).toEqual(["remote:dev-b:b"]);
    expect(listRunningAgents()[0]?.status?.model).toBe(`B-${sequence}`);
    expect(latestPendingNotice()).toBeNull();
    expect(useStore.getState().agentTarget).toBeNull();
    expect(reads).toBe(2);
  });

  it("在途快照退休证明纠正反复先到的旧桥Hello，不受touched永久挡住", async () => {
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        reads += 1;
        await Promise.resolve();
        emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "旧端", agents: [], stream_id: "runtime-1", stream_seq: String(reads) });
        const stamp = { stream_id: "runtime-2", stream_seq: "10", retired_stream_ids: ["runtime-1"] };
        return [
          { from_device_id: "dev-b", frame: { type: "hello", protocol_v: 2, device_name: "新端", agents: [], ...stamp } },
          { from_device_id: "dev-b", frame: { type: "agent_event", access_mode: "control", event_kind: "waiting", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: "新实例", options: [{ key: "1", label: "允许" }], waiting_token: "ticket", ...stamp } },
        ];
      }
    });
    initPeerSync();
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    expect(reads).toBe(1);
    expect(listRunningAgents()[0]?.generation).toBe("2:2");
    expect(listPeerDevices()[0]?.device_name).toBe("新端");
  });

  it("采样已离线的空快照包含closed基线，早到waiting/bye不复活设备", async () => {
    let finish!: (entries: unknown) => void;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") return new Promise((resolve) => { finish = resolve; });
    });
    initPeerSync();
    await vi.waitFor(() => expect(finish).toBeTypeOf("function"));
    emitPeerFrame("dev-b", { type: "agent_event", access_mode: "control", event_kind: "waiting", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", excerpt: "旧问题", stream_id: "runtime-2", stream_seq: "6" });
    emitPeerFrame("dev-b", { type: "bye", stream_id: "runtime-2", stream_seq: "7" });
    finish([{ from_device_id: "dev-b", frame: { type: "bye", stream_id: "runtime-2", stream_seq: "7", retired_stream_ids: ["runtime-1"] } }]);
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    expect(listPeerDevices()[0]?.online).toBe(false);
    expect(listRunningAgents()).toEqual([]);
    expect(latestPendingNotice()).toBeNull();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "旧端", agents: [], stream_id: "runtime-1", stream_seq: "100" });
    expect(listPeerDevices()[0]?.online).toBe(false);
  });

  it("真实远端等待帧进入通知与数字应答，resolved/退出/bye收尾", async () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [], caps: ["agent_access_v1"] });
    const base = { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", generation: "123:456", excerpt: "运行测试？" };
    const wait = () => emitPeerFrame("dev-b", { ...base, event_kind: "waiting", waiting_token: "ticket", options: [{ key: "1", label: "允许" }] });
    wait();
    expect(latestPendingNotice()?.notice.tab_id).toBe("remote:dev-b:t1");
    const pending = latestPendingNotice()!;
    void answerInteraction(pending.messageId, "1", pending.notice);
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledWith("peer_interaction_answer", {
      deviceId: "dev-b", paneId: "t1", agentId: "kimi-code", generation: "123:456", waitingToken: "ticket", key: "1",
    }));
    emitPeerFrame("dev-b", { ...base, event_kind: "resolved" });
    expect(latestPendingNotice()).toBeNull();
    wait();
    emitPeerFrame("dev-b", { ...base, event_kind: "exited" });
    expect(latestPendingNotice()).toBeNull();
    wait();
    emitPeerFrame("dev-b", { type: "bye" });
    expect(latestPendingNotice()).toBeNull();
    expect(useStore.getState().messages.filter((m) => m.interactionNotice).every((m) => m.interactionNotice?.status === "resolved")).toBe(true);
  });

  it("Bye 后新连接出现，再到达旧连接 appeared 不能覆盖或恢复旧通知", async () => {
    initPeerSync();
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
    const frame = (stream: string, seq: string, event: Record<string, unknown>) => emitPeerFrame("dev-b", { ...event, stream_id: stream, stream_seq: seq });
    const hello = { type: "hello", protocol_v: 2, device_name: "B", agents: [] };
    const appeared = (generation: string) => ({ type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", event_kind: "appeared", generation, excerpt: "" });
    frame("runtime-1", "1", hello);
    frame("runtime-1", "2", appeared("1:1"));
    frame("runtime-1", "4", { type: "bye" });
    frame("runtime-2", "1", hello);
    frame("runtime-2", "2", appeared("2:2"));
    frame("runtime-1", "3", appeared("1:1"));
    frame("runtime-1", "5", hello);
    frame("runtime-1", "6", appeared("1:1"));
    expect(listRunningAgents()[0]?.generation).toBe("2:2");
  });

  it("远端换代/退出/bye使对应Chat绑定失效，旧代际退出不清新绑定", () => {
    initPeerSync();
    const base = { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", excerpt: "" };
    const bind = (generation: string) => useStore.getState().setAgentTarget({
      tabId: "remote:dev-b:t1", agentId: "kimi-code", displayName: "Kimi Code", label: "Kimi #1", deviceId: "dev-b", generation,
    });
    emitPeerFrame("dev-b", { ...base, event_kind: "appeared", generation: "1:1" });
    bind("1:1");
    emitPeerFrame("dev-b", { ...base, event_kind: "appeared", generation: "2:2" });
    expect(useStore.getState().agentTarget).toBeNull();
    bind("2:2");
    emitPeerFrame("dev-b", { ...base, event_kind: "exited", generation: "1:1" });
    expect(useStore.getState().agentTarget?.generation).toBe("2:2");
    emitPeerFrame("dev-b", { ...base, event_kind: "exited", generation: "2:2" });
    expect(useStore.getState().agentTarget).toBeNull();
    bind("2:2");
    emitPeerFrame("dev-b", { type: "bye" });
    expect(useStore.getState().agentTarget).toBeNull();
  });

  it.each(["pending", "running", "done", "failed"] as const)("实时同类型换代清掉 %s 任务的旧实例指针，保留任务状态与设备身份", async (state) => {
    useStore.setState({ todoList: [] });
    initPeerSync();
    const paneId = "remote:dev-b:t1";
    const base = { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", excerpt: "" };
    emitPeerFrame("dev-b", { ...base, event_kind: "appeared", generation: "1:1" });
    const id = await useStore.getState().addAgentTodo({
      title: "联调", brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId },
      watchPaneId: paneId,
    })!;
    useStore.setState((s) => ({ todoList: s.todoList.map((item) => ({ ...item, state })) }));
    const before = useStore.getState().todoList.find((item) => item.id === id)!;
    // 同类型快速重启可以只有 appeared，没有旧实例 exited。
    emitPeerFrame("dev-b", { ...base, event_kind: "appeared", generation: "2:2" });
    const expected = {
      ...before,
      target: { agentId: "kimi-code", deviceId: "dev-b", ...(state === "running" ? { paneId } : {}) },
      watchPaneId: undefined,
    };
    await vi.waitFor(() => expect(useStore.getState().todoList.find((item) => item.id === id)).toEqual(expected));
    expect(listRunningAgents()[0]).toMatchObject({ generation: "2:2", agentId: "kimi-code" });
    // 迟到旧退出被代际闸拒收，清钉不能依赖这帧到达。
    emitPeerFrame("dev-b", { ...base, event_kind: "exited", generation: "1:1" });
    expect(useStore.getState().todoList.find((item) => item.id === id)).toEqual(expected);
    expect(listRunningAgents()[0]?.generation).toBe("2:2");
  });

  it("远端回答回执迟到时不能把新菜单标成已回答", async () => {
    let resolve!: (label: string) => void;
    invokeMock.mockImplementation(async (cmd: string) => cmd === "peer_interaction_answer"
      ? new Promise<string>((r) => { resolve = r; }) : undefined);
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [], caps: ["agent_access_v1"] });
    const base = { type: "agent_event", access_mode: "control", event_kind: "waiting", pane_id: "t1", agent_id: "kimi-code", generation: "1:1", options: [{ key: "1", label: "允许" }] };
    emitPeerFrame("dev-b", { ...base, excerpt: "旧菜单", waiting_token: "ticket-1" });
    const pending = latestPendingNotice()!;
    void answerInteraction(pending.messageId, "1", pending.notice);
    await vi.waitFor(() => expect(resolve).toBeTypeOf("function"));
    emitPeerFrame("dev-b", { ...base, excerpt: "新菜单", waiting_token: "ticket-2" });
    resolve("允许");
    await new Promise<void>((r) => setTimeout(r, 0));
    expect(latestPendingNotice()?.notice.excerpt).toBe("新菜单");
  });

  it("reload 快照建立stream基线，随后waiting增量生效而旧stream不能重建", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: ["agent_access_v1"], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") return [{ from_device_id: "dev-b", frame: {
        type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", event_kind: "idle", excerpt: "",
        stream_id: "runtime-2", stream_seq: "5", retired_stream_ids: ["runtime-1"],
      } }];
    });
    initPeerSync();
    await vi.waitFor(() => expect(listRunningAgents()[0]?.generation).toBe("2:2"));
    emitPeerFrame("dev-b", { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", event_kind: "waiting", excerpt: "继续？", options: [{ key: "1", label: "继续" }], waiting_token: "new-ticket", stream_id: "runtime-2", stream_seq: "6" });
    expect(latestPendingNotice()?.notice.excerpt).toBe("继续？");
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [], stream_id: "runtime-1", stream_seq: "99" });
    emitPeerFrame("dev-b", { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", generation: "1:1", event_kind: "appeared", stream_id: "runtime-1", stream_seq: "100" });
    expect(listRunningAgents()[0]?.generation).toBe("2:2");
    // 合成presence生命周期不重置顺序闸；旧序号在hello后也不能复活。
    emitPeerFrame("dev-b", { type: "bye", synthetic_presence: true });
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [], synthetic_presence: true });
    emitPeerFrame("dev-b", { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", generation: "2:2", event_kind: "appeared", stream_id: "runtime-2", stream_seq: "4" });
    expect(listRunningAgents()).toEqual([]);
  });
  it("新等待帧缺少票时撤销上一菜单票", () => {
    initPeerSync();
    const base = { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", generation: "123:456", event_kind: "waiting", options: [{ key: "1", label: "允许" }] };
    emitPeerFrame("dev-b", { ...base, excerpt: "旧问题", waiting_token: "old-ticket" });
    emitPeerFrame("dev-b", { ...base, excerpt: "新问题" });
    expect(listRunningAgents()[0]?.waitingToken).toBeUndefined();
  });

  it("播种期间退出的实例不被迟到快照复活", async () => {
    let finish!: (value: unknown) => void;
    let snapshots = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", agents: [], caps: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        snapshots += 1;
        return snapshots === 1 ? new Promise((resolve) => { finish = resolve; }) : [];
      }
    });
    const stop = initPeerSync();
    await vi.waitFor(() => expect(finish).toBeTypeOf("function"));
    emitPeerFrame("dev-b", { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", event_kind: "exited", generation: "123:456" });
    finish([{ from_device_id: "dev-b", frame: { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", event_kind: "waiting", generation: "123:456" } }]);
    await vi.waitFor(() => expect(snapshots).toBe(2));
    expect(listRunningAgents()).toEqual([]);
    stop();
  });

  it("保留远端等待的实例代际、一次性票和菜单选项", () => {
    initPeerSync();
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", event_kind: "waiting",
      excerpt: "运行测试？", generation: "123:456", waiting_token: "waiting-1",
      options: [{ key: "1", label: "允许" }, { key: "2", label: "拒绝" }],
    });
    expect(listRunningAgents()[0]).toMatchObject({
      generation: "123:456", waitingToken: "waiting-1",
      options: [{ key: "1", label: "允许" }, { key: "2", label: "拒绝" }],
    });
  });

  it("旧代际退出和状态更新不污染同 pane 新实例", () => {
    initPeerSync();
    const base = { type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", excerpt: "" };
    emitPeerFrame("dev-b", { ...base, event_kind: "appeared", generation: "123:456" });
    emitPeerFrame("dev-b", { ...base, event_kind: "appeared", generation: "124:789" });
    emitPeerFrame("dev-b", { ...base, event_kind: "status_update", generation: "123:456", status: { model: "old" } });
    emitPeerFrame("dev-b", { ...base, event_kind: "exited", generation: "123:456" });
    expect(listRunningAgents()).toHaveLength(1);
    expect(listRunningAgents()[0]).toMatchObject({ generation: "124:789" });
    expect(listRunningAgents()[0]?.status?.model).not.toBe("old");
  });

  it("WebView 重载从 Rust 投影恢复已在线的远端运行实例", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "公司 PC", agents: [], caps: ["agent_access_v1"], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") return [{ from_device_id: "dev-b", frame: {
        type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code", generation: "123:456",
        event_kind: "idle", excerpt: "已完成测试", options: [],
      } }];
      return undefined;
    });
    initPeerSync();
    await vi.waitFor(() => expect(listRunningAgents()[0]).toMatchObject({
      paneId: "remote:dev-b:t1", generation: "123:456", excerpt: "已完成测试",
      origin: { deviceId: "dev-b", deviceName: "公司 PC" },
    }));
  });

  it("agent_event upserts remote instance with origin", () => {
    initPeerSync();
    emitPeerFrame("dev-b", {
      type: "hello", protocol_v: 2,
      device_name: "公司 PC",
      agents: [{ agent_id: "kimi-code", display_name: "Kimi Code" }],
    });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      excerpt: "编译中",
    });
    const remote = listRunningAgents().find((a) => a.paneId === "remote:dev-b:t1");
    expect(remote?.origin).toEqual({ deviceId: "dev-b", deviceName: "公司 PC" });
    expect(remote?.state).toBe("running");
    expect(remote?.excerpt).toBe("编译中");
  });

  it("hello 未到时 deviceName 回退 deviceId;waiting 事件带状态", () => {
    initPeerSync();
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "waiting",
      excerpt: "等你确认",
    });
    const remote = listRunningAgents().find((a) => a.paneId === "remote:dev-b:t1");
    expect(remote?.origin?.deviceName).toBe("dev-b");
    expect(remote?.state).toBe("waiting");
  });

  it("agent_exited 事件摘除对应远程实例", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      excerpt: "",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "exited",
      excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("agent_exited 后迟到的 status_update 不复活卡片(乱序回归,2026-10-17 review 阻塞 1)", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      excerpt: "",
      cwd: "/Users/x/new",
      project: "新站",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "exited",
      excerpt: "",
    });
    expect(listRunningAgents().find((a) => a.paneId === "remote:dev-b:t1")).toBeUndefined();
    // 补推帧可能因乱序晚于退出事件到达:带 status / 旧 cwd / 旧 project
    // 也不得建卡,否则对端旧值会以幽灵卡片形式复活。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "status_update",
      excerpt: "",
      status: { model: "K3", context_pct: 13 },
      cwd: "/Users/x/old",
      project: "旧站",
    });
    expect(listRunningAgents().find((a) => a.paneId === "remote:dev-b:t1")).toBeUndefined();
  });

  it("bye 之后迟到的 busy 不复活离线设备的卡片(乱序回归,2026-10-17 review)", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(1);
    emitPeerFrame("dev-b", { type: "bye" });
    expect(listRunningAgents()).toHaveLength(0);
    // bye 与 agent_event 走不同通道:presence 离线先落定后,缓冲里的
    // busy 可能才被放出 —— 已知离线设备的迟到帧必须丢弃。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      excerpt: "迟到的开工",
    });
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("agent_exited 同清远程 todo 的死钉(2026-10-16,最终 review N-5):target.paneId 清除,device 身份保留", async () => {
    useStore.setState({ todoList: [] });
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    const id = (await useStore.getState().addAgentTodo({
      title: "联调",
      brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
    }))!;
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      event_kind: "exited",
      excerpt: "",
    });
    await vi.waitFor(() => {
      const item = useStore.getState().todoList.find((t) => t.id === id)!;
      expect(item.target.paneId).toBeUndefined();
      expect(item.target.deviceId, "设备身份保留供重派").toBe("dev-b");
    });
  });

  it("agent_event 携带 cwd/project(2026-10-17,卡片字段对齐)注册进远程实例", () => {
    initPeerSync();
    emitPeerFrame("dev-b", {
      type: "hello", protocol_v: 2,
      device_name: "公司 PC",
      agents: [],
    });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      excerpt: "",
      cwd: "/Users/x/proj",
      project: "文档站",
    });
    const remote = listRunningAgents().find((a) => a.paneId === "remote:dev-b:t1");
    expect(remote?.cwd).toBe("/Users/x/proj");
    expect(remote?.project).toBe("文档站");
    // 旧版对端帧(缺两键)/ 形状不合法(非字符串)不覆盖已有值。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "idle",
      excerpt: "完成",
    });
    let cur = listRunningAgents().find((a) => a.paneId === "remote:dev-b:t1");
    expect(cur?.cwd).toBe("/Users/x/proj");
    expect(cur?.project).toBe("文档站");
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "idle",
      excerpt: "",
      cwd: 42,
      project: { fake: true },
    });
    cur = listRunningAgents().find((a) => a.paneId === "remote:dev-b:t1");
    expect(cur?.cwd).toBe("/Users/x/proj");
    expect(cur?.project).toBe("文档站");
    // 新版对端权威清除:显式空串 = 清掉标签(不是缺键)。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "status_update",
      excerpt: "",
      project: "",
    });
    cur = listRunningAgents().find((a) => a.paneId === "remote:dev-b:t1");
    expect(cur?.project).toBe("");
    expect(cur?.cwd).toBe("/Users/x/proj");
  });

  it("未知 event_kind(未来词表扩充)fail-closed 忽略,不建实例", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      event_kind: "teleporting",
      excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(0);
  });
});

// ─── 远端实例序号(2026-11-16):展示序号同源投影 ──────────────────────────
// 本机 runningAgents 是实例序号的唯一分配者;peer 帧携带发送端序号时
// 接收端直接沿用(同一实例在两端显示同一个 #N),不再为已知远端序号另取
// 本机号。序号只是展示元数据,不参与路由 / 授权 / 换代 —— 真实寻址仍是
// device_id + tab_id + agent_id + generation。
describe("peerSync 远端实例序号", () => {
  it("同一远端实例沿用发送端 #4,不在接收端重排为 #1", () => {
    initPeerSync();
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t4",
      agent_id: "kimi-code",
      event_kind: "appeared",
      generation: "42:4",
      excerpt: "",
      instance_number: 4,
    });
    expect(listRunningAgents()[0]).toMatchObject({
      paneId: "remote:dev-b:t4",
      instanceId: "kimi-code #4",
      instanceNumber: 4,
      generation: "42:4",
    });
  });

  it("迟到序号在纯幂等 status_update 上原地纠正,来源 / 代际 / 身份不变", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "公司 PC", agents: [] });
    // 首帧先于发送端序号同步到达:允许短暂回退编号。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t4",
      agent_id: "kimi-code",
      event_kind: "busy",
      generation: "42:4",
      excerpt: "编译中",
    });
    expect(listRunningAgents()[0]).toMatchObject({
      instanceId: "kimi-code #1",
      instanceNumber: 1,
    });
    // 纠正帧除序号外没有任何字段变化(无 status / cwd / project / 代际
    // 变化)—— 幂等比较必须把序号算进去,否则纠正会被吞掉。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t4",
      agent_id: "kimi-code",
      event_kind: "status_update",
      generation: "42:4",
      excerpt: "",
      instance_number: 4,
    });
    expect(listRunningAgents()[0]).toMatchObject({
      paneId: "remote:dev-b:t4",
      instanceId: "kimi-code #4",
      instanceNumber: 4,
      agentId: "kimi-code",
      generation: "42:4",
      origin: { deviceId: "dev-b", deviceName: "公司 PC" },
      excerpt: "编译中",
    });
    expect(listRunningAgents()).toHaveLength(1);
  });

  it("修正到 #4 后的缺键增量不清掉序号(与 cwd / project 同口径)", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "公司 PC", agents: [] });
    // 首帧先于序号同步:回退编号 #1。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t4",
      agent_id: "kimi-code",
      event_kind: "busy",
      generation: "42:4",
      excerpt: "编译中",
    });
    expect(listRunningAgents()[0]).toMatchObject({ instanceNumber: 1 });
    // 权威序号到达,原地纠正到 #4。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t4",
      agent_id: "kimi-code",
      event_kind: "status_update",
      generation: "42:4",
      excerpt: "",
      instance_number: 4,
    });
    expect(listRunningAgents()[0]).toMatchObject({
      instanceId: "kimi-code #4",
      instanceNumber: 4,
    });
    // 后续同代际增量缺键(旧端转发 / 序号尚未再次同步):不清掉 #4。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t4",
      agent_id: "kimi-code",
      event_kind: "status_update",
      generation: "42:4",
      excerpt: "",
    });
    expect(listRunningAgents()[0]).toMatchObject({
      instanceId: "kimi-code #4",
      instanceNumber: 4,
      generation: "42:4",
    });
    expect(listRunningAgents()).toHaveLength(1);
  });

  it("换代后的缺键帧不得沿用旧实例序号", () => {
    initPeerSync();
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t4",
      agent_id: "kimi-code",
      event_kind: "appeared",
      generation: "42:4",
      excerpt: "",
      instance_number: 4,
    });
    expect(listRunningAgents()[0]).toMatchObject({ instanceNumber: 4 });
    // 同 tab 同 agent 换代出现、新实例缺键:不复制旧号,走接收端回退编号。
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t4",
      agent_id: "kimi-code",
      event_kind: "appeared",
      generation: "43:9",
      excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(1);
    expect(listRunningAgents()[0]).toMatchObject({
      generation: "43:9",
      instanceNumber: 1,
      instanceId: "kimi-code #1",
    });
  });

  it("旧端完全不带序号时保持原回退规则(跨设备递增、互不干扰)", () => {
    initPeerSync();
    for (const [dev, tab] of [["dev-b", "t1"], ["dev-c", "t9"]] as const) {
      emitPeerFrame(dev, {
        type: "agent_event", access_mode: "control",
        pane_id: tab,
        agent_id: "kimi-code",
        generation: "1:1",
        event_kind: "busy",
        excerpt: "",
      });
    }
    const ids = listRunningAgents().map((a) => [a.paneId, a.instanceId, a.instanceNumber]);
    expect(ids).toEqual([
      ["remote:dev-b:t1", "kimi-code #1", 1],
      ["remote:dev-c:t9", "kimi-code #2", 2],
    ]);
  });

  it.each([
    ["零", 0],
    ["负数", -3],
    ["小数", 2.5],
    ["NaN", Number.NaN],
    ["超出安全整数", Number.MAX_SAFE_INTEGER + 1],
    ["字符串", "4"],
  ])("非法序号(%s)不得成为展示序号", (_label, value) => {
    initPeerSync();
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t4",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      excerpt: "",
      instance_number: value,
    });
    expect(listRunningAgents()[0]).toMatchObject({
      instanceId: "kimi-code #1",
      instanceNumber: 1,
    });
  });
});

describe("peerSync 设备离线清理", () => {
  it("peer offline marks its instances removed", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-c", { type: "hello", protocol_v: 2, device_name: "C", agents: [] });
    for (const [dev, tab] of [
      ["dev-b", "t1"],
      ["dev-b", "t2"],
      ["dev-c", "t9"],
    ] as const) {
      emitPeerFrame(dev, {
        type: "agent_event", access_mode: "control",
        pane_id: tab,
        agent_id: "kimi-code",
        generation: "1:1",
        event_kind: "busy",
        excerpt: "",
      });
    }
    expect(listRunningAgents()).toHaveLength(3);
    emitPeerFrame("dev-b", { type: "bye" });
    const rest = listRunningAgents();
    expect(rest).toHaveLength(1);
    expect(rest[0].paneId).toBe("remote:dev-c:t9");
  });

  it("本地 snapshot reconcile 不摘除远程实例", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      excerpt: "",
    });
    // 本地 watcher 快照(只含本地 pane)不得把 remote: 条目当幽灵清掉。
    applyAgentStatusSnapshot([]);
    expect(listRunningAgents().map((a) => a.paneId)).toEqual(["remote:dev-b:t1"]);
  });

  it("bye 同清 pending 远程条目的死钉(2026-10-16 review fix):target.paneId / watchPaneId 清除,device 身份与 pending 态保留", async () => {
    useStore.setState({ todoList: [] });
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "busy", excerpt: "",
    });
    const id = (await useStore.getState().addAgentTodo({
      title: "联调",
      brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-b", paneId: "remote:dev-b:t1" },
      watchPaneId: "remote:dev-b:t1",
    }))!;
    emitPeerFrame("dev-b", { type: "bye" });
    await vi.waitFor(() => {
      const item = useStore.getState().todoList.find((t) => t.id === id)!;
      expect(item.state).toBe("pending"); // pending 不标 down(有意),但死钉必清
      expect(item.target.paneId).toBeUndefined();
      expect(item.watchPaneId).toBeUndefined();
      expect(item.target.deviceId, "设备身份保留供重派").toBe("dev-b");
      expect(item.target.agentId).toBe("kimi-code");
    });
  });

  it("bye 清钉不动 running 条目的在途 target 钉(unpin 语义:在途由 link down + 对账收敛)", async () => {
    useStore.setState({ todoList: [] });
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "busy", excerpt: "",
    });
    const id = (await useStore.getState().addAgentTodo({
      title: "联调",
      brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-b" },
    }))!;
    await useStore.getState().markAgentTodoRunning(id, "remote:dev-b:t1");
    emitPeerFrame("dev-b", { type: "bye" });
    const item = useStore.getState().todoList.find((t) => t.id === id)!;
    expect(item.state).toBe("running");
    expect(item.target.paneId).toBe("remote:dev-b:t1"); // 在途钉不清
  });

  it("播种即离线路径同样补 unpin(与 bye 同路径)", async () => {
    useStore.setState({ todoList: [] });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "coordination_scheduling_authority") {
        return { authority: "legacy", writer_epoch: 0, tombstone: false };
      }
      return cmd === "peer_list"
        ? [{ device_id: "dev-c", device_name: "C", agents: [], online: false, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }]
        : undefined;
    });
    // 残留的 remote: 实例 + 钉着它的 pending 条目(模拟上次会话遗留)。
    initPeerSync();
    emitPeerFrame("dev-c", {
      type: "agent_event", access_mode: "control", pane_id: "t9", agent_id: "kimi-code",
      generation: "1:1", event_kind: "busy", excerpt: "",
    });
    const id = (await useStore.getState().addAgentTodo({
      title: "联调",
      brief: "b",
      target: { agentId: "kimi-code", deviceId: "dev-c", paneId: "remote:dev-c:t9" },
    }))!;
    // 播种是异步的(peerList().then),等 unpin 落定。
    await vi.waitFor(() => {
      expect(useStore.getState().todoList.find((t) => t.id === id)!.target.paneId).toBeUndefined();
    });
    expect(listRunningAgents()).toHaveLength(0);
    expect(useStore.getState().todoList.find((t) => t.id === id)!.target.deviceId).toBe("dev-c");
  });
});

describe("peerSync v2 钩子与离线清理", () => {
  it("remote_grant_requested (local_exec) / grant_sync / bye 离线钩子路由到已注册回调", () => {
    initPeerSync();
    const grants: unknown[] = [];
    const syncs: unknown[] = [];
    const offlines: string[] = [];
    onPeerGrantRequest((frame, event) => grants.push([frame, event.direction]));
    onPeerGrantSync((frame, event) => syncs.push([frame, event.from_device_id]));
    onPeerDeviceOffline((deviceId) => offlines.push(deviceId));
    emitPeerFrame(
      "dev-b",
      {
        type: "remote_grant_requested",
        grant_id: "g1",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-1",
        preview: "npm test",
      },
      "local_exec",
    );
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g1",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-1",
      action: "resolved",
      status: "approved",
    });
    emitPeerFrame("dev-b", { type: "bye", reason: "offline" });
    expect(grants).toHaveLength(1);
    expect((grants[0] as [unknown, string])[1]).toBe("local_exec");
    expect(syncs).toHaveLength(1);
    expect(offlines).toEqual(["dev-b"]);
  });

  it("bye 后 grant_sync 仍送达(只消卡不建卡),incoming remote_grant_requested 仍丢弃", () => {
    initPeerSync();
    const grants: unknown[] = [];
    const syncs: unknown[] = [];
    onPeerGrantRequest((f) => grants.push(f));
    onPeerGrantSync((f) => syncs.push(f));
    emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2 });
    emitPeerFrame("dev-b", {
      type: "remote_grant_requested",
      grant_id: "g-pre-bye",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-1",
      preview: "ls",
    });
    expect(grants).toHaveLength(1);
    emitPeerFrame("dev-b", { type: "bye", reason: "offline" });
    emitPeerFrame("dev-b", {
      type: "remote_grant_requested",
      grant_id: "g1",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-1",
      preview: "ls",
    });
    emitPeerFrame("dev-b", {
      type: "grant_sync",
      grant_id: "g1",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "gen-1",
      action: "resolved",
      status: "approved",
    });
    expect(grants).toHaveLength(1);
    expect(syncs).toHaveLength(1);
  });

  it("未注册钩子时对应帧静默忽略(不抛)", () => {
    initPeerSync();
    expect(() =>
      emitPeerFrame("dev-b", {
        type: "grant_sync",
        grant_id: "g1",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "gen-1",
        action: "resolved",
        status: "approved",
      }),
    ).not.toThrow();
  });
});

describe("peerSync fail-closed", () => {
  it("unknown frame type is ignored without throw", () => {
    initPeerSync();
    expect(() =>
      emitPeerFrame("dev-b", { type: "future_feature", x: 1 }),
    ).not.toThrow();
    expect(listPeerDevices()).toHaveLength(0);
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("形状不合法的帧(缺必填字段)忽略不抛", () => {
    initPeerSync();
    expect(() => emitPeerFrame("dev-b", { type: "hello" })).not.toThrow();
    expect(() =>
      emitPeerFrame("dev-b", { type: "agent_event", pane_id: "t1" }),
    ).not.toThrow();
    expect(listPeerDevices()).toHaveLength(0);
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("空 tab_id / 非对象 status 一律 fail-closed", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control",
      pane_id: "",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(0);
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "busy", excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(1);
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "status_update", excerpt: "",
      status: { model: "claude-sonnet", context_pct: 42 },
    });
    expect(listRunningAgents()[0]?.status).toEqual({ model: "claude-sonnet", context_pct: 42 });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "status_update", excerpt: "",
      status: ["not", "an", "object"],
    });
    expect(listRunningAgents()).toHaveLength(1);
    expect(listRunningAgents()[0]?.status).toEqual({ model: "claude-sonnet", context_pct: 42 });
  });

  it("bye 后迟到的 grant_request 不再弹卡(离线设备的非 agent 帧同样丢弃)", () => {
    initPeerSync();
    const seen: unknown[] = [];
    onPeerGrantRequest((frame) => seen.push(frame));
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    // 正向基线：设备在线时合法 v2 remote_grant_requested 必须正常触发回调
    emitPeerFrame("dev-b", {
      type: "remote_grant_requested",
      grant_id: "g0",
      device_id: "dev-b",
      device_name: "B",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      preview: "npm test",
    });
    expect(seen).toHaveLength(1);

    emitPeerFrame("dev-b", { type: "bye" });
    expect(() =>
      emitPeerFrame("dev-b", {
        type: "remote_grant_requested",
        grant_id: "g1",
        device_id: "dev-b",
        device_name: "B",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "1:1",
        preview: "npm test",
      }),
    ).not.toThrow();
    expect(seen).toHaveLength(1);
  });

  it("hello 重新打开离线闸:bye → hello → busy 可重新建卡", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", { type: "bye" });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "busy", excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(0);
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "busy", excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(1);
  });

  it("bye 之后的陈旧 online 播种不得重新打开离线闸", async () => {
    let resolveList!: (value: unknown) => void;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") {
        return new Promise((resolve) => {
          resolveList = resolve;
        });
      }
      return undefined;
    });
    initPeerSync();
    await vi.waitFor(() => expect(resolveList).toBeTypeOf("function"));
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", { type: "bye" });
    // 请求发出时设备还在线:bye 之后才返回的陈旧快照不得把闸打开。
    resolveList([
      { device_id: "dev-b", device_name: "B", agents: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
    ]);
    await new Promise((resolve) => setTimeout(resolve, 0));
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "busy", excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(0);
  });

  it("bye 后回读仍离线时按退避重试,闸最终被在线回读打开", async () => {
    vi.useFakeTimers();
    try {
      let online = false;
      let calls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd !== "peer_list") return undefined;
        calls += 1;
        return [
          { device_id: "dev-b", device_name: "B", agents: [], online, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
        ];
      });
      initPeerSync();
      await vi.advanceTimersByTimeAsync(0); // 播种落定(离线)
      emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
      emitPeerFrame("dev-b", { type: "bye" });
      // 第一轮回读(3s):本端 relay 仍在重连,对端在 Rust 注册表里离线。
      await vi.advanceTimersByTimeAsync(3000);
      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(false);
      // 对端恢复在线:退避 6s 后的第二轮回读必须把离线闸打开。
      online = true;
      await vi.advanceTimersByTimeAsync(6000);
      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(true);
      emitPeerFrame("dev-b", {
        type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
        generation: "1:1", event_kind: "busy", excerpt: "",
      });
      expect(listRunningAgents()).toHaveLength(1);
      expect(calls).toBeGreaterThanOrEqual(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("回读失败仍按退避重试,闸全开后停止轮询", async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      let online = false;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd !== "peer_list") return undefined;
        calls += 1;
        if (calls === 2) throw new Error("boom");
        return [
          { device_id: "dev-b", device_name: "B", agents: [], online, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
        ];
      });
      initPeerSync();
      await vi.advanceTimersByTimeAsync(0); // 播种落定(离线)
      emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
      emitPeerFrame("dev-b", { type: "bye" });
      await vi.advanceTimersByTimeAsync(3000); // 第 1 轮回读:失败
      expect(calls).toBe(2);
      online = true;
      await vi.advanceTimersByTimeAsync(6000); // 第 2 轮回读:成功开闸
      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(true);
      await vi.advanceTimersByTimeAsync(60_000);
      expect(calls).toBe(3); // 闸全开后不再轮询
    } finally {
      vi.useRealTimers();
    }
  });

  it("回读最多 5 轮:设备持续离线时停止轮询", async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd !== "peer_list") return undefined;
        calls += 1;
        return [
          { device_id: "dev-b", device_name: "B", agents: [], online: false, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
        ];
      });
      initPeerSync();
      await vi.advanceTimersByTimeAsync(0); // 播种(calls = 1)
      emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
      emitPeerFrame("dev-b", { type: "bye" });
      await vi.advanceTimersByTimeAsync(200_000);
      // 3s / 9s / 21s / 45s / 75s 五轮后停(封顶后交给 hello)。
      expect(calls).toBe(1 + 5);
    } finally {
      vi.useRealTimers();
    }
  });

  it("unlisten 停止退避回读(在排与在途都不再发请求)", async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd !== "peer_list") return undefined;
        calls += 1;
        return [
          { device_id: "dev-b", device_name: "B", agents: [], online: false, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
        ];
      });
      const stop = initPeerSync();
      await vi.advanceTimersByTimeAsync(0);
      await vi.advanceTimersByTimeAsync(0);
      emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
      emitPeerFrame("dev-b", { type: "bye" });
      const before = calls;
      stop();
      await vi.advanceTimersByTimeAsync(120_000);
      expect(calls).toBe(before);
    } finally {
      vi.useRealTimers();
    }
  });

  it("unlisten 作废在途回读(不吸收 online、不触发对账、不重排)", async () => {
    vi.useFakeTimers();
    try {
      const pending: Array<(value: unknown) => void> = [];
      let calls = 0;
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd !== "peer_list") return Promise.resolve(undefined);
        calls += 1;
        return new Promise((resolve) => pending.push(resolve));
      });
      const stop = initPeerSync();
      await vi.advanceTimersByTimeAsync(0);
      pending[0]([]);
      await vi.advanceTimersByTimeAsync(0);
      emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2 });
      emitPeerFrame("dev-b", { type: "bye" });
      emitPeerFrame("dev-c", { type: "hello", device_name: "C", protocol_v: 2 });
      emitPeerFrame("dev-c", { type: "bye" });
      await vi.advanceTimersByTimeAsync(3000);
      expect(calls).toBe(2);
      stop();
      pending[1]([
        { device_id: "dev-b", device_name: "B", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
        { device_id: "dev-c", device_name: "C", online: false, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
      ]);
      await vi.advanceTimersByTimeAsync(0);
      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(false);
      await vi.advanceTimersByTimeAsync(120_000);
      expect(calls).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("回读把设备从离线翻回在线后停止该设备轮询", async () => {
    vi.useFakeTimers();
    try {
      let online = false;
      let calls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd !== "peer_list") return undefined;
        calls += 1;
        return [
          { device_id: "dev-b", device_name: "B", online, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
        ];
      });
      initPeerSync();
      await vi.advanceTimersByTimeAsync(0);
      emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2 });
      emitPeerFrame("dev-b", { type: "bye" });
      online = true;
      await vi.advanceTimersByTimeAsync(3000);
      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(true);
      const afterOnline = calls;
      await vi.advanceTimersByTimeAsync(12_000);
      expect(calls).toBe(afterOnline);
    } finally {
      vi.useRealTimers();
    }
  });

  it("畸形 peer_list 响应算一次失败尝试,不中断自愈", async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd !== "peer_list") return undefined;
        calls += 1;
        if (calls === 2) return { bad: true };
        return [
          {
            device_id: "dev-b",
            device_name: "B",
            agents: [],
            online: calls >= 3,
            protocol_v: 2, incompatible_version: false, last_seen_ms: 1,
          },
        ];
      });
      initPeerSync();
      await vi.advanceTimersByTimeAsync(0); // 播种(calls = 1,离线)
      emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
      emitPeerFrame("dev-b", { type: "bye" });
      await vi.advanceTimersByTimeAsync(3000); // 第 1 轮:畸形响应
      expect(calls).toBe(2);
      await vi.advanceTimersByTimeAsync(6000); // 第 2 轮:在线开闸
      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(true);
      expect(calls).toBe(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("回读在途时再来 bye:陈旧 online 结果作废,不重开离线闸", async () => {
    vi.useFakeTimers();
    try {
      const pending: Array<(value: unknown) => void> = [];
      invokeMock.mockImplementation((cmd: string) => {
        if (cmd !== "peer_list") return Promise.resolve(undefined);
        return new Promise((resolve) => pending.push(resolve));
      });
      initPeerSync();
      emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
      emitPeerFrame("dev-b", { type: "bye" });
      await vi.advanceTimersByTimeAsync(3000); // 回读发出(在途)
      const refresh = pending[pending.length - 1];
      // 回读在途时设备再次 hello + bye:代数 +1。
      emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
      emitPeerFrame("dev-b", { type: "bye" });
      // 迟到结果声称在线:不得重开闸。
      refresh([
        { device_id: "dev-b", device_name: "B", agents: [], online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
      ]);
      await vi.advanceTimersByTimeAsync(0);
      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(false);
      emitPeerFrame("dev-b", {
        type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
        event_kind: "busy", excerpt: "",
      });
      expect(listRunningAgents()).toHaveLength(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it("status 逐字段收窄:非法字段丢弃,合法字段保留", () => {
    initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "busy", excerpt: "",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "status_update", excerpt: "",
      status: {
        model: {},
        permission: 42,
        thinking: "high",
        context_pct: Number.NaN,
        context_detail: 7,
      },
    });
    expect(listRunningAgents()[0]?.status).toEqual({ thinking: "high" });
  });

  it("陈旧的 offline 播种不把刚 hello 的设备降级(启动竞态)", async () => {
    let resolveList!: (value: unknown) => void;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") {
        return new Promise((resolve) => {
          resolveList = resolve;
        });
      }
      return undefined;
    });
    initPeerSync();
    await vi.waitFor(() => expect(resolveList).toBeTypeOf("function"));
    emitPeerFrame("dev-b", { type: "hello", protocol_v: 2, device_name: "B", agents: [] });
    expect(listPeerDevices()[0]?.online).toBe(true);
    resolveList([
      { device_id: "dev-b", device_name: "B", agents: [], online: false, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
    ]);
    await new Promise((resolve) => setTimeout(resolve, 0));
    // hello 已置在线:陈旧快照不得降级,后续帧仍可建卡。
    expect(listPeerDevices()[0]?.online).toBe(true);
    emitPeerFrame("dev-b", {
      type: "agent_event", access_mode: "control", pane_id: "t1", agent_id: "kimi-code",
      generation: "1:1", event_kind: "busy", excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(1);
  });
});

describe("peerSync 断线/不兼容清理(v2)", () => {
  it("bye 触发 onPeerDeviceOffline 并清除远程实例", () => {
    initPeerSync();
    const downs: string[] = [];
    onPeerDeviceOffline((d) => downs.push(d));
    emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2 });
    emitPeerFrame("dev-b", {
      type: "agent_event", pane_id: "t1", agent_id: "kimi-code",
      event_kind: "busy", generation: "1:1", access_mode: "control", excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(1);
    emitPeerFrame("dev-b", { type: "bye", reason: "offline" });
    expect(listPeerDevices()[0]!.online).toBe(false);
    expect(listRunningAgents()).toHaveLength(0);
    expect(downs).toEqual(["dev-b"]);
  });

  it("播种即离线的设备同样触发 onPeerDeviceOffline", async () => {
    invokeMock.mockImplementation(async (cmd: string) =>
      cmd === "peer_list"
        ? [{ device_id: "dev-c", device_name: "C", online: false, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }]
        : undefined,
    );
    const downs: string[] = [];
    onPeerDeviceOffline((d) => downs.push(d));
    initPeerSync();
    await vi.waitFor(() => expect(downs).toEqual(["dev-c"]));
  });

  it("incompatible_version 帧标记版本不兼容并清理远程实例与离线回调", () => {
    initPeerSync();
    const downs: string[] = [];
    onPeerDeviceOffline((d) => downs.push(d));
    emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2 });
    emitPeerFrame("dev-b", {
      type: "agent_event", pane_id: "t1", agent_id: "kimi-code",
      event_kind: "busy", generation: "1:1", access_mode: "control", excerpt: "",
    });
    expect(listRunningAgents()).toHaveLength(1);
    emitPeerFrame("dev-b", { type: "incompatible_version", device_name: "B", protocol_v: 1 });
    expect(listPeerDevices()[0]).toMatchObject({ device_id: "dev-b", incompatible_version: true });
    expect(listRunningAgents()).toHaveLength(0);
    expect(downs).toEqual(["dev-b"]);
  });
});

describe("remotePaneId / parseRemotePaneId", () => {
  it("round-trip;与本地 paneId 永不撞", () => {
    const id = remotePaneId("dev-b", "t1");
    expect(id).toBe("remote:dev-b:t1");
    expect(parseRemotePaneId(id)).toEqual({ deviceId: "dev-b", tabId: "t1" });
    expect(parseRemotePaneId("普通-pane-id")).toBeNull();
    expect(parseRemotePaneId("remote:")).toBeNull();
    expect(parseRemotePaneId("remote:dev-b:")).toBeNull();
  });
});

describe("initPeerSync 生命周期", () => {
  it("返回的卸载函数解绑 peer:frame listener", async () => {
    const stop = initPeerSync();
    await vi.waitFor(() => expect(unlistens.length).toBe(1));
    stop();
    await vi.waitFor(() => expect(unlistens[0].mock.calls.length).toBe(1));
  });
});

describe("peerSync v2 同步与修复回归", () => {
  it("agent_event 同步 access_mode，device 改名与 instanceNumber 变更同步到 runningAgents 和 agentTarget", () => {
    initPeerSync();
    const liveEvents: string[] = [];
    const off = onPeerLiveAgentEvent((evt) => liveEvents.push(`${evt.kind}:${evt.tab_id}`));
    emitPeerFrame("dev-b", { type: "hello", device_name: "公司 PC", protocol_v: 2 });
    emitPeerFrame("dev-b", {
      type: "agent_event", pane_id: "t1", agent_id: "kimi-code",
      event_kind: "appeared", generation: "1:1", access_mode: "observe", instance_number: 2, excerpt: "",
    });
    expect(listRunningAgents()[0]).toMatchObject({
      accessMode: "observe",
      instanceId: "kimi-code #2",
      origin: { deviceId: "dev-b", deviceName: "公司 PC" },
    });
    useStore.getState().setAgentTarget({
      tabId: "remote:dev-b:t1",
      agentId: "kimi-code",
      displayName: "Kimi Code",
      label: "kimi-code #2",
      deviceId: "dev-b",
      deviceName: "公司 PC",
      generation: "1:1",
    });

    // hello 改名同步更新 runningAgents 与 store.agentTarget
    emitPeerFrame("dev-b", { type: "hello", device_name: "家里 Mac", protocol_v: 2 });
    expect(listRunningAgents()[0]?.origin?.deviceName).toBe("家里 Mac");
    expect(useStore.getState().agentTarget?.deviceName).toBe("家里 Mac");

    // instanceNumber 变更与 access_mode 升级同步
    emitPeerFrame("dev-b", {
      type: "agent_event", pane_id: "t1", agent_id: "kimi-code",
      event_kind: "idle", generation: "1:1", access_mode: "control", instance_number: 5, excerpt: "ready",
    });
    expect(listRunningAgents()[0]).toMatchObject({
      accessMode: "control",
      instanceId: "kimi-code #5",
    });
    expect(useStore.getState().agentTarget?.label).toBe("kimi-code #5");
    expect(liveEvents).toEqual(["agent_appeared:remote:dev-b:t1", "idle:remote:dev-b:t1"]);
    off();
  });

  it("reload 播种首帧为 idle（非 appeared 且 current 为空）仍写入 native_observation 与 state_projection", async () => {
    const { peerStateProjectionFor, peerNativeObservationFor } = await import("../peerNativeObservationStore");
    const native = { activity: "idle", last_turn_observation: "ended_reported", observation_health: "observed", pending_permission_count: 0, pending_input_count: 0, background_count: 0, background_completeness: "unknown", observed_at_ms: 10 };
    const state = { activity: "idle_candidate", turn: "ended_reported", pending_permission_count: 0, pending_input_count: 0, pending_permission_state: "resolved", pending_input_state: "resolved", pending_conflict: false, background_count: 0, background_completeness: "unknown", background_health: "unknown", channel_screen: "fresh", channel_native_hook: "fresh", activity_source: "native_hook", activity_confidence: "observed", activity_health: "fresh", activity_conflict: false, activity_observed_at_ms: 10 };
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        return [
          { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2 } },
          { from_device_id: "dev-b", frame: { type: "agent_event", pane_id: "t-seed", agent_id: "codex", generation: "9:9", event_kind: "idle", access_mode: "control", excerpt: "done", native_observation: native, state_projection: state } },
        ];
      }
      return undefined;
    });
    initPeerSync();
    await vi.waitFor(() => expect(peerStateProjectionFor("dev-b", "t-seed", "codex", "9:9")).toEqual(state));
    expect(peerNativeObservationFor("dev-b", "t-seed", "codex", "9:9")).toEqual(native);
  });

  it("displayBuffer 溢出重拉严格递减 retriesLeft，耗尽后安全收口绝不用陈旧快照覆写", async () => {
    const finishes: Array<(v: unknown) => void> = [];
    let reads = 0;
    const rev = (n: number) => ({ projection_epoch: "epoch-cap", projection_revision: String(n) });
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        reads += 1;
        return new Promise((r) => finishes.push(r));
      }
      return undefined;
    });
    initPeerSync();
    for (let attempt = 0; attempt < 3; attempt++) {
      await vi.waitFor(() => expect(finishes).toHaveLength(attempt + 1));
      for (let i = 1; i <= 4097; i++) {
        emitPeerFrame("dev-b", {
          type: "agent_event",
          pane_id: "t1",
          agent_id: "kimi-code",
          event_kind: "busy",
          generation: "2:2",
          access_mode: "control",
          excerpt: `x${i}`,
          stream_id: "s-1",
          stream_seq: String(attempt * 5000 + i),
          ...rev(attempt * 5000 + i),
        });
      }
      // 传入陈旧快照（含旧实例 t-stale），耗尽后绝不能应用该陈旧快照
      finishes[attempt]([
        { from_device_id: "", frame: { type: "projection_watermark", ...rev(0) } },
        { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2, stream_id: "s-1", stream_seq: "1" } },
        { from_device_id: "dev-b", frame: { type: "agent_event", pane_id: "t-stale", agent_id: "kimi-code", event_kind: "busy", generation: "1:1", access_mode: "control", excerpt: "stale", stream_id: "s-1", stream_seq: "1" } },
      ]);
      await new Promise<void>((r) => setTimeout(r, 0));
    }
    expect(reads).toBe(3); // retriesLeft = 2 → 初次 + 2 次重拉共 3 次即收口
    expect(listRunningAgents().find((a) => a.paneId === "remote:dev-b:t-stale")).toBeUndefined();
  });

  it("PR #223 #12: 连续溢出耗尽立即重试后调度指数退避重拉，收敛权威快照后重置计数", async () => {
    vi.useFakeTimers();
    try {
      const finishes: Array<(v: unknown) => void> = [];
      let reads = 0;
      let overflowNext = true;
      const rev = (n: number) => ({ projection_epoch: "epoch-backoff", projection_revision: String(n) });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "peer_list") {
          return [{ device_id: "dev-b", device_name: "B", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
        }
        if (cmd === "peer_agent_snapshot") {
          reads += 1;
          if (overflowNext) {
            return new Promise((r) => finishes.push(r));
          }
          return [
            { from_device_id: "", frame: { type: "projection_watermark", ...rev(20_000) } },
            { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2, stream_id: "s-auth", stream_seq: "10" } },
            { from_device_id: "dev-b", frame: { type: "agent_event", pane_id: "t-auth", agent_id: "kimi-code", event_kind: "waiting", generation: "9:9", access_mode: "control", excerpt: "权威确认", options: [{ key: "1", label: "允许" }], waiting_token: "tk-auth", stream_id: "s-auth", stream_seq: "10" } },
          ];
        }
        return undefined;
      });

      const stop = initPeerSync();
      // 前 3 次立即尝试均遭遇 displayBuffer 溢出
      for (let attempt = 0; attempt < 3; attempt++) {
        await vi.waitFor(() => expect(finishes).toHaveLength(attempt + 1));
        for (let i = 1; i <= 4097; i++) {
          emitPeerFrame("dev-b", {
            type: "agent_event",
            pane_id: "t1",
            agent_id: "kimi-code",
            event_kind: "busy",
            generation: "2:2",
            access_mode: "control",
            excerpt: `burst-${attempt}-${i}`,
            stream_id: "s-1",
            stream_seq: String(attempt * 5000 + i),
            ...rev(attempt * 5000 + i),
          });
        }
        finishes[attempt]([
          { from_device_id: "", frame: { type: "projection_watermark", ...rev(0) } },
          { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2, stream_id: "s-1", stream_seq: "1" } },
          { from_device_id: "dev-b", frame: { type: "agent_event", pane_id: "t-stale", agent_id: "kimi-code", event_kind: "busy", generation: "1:1", access_mode: "control", excerpt: "stale", stream_id: "s-1", stream_seq: "1" } },
        ]);
        await vi.advanceTimersByTimeAsync(0);
      }
      expect(reads).toBe(3);
      expect(listRunningAgents()).toEqual([]);

      // 停止溢出，推进首个指数退避间隔(1000ms)→ 自动重拉并收敛到权威快照
      overflowNext = false;
      await vi.advanceTimersByTimeAsync(999);
      expect(reads).toBe(3);
      await vi.advanceTimersByTimeAsync(1);
      await vi.waitFor(() => expect(reads).toBe(4));
      await vi.waitFor(() =>
        expect(listRunningAgents().find((a) => a.paneId === "remote:dev-b:t-auth")?.generation).toBe("9:9"),
      );
      expect(latestPendingNotice()?.notice.excerpt).toBe("权威确认");

      // 收敛成功后重置退避计数：若再次触发 epoch 变更且前 3 次再次溢出，仍从 1000ms 退避重拉
      overflowNext = true;
      const round2Base = finishes.length;
      emitPeerFrame("dev-b", {
        type: "hello",
        device_name: "B",
        protocol_v: 2,
        stream_id: "s-auth",
        stream_seq: "11",
        projection_epoch: "epoch-backoff-2",
        projection_revision: "1",
      });
      for (let attempt = 0; attempt < 3; attempt++) {
        await vi.waitFor(() => expect(finishes).toHaveLength(round2Base + attempt + 1));
        for (let i = 1; i <= 4097; i++) {
          emitPeerFrame("dev-b", {
            type: "agent_event",
            pane_id: "t1",
            agent_id: "kimi-code",
            event_kind: "busy",
            generation: "2:2",
            access_mode: "control",
            excerpt: `burst2-${attempt}-${i}`,
            stream_id: "s-auth",
            stream_seq: String(20 + attempt * 5000 + i),
            projection_epoch: "epoch-backoff-2",
            projection_revision: String(attempt * 5000 + i),
          });
        }
        finishes[round2Base + attempt]([]);
        await vi.advanceTimersByTimeAsync(0);
      }
      expect(reads).toBe(7);
      overflowNext = false;
      await vi.advanceTimersByTimeAsync(1000);
      await vi.waitFor(() => expect(reads).toBe(8));
      stop();
    } finally {
      vi.useRealTimers();
    }
  });

  it("PR #223 #12: 持续溢出时退避封顶且达上限后停止，不无限空转；stop() 清理待决定时器", async () => {
    vi.useFakeTimers();
    try {
      const finishes: Array<(v: unknown) => void> = [];
      let reads = 0;
      const rev = (n: number) => ({ projection_epoch: "epoch-cap2", projection_revision: String(n) });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "peer_list") {
          return [{ device_id: "dev-b", device_name: "B", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
        }
        if (cmd === "peer_agent_snapshot") {
          reads += 1;
          return new Promise((r) => finishes.push(r));
        }
        return undefined;
      });

      const stop = initPeerSync();
      const burstAndReject = async (roundIdx: number) => {
        for (let attempt = 0; attempt < 3; attempt++) {
          const idx = roundIdx * 3 + attempt;
          await vi.waitFor(() => expect(finishes).toHaveLength(idx + 1));
          for (let i = 1; i <= 4097; i++) {
            emitPeerFrame("dev-b", {
              type: "agent_event",
              pane_id: "t1",
              agent_id: "kimi-code",
              event_kind: "busy",
              generation: "2:2",
              access_mode: "control",
              excerpt: `x-${idx}-${i}`,
              stream_id: "s-1",
              stream_seq: String(idx * 5000 + i),
              ...rev(idx * 5000 + i),
            });
          }
          finishes[idx]([]);
          await vi.advanceTimersByTimeAsync(0);
        }
      };

      // 初次 + 8 轮受控退避（1s, 2s, 4s, 8s, 16s, 30s, 30s, 30s）
      await burstAndReject(0);
      const expectedDelays = [1000, 2000, 4000, 8000, 16_000, 30_000, 30_000, 30_000];
      for (let r = 0; r < expectedDelays.length; r++) {
        await vi.advanceTimersByTimeAsync(expectedDelays[r]! - 1);
        expect(reads).toBe((r + 1) * 3);
        await vi.advanceTimersByTimeAsync(1);
        await burstAndReject(r + 1);
      }
      expect(reads).toBe(27);
      // 达到上限后即使长时间推进也不会无限旋转
      await vi.advanceTimersByTimeAsync(10 * 60_000);
      expect(reads).toBe(27);
      stop();

      // unmount / stop() 必须清理尚在等待的退避定时器
      __resetPeerSyncForTests();
      finishes.length = 0;
      reads = 0;
      const stop2 = initPeerSync();
      await burstAndReject(0);
      expect(reads).toBe(3);
      stop2();
      await vi.advanceTimersByTimeAsync(60_000);
      expect(reads).toBe(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("PR #223 #12: 退避耗尽后由新 epoch、post-exhaustion hello 或未播种有效 agent_event 重置计数并收敛，畸形帧不误触发", async () => {
    vi.useFakeTimers();
    try {
      const finishes: Array<(v: unknown) => void> = [];
      let reads = 0;
      let overflowNext = true;
      let snapshotFactory = (): unknown => [];
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "peer_list") {
          return [{ device_id: "dev-b", device_name: "B", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
        }
        if (cmd === "peer_agent_snapshot") {
          reads += 1;
          if (overflowNext) {
            return new Promise((r) => finishes.push(r));
          }
          return snapshotFactory();
        }
        return undefined;
      });

      const burstRounds = async (
        baseRead: number,
        epoch: string,
        rounds: number,
      ) => {
        const expectedDelays = [1000, 2000, 4000, 8000, 16_000, 30_000, 30_000, 30_000];
        const burst3 = async (roundIdx: number) => {
          for (let attempt = 0; attempt < 3; attempt++) {
            const idx = baseRead + roundIdx * 3 + attempt;
            await vi.waitFor(() => expect(finishes).toHaveLength(idx + 1));
            for (let i = 1; i <= 4097; i++) {
              emitPeerFrame("dev-b", {
                type: "agent_event",
                pane_id: "t1",
                agent_id: "kimi-code",
                event_kind: "busy",
                generation: "2:2",
                access_mode: "control",
                excerpt: `exh-${idx}-${i}`,
                stream_id: "s-1",
                stream_seq: String(idx * 5000 + i),
                projection_epoch: epoch,
                projection_revision: String(idx * 5000 + i),
              });
            }
            finishes[idx]([]);
            await vi.advanceTimersByTimeAsync(0);
          }
        };
        await burst3(0);
        for (let r = 0; r < rounds; r++) {
          await vi.advanceTimersByTimeAsync(expectedDelays[r]!);
          await burst3(r + 1);
        }
      };

      // 场景 A：启动耗尽 8 轮退避（reads=27）后，畸形/非流 live agent_event 不触发快照；
      // 随后有效未播种 live agent_event（携带高于快照水位的 revision）不污染时钟且触发重拉并收敛。
      const stop = initPeerSync();
      await burstRounds(0, "epoch-exh-1", 8);
      expect(reads).toBe(27);

      // 畸形 stream_id / 缺 generation 的未播种事件不得误触发快照
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t1",
        agent_id: "kimi-code",
        event_kind: "waiting",
        generation: "2:2",
        access_mode: "control",
        stream_id: "bad stream!",
        stream_seq: "2",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t1",
        agent_id: "kimi-code",
        event_kind: "waiting",
        generation: "",
        access_mode: "control",
        stream_id: "s-live",
        stream_seq: "2",
      });
      expect(reads).toBe(27);

      overflowNext = false;
      snapshotFactory = () => [
        { from_device_id: "", frame: { type: "projection_watermark", projection_epoch: "epoch-live", projection_revision: "8" } },
        { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2, stream_id: "s-live", stream_seq: "2" } },
        { from_device_id: "dev-b", frame: { type: "agent_event", pane_id: "t-auth", agent_id: "kimi-code", event_kind: "waiting", generation: "3:1", access_mode: "control", excerpt: "未播种恢复", options: [{ key: "1", label: "允许" }], waiting_token: "tk-live", stream_id: "s-live", stream_seq: "2" } },
      ];
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t-live",
        agent_id: "kimi-code",
        event_kind: "busy",
        generation: "3:1",
        access_mode: "control",
        excerpt: "触发恢复",
        stream_id: "s-live",
        stream_seq: "3",
        projection_epoch: "epoch-live",
        projection_revision: "10",
      });
      await vi.waitFor(() => expect(reads).toBe(28));
      await vi.waitFor(() =>
        expect(listRunningAgents().find((a) => a.paneId === "remote:dev-b:t-auth")?.generation).toBe("3:1"),
      );

      // 场景 B：epoch 变更再次触发重拉并耗尽 8 轮退避，之后新的 projection_epoch 重置退避计数（从 1000ms 重试）并收敛
      overflowNext = true;
      const baseB = finishes.length;
      emitPeerFrame("dev-b", {
        type: "hello",
        device_name: "B",
        protocol_v: 2,
        stream_id: "s-live",
        stream_seq: "4",
        projection_epoch: "epoch-b1",
        projection_revision: "1",
      });
      await burstRounds(baseB, "epoch-b1", 8);
      expect(reads).toBe(55);

      const baseB2 = finishes.length;
      emitPeerFrame("dev-b", {
        type: "hello",
        device_name: "B",
        protocol_v: 2,
        stream_id: "s-b2",
        stream_seq: "1",
        projection_epoch: "epoch-b2",
        projection_revision: "1",
      });
      // 先溢出 1 轮（3 次），验证计数确已归零并调度 1000ms 退避，再放行权威快照
      for (let attempt = 0; attempt < 3; attempt++) {
        const idx = baseB2 + attempt;
        await vi.waitFor(() => expect(finishes).toHaveLength(idx + 1));
        for (let i = 1; i <= 4097; i++) {
          emitPeerFrame("dev-b", {
            type: "agent_event",
            pane_id: "t1",
            agent_id: "kimi-code",
            event_kind: "busy",
            generation: "4:1",
            access_mode: "control",
            stream_id: "s-b2",
            stream_seq: String(i + 1),
            projection_epoch: "epoch-b2",
            projection_revision: String(i + 1),
          });
        }
        finishes[idx]([]);
        await vi.advanceTimersByTimeAsync(0);
      }
      expect(reads).toBe(58);
      overflowNext = false;
      snapshotFactory = () => [
        { from_device_id: "", frame: { type: "projection_watermark", projection_epoch: "epoch-b2", projection_revision: "20" } },
        { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2, stream_id: "s-b2", stream_seq: "20" } },
        { from_device_id: "dev-b", frame: { type: "agent_event", pane_id: "t-b2", agent_id: "kimi-code", event_kind: "idle", generation: "4:2", access_mode: "control", stream_id: "s-b2", stream_seq: "20" } },
      ];
      await vi.advanceTimersByTimeAsync(1000);
      await vi.waitFor(() => expect(reads).toBe(59));
      await vi.waitFor(() =>
        expect(listRunningAgents().find((a) => a.paneId === "remote:dev-b:t-b2")?.generation).toBe("4:2"),
      );
      stop();

      // 场景 C：全新实例耗尽 8 轮退避后，同 epoch / 无水印 post-exhaustion hello 立即复位退避并收敛
      __resetPeerSyncForTests();
      finishes.length = 0;
      reads = 0;
      overflowNext = true;
      const stop2 = initPeerSync();
      await burstRounds(0, "epoch-c", 8);
      expect(reads).toBe(27);

      overflowNext = false;
      snapshotFactory = () => [
        { from_device_id: "", frame: { type: "projection_watermark", projection_epoch: "epoch-c", projection_revision: "50" } },
        { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2, stream_id: "s-hello", stream_seq: "50" } },
        { from_device_id: "dev-b", frame: { type: "agent_event", pane_id: "t-hello", agent_id: "kimi-code", event_kind: "idle", generation: "5:1", access_mode: "control", stream_id: "s-hello", stream_seq: "50" } },
      ];
      emitPeerFrame("dev-b", {
        type: "hello",
        device_name: "B",
        protocol_v: 2,
        stream_id: "s-hello",
        stream_seq: "1",
      });
      await vi.waitFor(() => expect(reads).toBe(28));
      await vi.waitFor(() =>
        expect(listRunningAgents().find((a) => a.paneId === "remote:dev-b:t-hello")?.generation).toBe("5:1"),
      );
      stop2();
    } finally {
      vi.useRealTimers();
    }
  });

  it("projection_epoch 变更触发受控重拉自愈", async () => {
    let reads = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [{ device_id: "dev-b", device_name: "B", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 }];
      if (cmd === "peer_agent_snapshot") {
        reads += 1;
        const epoch = reads === 1 ? "ep-1" : "ep-2";
        return [
          { from_device_id: "", frame: { type: "projection_watermark", projection_epoch: epoch, projection_revision: "1" } },
          { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2, stream_id: `s-${reads}`, stream_seq: "1" } },
          { from_device_id: "dev-b", frame: { type: "agent_event", pane_id: "t1", agent_id: "kimi-code", event_kind: "idle", generation: `${reads}:1`, access_mode: "control", excerpt: `ep-${reads}`, stream_id: `s-${reads}`, stream_seq: "1" } },
        ];
      }
      return undefined;
    });
    initPeerSync();
    await vi.waitFor(() => expect(listRunningAgents()[0]?.generation).toBe("1:1"));
    emitPeerFrame("dev-b", {
      type: "hello",
      device_name: "B",
      protocol_v: 2,
      stream_id: "s-2",
      stream_seq: "2",
      projection_epoch: "ep-2",
      projection_revision: "2",
    });
    await vi.waitFor(() => expect(reads).toBe(2));
    await vi.waitFor(() => expect(listRunningAgents()[0]?.generation).toBe("2:1"));
  });
});

describe("peer 统一投影最小摘要", () => {
  it("screen-only projection reaches the store without native facts; stale generation cannot overwrite", async () => {
    const { peerStateProjectionFor, peerNativeObservationFor } = await import("../peerNativeObservationStore");
    initPeerSync();
    const state = {activity:"running",turn:"running",pending_permission_count:1,pending_input_count:0,pending_permission_state:"reported_pending",pending_input_state:"unknown",pending_conflict:false,background_count:0,background_completeness:"unknown",background_health:"unknown",channel_screen:"fresh",channel_native_hook:"unknown",activity_source:"screen",activity_confidence:"observed",activity_health:"fresh",activity_conflict:false,activity_observed_at_ms:10};
    emitPeerFrame("device-sp", {type:"hello",protocol_v:2,device_name:"SP"});
    emitPeerFrame("device-sp", {type:"agent_event",access_mode:"control",pane_id:"pane-sp",agent_id:"codex",generation:"1:100",event_kind:"appeared",excerpt:""});
    emitPeerFrame("device-sp", {type:"agent_event",access_mode:"control",pane_id:"pane-sp",agent_id:"codex",generation:"1:100",event_kind:"status_update",excerpt:"",state_projection_schema:1,state_projection:state});
    expect(peerStateProjectionFor("device-sp","pane-sp","codex","1:100")).toEqual(state);
    expect(peerNativeObservationFor("device-sp","pane-sp","codex","1:100")).toBeUndefined();
    // 旧代际帧不得覆盖同实例的新 schema 摘要。
    emitPeerFrame("device-sp", {type:"agent_event",access_mode:"control",pane_id:"pane-sp",agent_id:"codex",generation:"1:99",event_kind:"status_update",excerpt:"",state_projection_schema:1,state_projection:{...state,activity:"idle_candidate",activity_health:"stale"}});
    expect(peerStateProjectionFor("device-sp","pane-sp","codex","1:100")).toEqual(state);
    // runtime / 身份等未知字段被窄化丢弃。
    emitPeerFrame("device-sp", {type:"agent_event",access_mode:"control",pane_id:"pane-sp",agent_id:"codex",generation:"1:100",event_kind:"status_update",excerpt:"",state_projection_schema:1,state_projection:{...state,runtime:{model:"secret"},writer_epoch:"x"}});
    expect(peerStateProjectionFor("device-sp","pane-sp","codex","1:100")).toEqual(state);
    emitPeerFrame("device-sp", {type:"bye"});
    expect(peerStateProjectionFor("device-sp","pane-sp","codex","1:100")).toBeUndefined();
  });
});

describe("peer 原生观测只读摘要", () => {
  it("保持 watcher 状态、隔离代际，并在断线时清除", async () => {
    const { peerNativeObservationFor } = await import("../peerNativeObservationStore");
    initPeerSync();
    const native = {activity:"idle",last_turn_observation:"interrupted_reported",observation_health:"observed",pending_permission_count:0,pending_input_count:0,background_count:0,background_completeness:"unknown",observed_at_ms:10};
    emitPeerFrame("device-native", {type:"hello",protocol_v:2,device_name:"Native"});
    emitPeerFrame("device-native", {type:"agent_event",access_mode:"control",pane_id:"pane-native",agent_id:"codex",generation:"1:100",event_kind:"appeared",excerpt:""});
    emitPeerFrame("device-native", {type:"agent_event",access_mode:"control",pane_id:"pane-native",agent_id:"codex",generation:"1:100",event_kind:"busy",excerpt:"working"});
    emitPeerFrame("device-native", {type:"agent_event",access_mode:"control",pane_id:"pane-native",agent_id:"codex",generation:"1:100",event_kind:"status_update",excerpt:"",native_observation_schema:1,native_observation:native});
    expect(peerNativeObservationFor("device-native","pane-native","codex","1:100")).toEqual(native);
    expect(listRunningAgents().find(a=>a.paneId===remotePaneId("device-native","pane-native"))?.state).toBe("running");
    emitPeerFrame("device-native", {type:"agent_event",access_mode:"control",pane_id:"pane-native",agent_id:"codex",generation:"1:99",event_kind:"status_update",excerpt:"",native_observation_schema:1,native_observation:{...native,activity:"waiting_input"}});
    expect(peerNativeObservationFor("device-native","pane-native","codex","1:100")).toEqual(native);
    emitPeerFrame("device-native", {type:"bye"});
    expect(peerNativeObservationFor("device-native","pane-native","codex","1:100")).toBeUndefined();
  });
});

describe("PR #223 Round-4 #14-TS & #8: displayBuffer 失败排空、溢出保底、incompatible_version 时钟与播种退出钩子", () => {
  it("#14a: 快照短暂失败与持久耗尽全部 8 轮退避期间到达的 status_update / agent_exited / bye 均完整排空，不丢帧且仍受退避上限约束", async () => {
    vi.useFakeTimers();
    try {
      const rev = (n: number) => ({
        projection_epoch: "ep-fail-drain",
        projection_revision: String(n),
      });
      let snapshotCalls = 0;
      let failMode = false;
      let devBOnline = true;
      const pendingSnapshots: Array<{ resolve: (v: unknown) => void; reject: (e: unknown) => void }> = [];

      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "peer_list") {
          return [
            {
              device_id: "dev-b",
              device_name: "B",
              online: devBOnline,
              protocol_v: 2,
              incompatible_version: false,
              last_seen_ms: 1,
            },
          ];
        }
        if (cmd === "peer_agent_snapshot") {
          snapshotCalls += 1;
          if (!failMode && snapshotCalls === 1) {
            return [
              { from_device_id: "", frame: { type: "projection_watermark", ...rev(10) } },
              {
                from_device_id: "dev-b",
                frame: {
                  type: "hello",
                  device_name: "B",
                  protocol_v: 2,
                  stream_id: "s-1",
                  stream_seq: "10",
                },
              },
              {
                from_device_id: "dev-b",
                frame: {
                  type: "agent_event",
                  pane_id: "t1",
                  agent_id: "kimi-code",
                  generation: "1:1",
                  event_kind: "busy",
                  access_mode: "control",
                  stream_id: "s-1",
                  stream_seq: "10",
                },
              },
              {
                from_device_id: "dev-b",
                frame: {
                  type: "agent_event",
                  pane_id: "t2",
                  agent_id: "codex",
                  generation: "1:2",
                  event_kind: "busy",
                  access_mode: "control",
                  stream_id: "s-1",
                  stream_seq: "10",
                },
              },
            ];
          }
          return new Promise((resolve, reject) => {
            pendingSnapshots.push({ resolve, reject });
          });
        }
        return undefined;
      });

      const stop = initPeerSync();
      await vi.waitFor(() => expect(listRunningAgents()).toHaveLength(2));

      // 开启持久快照失败，通过新 epoch 触发重拉进入 bufferingDisplay，同时到达同 epoch 的 status_update / agent_exited / bye
      failMode = true;
      emitPeerFrame("dev-b", {
        type: "hello",
        device_name: "B",
        protocol_v: 2,
        stream_id: "s-1",
        stream_seq: "11",
        projection_epoch: "ep-new-trigger",
        projection_revision: "1",
      });
      await vi.waitFor(() => expect(pendingSnapshots).toHaveLength(1));

      // 缓冲窗口内依次到达：t1 status_update、t1 agent_exited（同旧 epoch 但 revision 递增）
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t2",
        agent_id: "codex",
        generation: "1:2",
        event_kind: "status_update",
        access_mode: "control",
        status: { model: "gpt-5", context_pct: 55 },
        stream_id: "s-1",
        stream_seq: "11",
        ...rev(11),
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "1:1",
        event_kind: "agent_exited",
        access_mode: "control",
        stream_id: "s-1",
        stream_seq: "12",
        ...rev(12),
      });

      // 快照失败(retry_needed)：排空 displayBuffer 必须立即应用 status_update 与 agent_exited
      pendingSnapshots[0]!.reject(new Error("snapshot unavailable"));
      await vi.advanceTimersByTimeAsync(0);

      expect(listRunningAgents().find((a) => a.paneId === remotePaneId("dev-b", "t1"))).toBeUndefined();
      expect(listRunningAgents().find((a) => a.paneId === remotePaneId("dev-b", "t2"))?.status).toEqual({
        model: "gpt-5",
        context_pct: 55,
      });

      // 持续失败耗尽全部 8 轮退避：在第 1 轮退避窗口内缓冲 bye，也必须在失败后立即生效
      const expectedDelays = [1000, 2000, 4000, 8000, 16_000, 30_000, 30_000, 30_000];
      for (let r = 0; r < expectedDelays.length; r++) {
        await vi.advanceTimersByTimeAsync(expectedDelays[r]!);
        await vi.waitFor(() => expect(pendingSnapshots).toHaveLength(r + 2));
        if (r === 0) {
          devBOnline = false;
          emitPeerFrame("dev-b", {
            type: "bye",
            stream_id: "s-1",
            stream_seq: "13",
            ...rev(13),
          });
        }
        pendingSnapshots[r + 1]!.reject(new Error("still unavailable"));
        await vi.advanceTimersByTimeAsync(0);
      }

      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(false);
      expect(listRunningAgents()).toHaveLength(0);
      expect(snapshotCalls).toBe(10); // 1 初始成功 + 1 触发失败 + 8 退避失败
      await vi.advanceTimersByTimeAsync(10 * 60_000);
      expect(snapshotCalls).toBe(10);
      stop();
    } finally {
      vi.useRealTimers();
    }
  });

  it("#14b: incompatible_version 推进 projectionClock 拒绝陈旧快照，且快照 hello(incompatible_version=true) 在旧 stream 存在时仍清除实例并标不兼容", async () => {
    const rev = (n: number) => ({
      projection_epoch: "ep-inc",
      projection_revision: String(n),
    });
    let peerListIncompatible = false;
    let snapshotResp: unknown[] = [
      { from_device_id: "", frame: { type: "projection_watermark", ...rev(5) } },
      {
        from_device_id: "dev-b",
        frame: {
          type: "hello",
          device_name: "B",
          protocol_v: 2,
          stream_id: "s-v2",
          stream_seq: "5",
        },
      },
      {
        from_device_id: "dev-b",
        frame: {
          type: "agent_event",
          pane_id: "t1",
          agent_id: "kimi-code",
          generation: "1:1",
          event_kind: "idle",
          access_mode: "control",
          stream_id: "s-v2",
          stream_seq: "5",
        },
      },
    ];
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") {
        return [
          {
            device_id: "dev-b",
            device_name: "B",
            online: true,
            protocol_v: peerListIncompatible ? 1 : 2,
            incompatible_version: peerListIncompatible,
            last_seen_ms: 1,
          },
        ];
      }
      if (cmd === "peer_agent_snapshot") return snapshotResp;
      return undefined;
    });

    const stop1 = initPeerSync();
    await vi.waitFor(() => expect(listRunningAgents()).toHaveLength(1));

    // 1. 收到带 projection_epoch/projection_revision 且无 stream_id/stream_seq 的 incompatible_version
    peerListIncompatible = true;
    emitPeerFrame("dev-b", {
      type: "incompatible_version",
      protocol_v: 1,
      device_name: "B",
      ...rev(6),
    });
    expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.incompatible_version).toBe(true);
    expect(listRunningAgents()).toHaveLength(0);

    // 2. 陈旧快照（watermark rev=5 < committed rev=6）被拒绝，不得复活兼容态或旧实例
    const stop2 = initPeerSync();
    await new Promise((r) => setTimeout(r, 10));
    expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.incompatible_version).toBe(true);
    expect(listRunningAgents()).toHaveLength(0);

    // 3. 重新建起 v2 stream 后，新权威快照（rev=9）返回无 stream_id/stream_seq 的 hello(incompatible_version: true)
    peerListIncompatible = false;
    snapshotResp = [
      { from_device_id: "", frame: { type: "projection_watermark", ...rev(8) } },
      {
        from_device_id: "dev-b",
        frame: {
          type: "hello",
          device_name: "B",
          protocol_v: 2,
          stream_id: "s-v2-next",
          stream_seq: "8",
        },
      },
      {
        from_device_id: "dev-b",
        frame: {
          type: "agent_event",
          pane_id: "t1",
          agent_id: "kimi-code",
          generation: "2:1",
          event_kind: "idle",
          access_mode: "control",
          stream_id: "s-v2-next",
          stream_seq: "8",
        },
      },
    ];
    const stop3 = initPeerSync();
    await vi.waitFor(() => expect(listRunningAgents()).toHaveLength(1));
    expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.incompatible_version).toBe(false);

    snapshotResp = [
      { from_device_id: "", frame: { type: "projection_watermark", ...rev(9) } },
      {
        from_device_id: "dev-b",
        frame: {
          type: "hello",
          device_name: "B",
          protocol_v: 1,
          incompatible_version: true,
        },
      },
    ];
    const stop4 = initPeerSync();
    await vi.waitFor(() =>
      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.incompatible_version).toBe(true),
    );
    expect(listRunningAgents()).toHaveLength(0);
    stop1();
    stop2();
    stop3();
    stop4();
  });

  it("#14c: displayBuffer 溢出压实时保留关键生命周期帧(bye / agent_exited)，不丢弃终止信号", async () => {
    const rev = (n: number) => ({
      projection_epoch: "ep-ovf",
      projection_revision: String(n),
    });
    const finishes: Array<(v: unknown) => void> = [];
    let calls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") {
        return [
          {
            device_id: "dev-b",
            device_name: "B",
            online: true,
            protocol_v: 2,
            incompatible_version: false,
            last_seen_ms: 1,
          },
          {
            device_id: "dev-c",
            device_name: "C",
            online: true,
            protocol_v: 2,
            incompatible_version: false,
            last_seen_ms: 1,
          },
        ];
      }
      if (cmd === "peer_agent_snapshot") {
        calls += 1;
        if (calls === 1) {
          return [
            { from_device_id: "", frame: { type: "projection_watermark", ...rev(1) } },
            {
              from_device_id: "dev-b",
              frame: { type: "hello", device_name: "B", protocol_v: 2, stream_id: "sb", stream_seq: "1" },
            },
            {
              from_device_id: "dev-b",
              frame: {
                type: "agent_event",
                pane_id: "t1",
                agent_id: "kimi-code",
                generation: "1:1",
                event_kind: "busy",
                access_mode: "control",
                stream_id: "sb",
                stream_seq: "1",
              },
            },
            {
              from_device_id: "dev-c",
              frame: { type: "hello", device_name: "C", protocol_v: 2, stream_id: "sc", stream_seq: "1" },
            },
            {
              from_device_id: "dev-c",
              frame: {
                type: "agent_event",
                pane_id: "tc1",
                agent_id: "codex",
                generation: "1:1",
                event_kind: "busy",
                access_mode: "control",
                stream_id: "sc",
                stream_seq: "1",
              },
            },
          ];
        }
        return new Promise((resolve) => finishes.push(resolve));
      }
      return undefined;
    });

    const stop1 = initPeerSync();
    await vi.waitFor(() => expect(listRunningAgents()).toHaveLength(2));

    // 开启第二轮播种缓冲窗口，先塞入 dev-b agent_exited 与 dev-c bye，再灌 4097 条非终止 busy 遥测触发溢出压实
    const stop2 = initPeerSync();
    await vi.waitFor(() => expect(finishes).toHaveLength(1));

    for (let attempt = 0; attempt < 3; attempt++) {
      await vi.waitFor(() => expect(finishes).toHaveLength(attempt + 1));
      if (attempt === 0) {
        emitPeerFrame("dev-b", {
          type: "agent_event",
          pane_id: "t1",
          agent_id: "kimi-code",
          generation: "1:1",
          event_kind: "agent_exited",
          access_mode: "control",
          stream_id: "sb",
          stream_seq: "2",
          ...rev(2),
        });
        emitPeerFrame("dev-c", {
          type: "bye",
          stream_id: "sc",
          stream_seq: "2",
          ...rev(3),
        });
      }
      for (let i = 0; i < 4097; i++) {
        emitPeerFrame("dev-b", {
          type: "agent_event",
          pane_id: "t-noisy",
          agent_id: "kimi-code",
          generation: "9:9",
          event_kind: "busy",
          access_mode: "control",
          excerpt: `spam-${attempt}-${i}`,
          stream_id: "sb",
          stream_seq: String(10 + attempt * 5000 + i),
          ...rev(10 + attempt * 5000 + i),
        });
      }
      finishes[attempt]!([]);
      await new Promise((r) => setTimeout(r, 0));
    }

    // 连续 3 次溢出耗尽进入 retry_needed → 压实保留的 agent_exited 与 bye 仍被排空生效
    expect(finishes).toHaveLength(3);
    expect(listRunningAgents().find((a) => a.paneId === remotePaneId("dev-b", "t1"))).toBeUndefined();
    expect(listRunningAgents().find((a) => a.paneId === remotePaneId("dev-c", "tc1"))).toBeUndefined();
    expect(listPeerDevices().find((d) => d.device_id === "dev-c")?.online).toBe(false);
    stop1();
    stop2();
  });

  it("#8: 播种期换代与消失（真实 stream_id 换流）只触发 onPeerRemotePaneExit，不误触发 onPeerLiveAgentEvent", async () => {
    const liveEvents: unknown[] = [];
    const exitedPanes: string[] = [];
    const unsubLive = onPeerLiveAgentEvent((e) => liveEvents.push(e));
    const unsubExit = onPeerRemotePaneExit((p) => exitedPanes.push(p));
    let returnRotatedSnapshot = false;
    try {
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "peer_list") {
          return [
            {
              device_id: "dev-b",
              device_name: "B",
              online: true,
              protocol_v: 2,
              incompatible_version: false,
              last_seen_ms: 1,
            },
          ];
        }
        if (cmd === "peer_agent_snapshot") {
          if (!returnRotatedSnapshot) return undefined;
          return [
            {
              from_device_id: "dev-b",
              frame: {
                type: "hello",
                device_name: "B",
                protocol_v: 2,
                stream_id: "s-seed-2",
                stream_seq: "10",
                retired_stream_ids: ["s-seed-1"],
              },
            },
            {
              from_device_id: "dev-b",
              frame: {
                type: "agent_event",
                pane_id: "t1",
                agent_id: "kimi-code",
                generation: "2:1",
                event_kind: "idle",
                access_mode: "control",
                stream_id: "s-seed-2",
                stream_seq: "10",
              },
            },
          ];
        }
        return undefined;
      });

      const stop1 = initPeerSync();
      emitPeerFrame("dev-b", {
        type: "hello",
        protocol_v: 2,
        device_name: "B",
        stream_id: "s-seed-1",
        stream_seq: "1",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t1",
        agent_id: "kimi-code",
        generation: "1:1",
        event_kind: "busy",
        access_mode: "control",
        stream_id: "s-seed-1",
        stream_seq: "2",
      });
      emitPeerFrame("dev-b", {
        type: "agent_event",
        pane_id: "t2",
        agent_id: "codex",
        generation: "1:1",
        event_kind: "busy",
        access_mode: "control",
        stream_id: "s-seed-1",
        stream_seq: "3",
      });
      await vi.waitFor(() => expect(listRunningAgents()).toHaveLength(2));
      liveEvents.length = 0;
      exitedPanes.length = 0;

      returnRotatedSnapshot = true;
      const stop2 = initPeerSync();
      await vi.waitFor(() =>
        expect(exitedPanes).toEqual(
          expect.arrayContaining([
            remotePaneId("dev-b", "t1"),
            remotePaneId("dev-b", "t2"),
          ]),
        ),
      );
      expect(liveEvents).toHaveLength(0);
      expect(listRunningAgents().map((a) => `${a.paneId}@${a.generation}`)).toEqual([
        `${remotePaneId("dev-b", "t1")}@2:1`,
      ]);
      stop1();
      stop2();
    } finally {
      unsubLive();
      unsubExit();
    }
  });

  it("P1-FE-2 (#14-TS): 权威快照携带无 stream_id/stream_seq 的 bye（含更新 projection_watermark）将在线设备翻离线并清除幽灵实例", async () => {
    const exitedPanes: string[] = [];
    const unsubExit = onPeerRemotePaneExit((p) => exitedPanes.push(p));
    let phase: "online" | "offline_snap" = "online";
    try {
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "peer_list") {
          return [
            {
              device_id: "dev-b",
              device_name: "B",
              online: phase === "online",
              protocol_v: 2,
              incompatible_version: false,
              last_seen_ms: 1,
            },
          ];
        }
        if (cmd === "peer_agent_snapshot") {
          if (phase === "online") {
            return [
              {
                from_device_id: "",
                frame: {
                  type: "projection_watermark",
                  projection_epoch: "ep-bye-snap",
                  projection_revision: "5",
                },
              },
              {
                from_device_id: "dev-b",
                frame: {
                  type: "hello",
                  device_name: "B",
                  protocol_v: 2,
                  stream_id: "s-1",
                  stream_seq: "5",
                },
              },
              {
                from_device_id: "dev-b",
                frame: {
                  type: "agent_event",
                  pane_id: "t1",
                  agent_id: "kimi-code",
                  generation: "1:1",
                  event_kind: "busy",
                  access_mode: "control",
                  stream_id: "s-1",
                  stream_seq: "5",
                },
              },
            ];
          }
          // 模拟 Rust snapshot_entries 发出的无 stream_id/stream_seq 权威 bye
          return [
            {
              from_device_id: "",
              frame: {
                type: "projection_watermark",
                projection_epoch: "ep-bye-snap",
                projection_revision: "10",
              },
            },
            {
              from_device_id: "dev-b",
              frame: {
                type: "bye",
                reason: "shutdown",
                retired_stream_ids: ["s-1"],
              },
            },
          ];
        }
        return undefined;
      });

      const stop1 = initPeerSync();
      await vi.waitFor(() => expect(listRunningAgents()).toHaveLength(1));
      expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(true);
      useStore.setState({
        agentTarget: {
          tabId: remotePaneId("dev-b", "t1"),
          agentId: "kimi-code",
          displayName: "Kimi Code",
          label: "Kimi Code #1",
          deviceId: "dev-b",
          deviceName: "B",
          generation: "1:1",
        },
        pendingAgentTargetNote: "switch-note",
      });

      phase = "offline_snap";
      const stop2 = initPeerSync();
      await vi.waitFor(() =>
        expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(false),
      );
      expect(listRunningAgents()).toEqual([]);
      expect(exitedPanes).toContain(remotePaneId("dev-b", "t1"));
      expect(useStore.getState().agentTarget).toBeNull();
      expect(useStore.getState().pendingAgentTargetNote).toBeNull();
      stop1();
      stop2();
    } finally {
      unsubExit();
    }
  });

  it("P2-FE-4 (#14-TS): 活跃退避窗口内到达的常规 hello 不得取消退避定时器或重置退避计数", async () => {
    vi.useFakeTimers();
    try {
      const finishes: Array<(v: unknown) => void> = [];
      let reads = 0;
      const rev = (n: number) => ({
        projection_epoch: "ep-active-backoff",
        projection_revision: String(n),
      });
      invokeMock.mockImplementation(async (cmd: string) => {
        if (cmd === "peer_list") {
          return [
            {
              device_id: "dev-b",
              device_name: "B",
              online: true,
              protocol_v: 2,
              incompatible_version: false,
              last_seen_ms: 1,
            },
          ];
        }
        if (cmd === "peer_agent_snapshot") {
          reads += 1;
          return new Promise((r) => finishes.push(r));
        }
        return undefined;
      });

      const stop = initPeerSync();
      const burst3 = async (roundIdx: number) => {
        for (let attempt = 0; attempt < 3; attempt++) {
          const idx = roundIdx * 3 + attempt;
          await vi.waitFor(() => expect(finishes).toHaveLength(idx + 1));
          for (let i = 1; i <= 4097; i++) {
            emitPeerFrame("dev-b", {
              type: "agent_event",
              pane_id: "t1",
              agent_id: "kimi-code",
              event_kind: "busy",
              generation: "2:2",
              access_mode: "control",
              stream_id: "s-1",
              stream_seq: String(idx * 5000 + i),
              ...rev(idx * 5000 + i),
            });
          }
          finishes[idx]!([]);
          await vi.advanceTimersByTimeAsync(0);
        }
      };

      // 第 0 轮溢出 3 次后进入活跃退避（reconcileBackoffAttempts=1，1000ms 定时器挂起）
      await burst3(0);
      expect(reads).toBe(3);

      // 退避中途（200ms 处）收到常规 hello：不得立刻重拉，也不得把退避计数复位到 0
      await vi.advanceTimersByTimeAsync(200);
      emitPeerFrame("dev-b", {
        type: "hello",
        device_name: "B",
        protocol_v: 2,
        stream_id: "s-hello-mid",
        stream_seq: "1",
      });
      await vi.advanceTimersByTimeAsync(0);
      expect(reads).toBe(3);

      // 距离原 1000ms 到点前 1ms 仍未提前触发
      await vi.advanceTimersByTimeAsync(799);
      expect(reads).toBe(3);

      // 原 1000ms 到点后触发第 1 轮退避（3 次），下一轮退避仍应为 2000ms（证明计数未被重置）
      await vi.advanceTimersByTimeAsync(1);
      await burst3(1);
      expect(reads).toBe(6);

      await vi.advanceTimersByTimeAsync(1999);
      expect(reads).toBe(6);
      await vi.advanceTimersByTimeAsync(1);
      await vi.waitFor(() => expect(reads).toBe(7));
      stop();
    } finally {
      vi.useRealTimers();
    }
  });

  it("P2-FE-5 (#9-TS): 缺失 generation 的远端 agentTarget 收到事件时直接清理而非回填；所有清绑路径同步清 pendingAgentTargetNote", async () => {
    let snapshotMode: "none" | "rotated" | "vanished" = "none";
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") {
        return [
          {
            device_id: "dev-b",
            device_name: "B",
            online: true,
            protocol_v: 2,
            incompatible_version: false,
            last_seen_ms: 1,
          },
        ];
      }
      if (cmd === "peer_agent_snapshot") {
        if (snapshotMode === "none") return undefined;
        if (snapshotMode === "rotated") {
          return [
            { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2 } },
            {
              from_device_id: "dev-b",
              frame: {
                type: "agent_event",
                pane_id: "t1",
                agent_id: "kimi-code",
                generation: "3:1",
                event_kind: "idle",
                access_mode: "control",
              },
            },
          ];
        }
        return [
          { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2 } },
        ];
      }
      return undefined;
    });

    const stop1 = initPeerSync();
    emitPeerFrame("dev-b", { type: "hello", device_name: "B", protocol_v: 2 });
    const paneId = remotePaneId("dev-b", "t1");

    // 1. 缺失 generation 的远端绑定：收到同 pane 事件直接清绑 + 清便签，绝不静默回填 generation
    useStore.setState({
      agentTarget: {
        tabId: paneId,
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "Kimi Code #1",
        deviceId: "dev-b",
        deviceName: "B",
      },
      pendingAgentTargetNote: "stale-note-missing-gen",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "idle",
      access_mode: "control",
    });
    expect(useStore.getState().agentTarget).toBeNull();
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();

    // 2. 实时换代清绑同步清便签
    useStore.setState({
      agentTarget: {
        tabId: paneId,
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "Kimi Code #1",
        deviceId: "dev-b",
        deviceName: "B",
        generation: "1:1",
      },
      pendingAgentTargetNote: "stale-note-live-rot",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "2:1",
      event_kind: "agent_appeared",
      access_mode: "control",
    });
    expect(useStore.getState().agentTarget).toBeNull();
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();

    // 3. agent_exited 清绑同步清便签
    useStore.setState({
      agentTarget: {
        tabId: paneId,
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "Kimi Code #1",
        deviceId: "dev-b",
        deviceName: "B",
        generation: "2:1",
      },
      pendingAgentTargetNote: "stale-note-exit",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "2:1",
      event_kind: "agent_exited",
      access_mode: "control",
    });
    expect(useStore.getState().agentTarget).toBeNull();
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();

    // 4. 快照换代清绑同步清便签
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "2:1",
      event_kind: "idle",
      access_mode: "control",
    });
    useStore.setState({
      agentTarget: {
        tabId: paneId,
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "Kimi Code #1",
        deviceId: "dev-b",
        deviceName: "B",
        generation: "2:1",
      },
      pendingAgentTargetNote: "stale-note-snap-rot",
    });
    snapshotMode = "rotated";
    const stop2 = initPeerSync();
    await vi.waitFor(() => expect(useStore.getState().agentTarget).toBeNull());
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();

    // 5. 快照消失清绑同步清便签
    useStore.setState({
      agentTarget: {
        tabId: paneId,
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "Kimi Code #1",
        deviceId: "dev-b",
        deviceName: "B",
        generation: "3:1",
      },
      pendingAgentTargetNote: "stale-note-snap-vanish",
    });
    snapshotMode = "vanished";
    const stop3 = initPeerSync();
    await vi.waitFor(() => expect(useStore.getState().agentTarget).toBeNull());
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();

    // 6. bye (dropRemoteInstances) 清绑同步清便签
    useStore.setState({
      agentTarget: {
        tabId: paneId,
        agentId: "kimi-code",
        displayName: "Kimi Code",
        label: "Kimi Code #1",
        deviceId: "dev-b",
        deviceName: "B",
        generation: "3:1",
      },
      pendingAgentTargetNote: "stale-note-bye",
    });
    emitPeerFrame("dev-b", { type: "bye", reason: "shutdown" });
    expect(useStore.getState().agentTarget).toBeNull();
    expect(useStore.getState().pendingAgentTargetNote).toBeNull();

    stop1();
    stop2();
    stop3();
  });

  it("P2-FE-6a (#14-TS): displayBuffer 排序严格传递，混合跨 epoch / 无戳帧时同 epoch 乱序 revision 仍按数值顺序完整应用", async () => {
    let finish!: (v: unknown) => void;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") {
        return [
          {
            device_id: "dev-b",
            device_name: "B",
            online: true,
            protocol_v: 2,
            incompatible_version: false,
            last_seen_ms: 1,
          },
        ];
      }
      if (cmd === "peer_agent_snapshot") {
        return new Promise((r) => {
          finish = r;
        });
      }
      return undefined;
    });

    const stop = initPeerSync();
    await vi.waitFor(() => expect(finish).toBeTypeOf("function"));

    // 故意以 [rev=10, 跨 epoch / 无戳帧, rev=2, rev=5] 顺序塞入 displayBuffer：
    // 旧非传递比较器会让 rev=10 排在 rev=2 之前导致 rev=2/5 被 projectionClock 丢弃。
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "busy",
      access_mode: "control",
      excerpt: "rev-10-final",
      stream_id: "s-sort",
      stream_seq: "4",
      projection_epoch: "ep-sort",
      projection_revision: "10",
    });
    emitPeerFrame("dev-b", {
      type: "hello",
      device_name: "B",
      protocol_v: 2,
      synthetic_presence: true,
    });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "appeared",
      access_mode: "control",
      excerpt: "rev-2-init",
      stream_id: "s-sort",
      stream_seq: "2",
      projection_epoch: "ep-sort",
      projection_revision: "2",
    });
    emitPeerFrame("dev-b", {
      type: "agent_event",
      pane_id: "t1",
      agent_id: "kimi-code",
      generation: "1:1",
      event_kind: "status_update",
      access_mode: "control",
      status: { model: "claude-opus" },
      stream_id: "s-sort",
      stream_seq: "3",
      projection_epoch: "ep-sort",
      projection_revision: "5",
    });

    finish([
      {
        from_device_id: "",
        frame: {
          type: "projection_watermark",
          projection_epoch: "ep-sort",
          projection_revision: "1",
        },
      },
      {
        from_device_id: "dev-b",
        frame: {
          type: "hello",
          device_name: "B",
          protocol_v: 2,
          stream_id: "s-sort",
          stream_seq: "1",
        },
      },
    ]);
    await new Promise((r) => setTimeout(r, 0));

    const agent = listRunningAgents().find((a) => a.paneId === remotePaneId("dev-b", "t1"));
    expect(agent).toBeDefined();
    expect(agent?.status?.model).toBe("claude-opus");
    expect(agent?.excerpt).toBe("rev-10-final");
    stop();
  });

  it("P2-FE-6b (#14-TS): displayBuffer 溢出压实保留每设备最新 hello，换流后的 bye / agent_exited 在 retry_needed 排空时不被 acceptAgentStream 拒收", async () => {
    const rev = (n: number) => ({
      projection_epoch: "ep-ovf-hello",
      projection_revision: String(n),
    });
    const finishes: Array<(v: unknown) => void> = [];
    let calls = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") {
        return [
          { device_id: "dev-b", device_name: "B", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
          { device_id: "dev-c", device_name: "C", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
          { device_id: "dev-d", device_name: "D", online: true, protocol_v: 2, incompatible_version: false, last_seen_ms: 1 },
        ];
      }
      if (cmd === "peer_agent_snapshot") {
        calls += 1;
        if (calls === 1) {
          return [
            { from_device_id: "", frame: { type: "projection_watermark", ...rev(1) } },
            { from_device_id: "dev-b", frame: { type: "hello", device_name: "B", protocol_v: 2, stream_id: "sb-1", stream_seq: "1" } },
            {
              from_device_id: "dev-b",
              frame: {
                type: "agent_event",
                pane_id: "tb1",
                agent_id: "kimi-code",
                generation: "1:1",
                event_kind: "busy",
                access_mode: "control",
                stream_id: "sb-1",
                stream_seq: "1",
              },
            },
            { from_device_id: "dev-c", frame: { type: "hello", device_name: "C", protocol_v: 2, stream_id: "sc-1", stream_seq: "1" } },
            { from_device_id: "dev-d", frame: { type: "hello", device_name: "D", protocol_v: 2, stream_id: "sd-1", stream_seq: "1" } },
            {
              from_device_id: "dev-d",
              frame: {
                type: "agent_event",
                pane_id: "td1",
                agent_id: "codex",
                generation: "1:1",
                event_kind: "busy",
                access_mode: "control",
                stream_id: "sd-1",
                stream_seq: "1",
              },
            },
          ];
        }
        return new Promise((resolve) => finishes.push(resolve));
      }
      return undefined;
    });

    const stop1 = initPeerSync();
    await vi.waitFor(() => expect(listRunningAgents()).toHaveLength(2));

    const stop2 = initPeerSync();
    await vi.waitFor(() => expect(finishes).toHaveLength(1));

    for (let attempt = 0; attempt < 3; attempt++) {
      await vi.waitFor(() => expect(finishes).toHaveLength(attempt + 1));
      if (attempt === 0) {
        // dev-b 换流 sb-1 → sb-2 并立刻 bye；dev-d 换流 sd-1 → sd-2 并 agent_exited
        emitPeerFrame("dev-b", {
          type: "hello",
          device_name: "B",
          protocol_v: 2,
          stream_id: "sb-2",
          stream_seq: "1",
          ...rev(2),
        });
        emitPeerFrame("dev-b", {
          type: "bye",
          reason: "shutdown",
          stream_id: "sb-2",
          stream_seq: "2",
          ...rev(3),
        });
        emitPeerFrame("dev-d", {
          type: "hello",
          device_name: "D",
          protocol_v: 2,
          stream_id: "sd-2",
          stream_seq: "1",
          ...rev(4),
        });
        emitPeerFrame("dev-d", {
          type: "agent_event",
          pane_id: "td1",
          agent_id: "codex",
          generation: "2:1",
          event_kind: "agent_exited",
          access_mode: "control",
          stream_id: "sd-2",
          stream_seq: "2",
          ...rev(5),
        });
      }
      // dev-c 灌入 4097 条噪音帧触发溢出压实
      for (let i = 0; i < 4097; i++) {
        emitPeerFrame("dev-c", {
          type: "agent_event",
          pane_id: "tc-noisy",
          agent_id: "kimi-code",
          generation: "9:9",
          event_kind: "busy",
          access_mode: "control",
          excerpt: `spam-${attempt}-${i}`,
          stream_id: "sc-1",
          stream_seq: String(10 + attempt * 5000 + i),
          ...rev(10 + attempt * 5000 + i),
        });
      }
      finishes[attempt]!([]);
      await new Promise((r) => setTimeout(r, 0));
    }

    // retry_needed 排空后：保留的 hello(sb-2) 让 bye(sb-2) 顺利生效，dev-b 离线且 tb1/td1 均清除
    expect(listPeerDevices().find((d) => d.device_id === "dev-b")?.online).toBe(false);
    expect(listRunningAgents().find((a) => a.paneId === remotePaneId("dev-b", "tb1"))).toBeUndefined();
    expect(listRunningAgents().find((a) => a.paneId === remotePaneId("dev-d", "td1"))).toBeUndefined();
    stop1();
    stop2();
  });

  it("PR #223 #20: startPeerSync().ready 等待 peer:frame 监听就绪；提前 stop 自动解绑且不播种；监听失败干净 reject 并清恢复句柄", async () => {
    const listenMock = vi.mocked(listen);

    // 1. ready 严格等待 listen("peer:frame") 完成后才 resolve 并启动播种
    let resolveListen1!: (u: () => void) => void;
    const unlisten1 = vi.fn();
    listenMock.mockImplementationOnce(
      (event: string, handler: unknown) =>
        new Promise((resolve) => {
          handlers.set(event, handler as Handler);
          resolveListen1 = resolve;
        }),
    );
    invokeMock.mockReset();
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "peer_list") return [];
      if (cmd === "peer_agent_snapshot") return [];
      return undefined;
    });

    const ctrl1 = startPeerSync();
    let ready1Settled = false;
    void ctrl1.ready.then(() => {
      ready1Settled = true;
    });
    await Promise.resolve();
    await Promise.resolve();
    expect(ready1Settled).toBe(false);
    expect(invokeMock).not.toHaveBeenCalledWith("peer_list", expect.anything());
    expect(invokeMock).not.toHaveBeenCalledWith("peer_agent_snapshot", expect.anything());

    resolveListen1(unlisten1);
    await ctrl1.ready;
    expect(ready1Settled).toBe(true);
    await vi.waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("peer_list", undefined);
      expect(invokeMock).toHaveBeenCalledWith("peer_agent_snapshot", undefined);
    });
    ctrl1.stop();
    expect(unlisten1).toHaveBeenCalledTimes(1);

    // 2. 在 listen 尚挂起时提前 stop() → 迟到 resolve 立即调用 u()、零播种、ready 静默 resolve
    invokeMock.mockClear();
    let resolveListen2!: (u: () => void) => void;
    const unlisten2 = vi.fn();
    listenMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          resolveListen2 = resolve;
        }),
    );

    const ctrl2 = startPeerSync();
    ctrl2.stop();
    resolveListen2(unlisten2);
    await expect(ctrl2.ready).resolves.toBeUndefined();
    expect(unlisten2).toHaveBeenCalledTimes(1);
    expect(invokeMock).not.toHaveBeenCalled();

    // 3. listen("peer:frame") 异步 reject 或同步 throw → ready reject，且清理当前代际的恢复句柄
    invokeMock.mockClear();
    listenMock.mockImplementationOnce(() => Promise.reject(new Error("frame listen failed")));
    const ctrl3 = startPeerSync();
    await expect(ctrl3.ready).rejects.toThrow("frame listen failed");
    expect(invokeMock).not.toHaveBeenCalled();
    ctrl3.stop();

    listenMock.mockImplementationOnce(() => {
      throw new Error("frame listen sync throw");
    });
    const ctrl4 = startPeerSync();
    await expect(ctrl4.ready).rejects.toThrow("frame listen sync throw");
    expect(invokeMock).not.toHaveBeenCalled();
    ctrl4.stop();
  });
});
