// store 更新检测字段(2026-08-09):
//   - updateInfo:运行时字段,不进 partialize(重启后由启动自动检查重新填充)
//   - lastUpdateCheckAt:进 partialize(24h 节流跨重启生效),persist version 29
import { describe, it, expect, beforeEach } from "vitest";
import { useStore } from "../store";

const SAMPLE = {
  current_version: "1.2.3",
  latest_version: "1.2.4",
  release_url: "https://www.yunhouai.com/download/kaya-1.2.4-universal.dmg",
  has_update: true,
  channel: "stable" as const,
  current_stage: "stable" as const,
  latest_stage: "stable" as const,
  waiting_for_channel: false,
};

beforeEach(() => {
  useStore.setState(useStore.getInitialState());
});

describe("store — update check fields", () => {
  it("updateInfo 默认 null,setUpdateInfo 写入", () => {
    expect(useStore.getState().updateInfo).toBeNull();
    useStore.getState().setUpdateInfo(SAMPLE);
    expect(useStore.getState().updateInfo).toEqual(SAMPLE);
  });

  it("lastUpdateCheckAt 默认 null,setter 写入时间戳", () => {
    expect(useStore.getState().lastUpdateCheckAt).toBeNull();
    useStore.getState().setLastUpdateCheckAt(1234567890);
    expect(useStore.getState().lastUpdateCheckAt).toBe(1234567890);
  });

  it("persist version 当前值(v53,总指挥角色指令确认模式 + AgentTodo 反思字段)", () => {
    // v29: lastUpdateCheckAt 进 partialize;v30(2026-08-10 安全审查
    // Task 4): llm.apiKey / searchProviders[].apiKey 不再持久化;
    // v31(2026-08-11 tab 内多窗格分屏): TerminalTab 新 shape ——
    // title/cwd/sessionId/hasForeground/status 下沉到 pane,旧 tab
    // 包成单 pane tab(见 store.ts migrate 注释块 v31 条目)。
    // v32(2026-08-13 任务清单): 新增 tasks: Task[] 持久化字段。
    // v33(2026-08-17 coding 模式): 新增 codingMode 持久化字段,缺省 false。
    // v34(2026-08-19 merge 并号): migrate 校验 terminal.activeTabId 成员资格,
    // 悬空回退 tabs[0](修复"重连失败: no pane to reconnect")。
    // (master #21 与本分支曾各自占用 v33,merge 时并号 v34)
    // v35(2026-08-19 任务文件夹): 新增 taskFolders 持久化字段;Task 增加
    // 可选 folderId,旧条目无该字段天然视为未分组,migrate 只补 taskFolders。
    // v36(2026-08-20 任务「进行中」): Task 增加可选 inProgress(item-level,
    // 同 v35 folderId 先例,旧条目天然视为 false,migrate 无需改动)。
    // v37(2026-08-21 IM channel): 渠道配置五件套(channelEnabled /
    // channelKind / channelAppId / channelBotId / channelAllowlist),
    // migrate 逐字段补默认值;secret 不进 store,走 OS keychain。
    // v38(2026-08-22 飞书镜像): 新增 channelMirrorEnabled 持久化字段,
    // 缺省 false(镜像出本机必须显式 opt-in)。
    // v39(2026-08-29 模型一级公民): 新增 modelProfiles + activeModelId
    // 持久化字段,从 llm 派生(见 store.modelProfiles.test.ts)。
    // v40(2026-09-02 定时任务 + tab 重命名): 新增 schedules 持久化字段
    // (migrate 补 []);TerminalTab 增 item-level 可选 customTitle(同
    // v35 folderId 先例,旧条目天然缺省,无迁移行),共用单次 bump。
    // v41(2026-09-02 次数上限 + schedule_manage): ScheduledTask 增
    // item-level 可选 maxRuns / runCount;Message 增可选 scheduleRequest
    // (条目级可选,旧条目天然缺省,无迁移行)。
    // v42(2026-09-04 使用情况统计): 新增 analyticsEnabled 持久化字段,
    // 默认 true(路线 A 默认开),migrate 用 `!== false` 保留显式关闭。
    // v43(2026-09-10 统一模型库): modelProfiles 降级为运行时镜像(默认
    // 移出 partialize,仅未同步时落盘作重试来源);新增 modelLibrarySynced
    // 旗标与 builtinModelSettings(内置条目可编辑字段)。
    // v44(2026-09-14 上游拒绝自愈): Message 增 item-level 可选 action
    // ("new_session",502 rejected banner 的「开新会话」按钮;同 v35
    // folderId 先例,旧条目天然缺省,无迁移行)。
    // v45(2026-09-14 运行中 agent 状态栏): 新增 agentsSidebarOpen 持久化
    // 字段(侧栏开合跨会话记住),缺省 false。
    // v46(2026-09-19 项目标签 + 任务归档): TerminalTab 增 item-level
    // 可选 project、Task 增 item-level 可选 archived(旧条目天然缺省,
    // 同 v35 folderId 先例,无迁移行),共用单次 bump。
    // v47(2026-09-19 任务队列): 新增顶层 taskQueue slice(旧 payload
    // 缺省,migrate 补 []),进 partialize。
    // v48(2026-09-19 状态栏持久显示): agentsSidebarOpen 语义翻转为
    // 默认显示,migrate 一律置 true。
    // v49(2026-09-21 全局 Todo): tasks / taskQueue / taskFolders 三 slice
    // 合一为 todos(合并迁移,taskFolders 丢弃),进 partialize。
    // v50(2026-09-21 跨 Agent ToDoList 重设计): v49 todos 拆回
    // tasks/taskFolders + 新 todoList,三源迁移,旧 key 显式 drop。
    // v51(2026-09-21 项目标签下沉 pane 级): TerminalTab.project →
    // TerminalPane.project,tab 级旧值由 v31+ 重建分支摊到各 pane。
    // v52(2026-09-22 快速决策层): llm 子对象新增 decisionEnabled
    // 持久化字段(默认 true),migrate 补 `?? true`。
    // v53(2026-09-25 总指挥角色): 新增顶层 commanderConfirmMode
    // 持久化字段(默认 "ask"),migrate 补 `?? "ask"`;AgentTodo 增
    // item-level 可选 reflection / autoRetriedAfterReflect(旧条目
    // 天然缺省,同 v35 folderId 先例,无迁移行)。
    // v54(2026-09-28 内置模型选择器): 新增顶层 builtinChatModel
    // 持久化字段(模型 id,"" = 跟随默认),migrate 补 `?? ""`。
    // v57(2026-10-04 Chat 使用技巧): 新增顶层 tipsEnabled / tipsShown /
    // tipsCurrentId / tipsLastRotateAt 持久化字段,migrate 补默认值。
    // v58(2026-10-10 任务队列感知底座): todoList 第四态 done 与
    // failCause —— 均为 item-level 可选字段,旧条目天然缺省,无迁移行,
    // 只 bump version。
    // v59(2026-10-16 跨机协同 Task 9): AgentTodo 增 item-level 可选
    // remoteLink,旧条目天然缺省,无迁移行,只 bump version。
    // v60(2026-10-18 发版 review C1/I1): AgentTodo 增 item-level 可选
    // remoteTaskId(旧条目天然缺省);migrate 顺带清存量 failed/done 条目
    // 残留的 remoteLink。
    // v61(2026-10-20 跨机回执丢失修复): 新增顶层 peerHostRequests
    // (跨机在途请求台账,持久化);旧 payload 缺该字段,migrate 补空对象。
    // v63(2026-10-22 配置优化内联进设置页): Message 增 item-level 可选
    // hiddenInChat / ConfigOptimizeProposal.origin(旧条目天然缺省,无迁移行)。
    // v65(2026-11-08 Agent 恢复): TerminalPane 增持久化 lastAgentId,
    // 迁移与同版本 recovery 均校验 id 形状;running registry 仍不落盘。
    // v66(2026-11-03 协调权威迁移): AgentTodo 增 item-level everDispatched。
    // v67(2026-11-26 预发布更新通道): 新增顶层 updateChannel 持久化字段(默认 stable)。
    // v68(2026-11-30 项目维度 Agent 列表): 新增顶层 workspaceProjects 与 autoProjectCollapsed。
    // v69(2026-12-01 双运行时 Chat): 默认开启 Codex 运行时总开关。
    // v69(2026-11-30 单脑 + 远程节点 v2): 移除废弃的 peerHostRequests 台账切片。
    // v71：丢弃已废弃的记忆开关。
    // v72：持久化待首发的 Chat 线程绑定。
    const opts = useStore.persist.getOptions() as { version?: number };
    expect(opts.version).toBe(72);
  });

  it("updateChannel 默认 stable,setUpdateChannel 更新并持久化,updateInfo 仍不持久化", () => {
    expect(useStore.getState().updateChannel).toBe("stable");
    useStore.getState().setUpdateChannel("beta");
    expect(useStore.getState().updateChannel).toBe("beta");
    useStore.getState().setUpdateInfo(SAMPLE);
    useStore.getState().setLastUpdateCheckAt(42);
    const opts = useStore.persist.getOptions() as {
      partialize?: (s: unknown) => unknown;
    };
    const p = opts.partialize!(useStore.getState()) as Record<string, unknown>;
    expect(p.lastUpdateCheckAt).toBe(42);
    expect(p.updateChannel).toBe("beta");
    expect("updateInfo" in p).toBe(false);
  });

  it("migrate:v66 缺 updateChannel 补 stable,非法旧值回退 stable,合法 beta/alpha 保留", () => {
    const migrate = (useStore.persist.getOptions() as {
      migrate?: (state: unknown, version: number) => Record<string, unknown>;
    }).migrate!;
    expect(migrate({}, 66).updateChannel).toBe("stable");
    for (const bad of ["rc", "nightly", "BETA", "", 123, null]) {
      expect(migrate({ updateChannel: bad }, 66).updateChannel).toBe("stable");
    }
    expect(migrate({ updateChannel: "beta" }, 66).updateChannel).toBe("beta");
    expect(migrate({ updateChannel: "alpha" }, 66).updateChannel).toBe("alpha");
  });

  it.each([67, 68, 69, 70, 71, 72])("v%s rehydrate 将非法 updateChannel 恢复为 stable,保留合法 beta", async (version) => {
    localStorage.setItem(
      "kaya",
      JSON.stringify({ state: { updateChannel: "nightly" }, version }),
    );
    await useStore.persist.rehydrate();
    expect(useStore.getState().updateChannel).toBe("stable");

    localStorage.setItem(
      "kaya",
      JSON.stringify({ state: { updateChannel: "beta" }, version }),
    );
    await useStore.persist.rehydrate();
    expect(useStore.getState().updateChannel).toBe("beta");
  });

  it("setUpdateChannel 切换不同通道时清除旧通道残留的 updateInfo,同通道保持", () => {
    useStore.getState().setUpdateInfo(SAMPLE);
    expect(useStore.getState().updateInfo).toEqual(SAMPLE);
    // 同通道不清除
    useStore.getState().setUpdateChannel("stable");
    expect(useStore.getState().updateInfo).toEqual(SAMPLE);
    // 切换到 beta 后,旧 stable 的 updateInfo 立即失效
    useStore.getState().setUpdateChannel("beta");
    expect(useStore.getState().updateChannel).toBe("beta");
    expect(useStore.getState().updateInfo).toBeNull();
  });

  // v38 migrate 直接单测(评审 Minor):此前只断言 version===38,
  // 没锁 migrate body 本身。经 persist options 拿到 migrate 并直接调用。
  const getMigrate = () =>
    (useStore.persist.getOptions() as {
      migrate?: (state: unknown, version: number) => Record<string, unknown>;
    }).migrate!;

  it("migrate:v37 payload 缺 channelMirrorEnabled → 补默认 false(opt-in)", () => {
    // v37 形状的持久化 payload:渠道五件套已在(v37 迁移产物),
    // 但没有 v38 的镜像开关字段。
    const v37Payload = {
      channelEnabled: true,
      channelKind: "feishu",
      channelAppId: "cli_a1b2",
      channelBotId: "feishu-bot",
      channelAllowlist: ["ou_admin"],
    };
    const migrated = getMigrate()(v37Payload, 37);
    expect(migrated.channelMirrorEnabled).toBe(false);
  });

  it("migrate:v38 payload 已有 channelMirrorEnabled=true → 原样保留(不 clobber)", () => {
    const v38Payload = {
      channelEnabled: true,
      channelKind: "wecom",
      channelAppId: "",
      channelBotId: "",
      channelAllowlist: ["userid_1"],
      channelMirrorEnabled: true,
    };
    const migrated = getMigrate()(v38Payload, 38);
    expect(migrated.channelMirrorEnabled).toBe(true);
  });

  it("migrate:v44 payload 缺 agentsSidebarOpen → 置 true(v48 持久显示语义)", () => {
    const v44Payload = { codingMode: true };
    const migrated = getMigrate()(v44Payload, 44);
    expect(migrated.agentsSidebarOpen).toBe(true);
  });

  it("migrate:v45 payload 已有 agentsSidebarOpen=true → 保持 true", () => {
    const migrated = getMigrate()({ agentsSidebarOpen: true }, 45);
    expect(migrated.agentsSidebarOpen).toBe(true);
  });

  it("migrate:v47 payload 已有 agentsSidebarOpen=false → v48 语义翻转,迁移置 true(手动收起多为旧默认值;再收起照常持久化)", () => {
    const migrated = getMigrate()({ agentsSidebarOpen: false }, 47);
    expect(migrated.agentsSidebarOpen).toBe(true);
  });

  // 2026-09-21 全局 Todo fix round(T12 review Important):v48 迁移行
  // 原先无条件置 true,任何 version < 49 的 payload 过 migrate 都被冲 ——
  // v48 时代显式收起(false)的用户升 v49 时被重置一次(v28 provider
  // 门控同类教训,store.ts 迁移段有注释)。门控后:v48+ 保留用户已存值。
  it("migrate:v48 payload 已有 agentsSidebarOpen=false → 保留 false(版本门控,不再重放一律置 true)", () => {
    const migrated = getMigrate()({ agentsSidebarOpen: false }, 48);
    expect(migrated.agentsSidebarOpen).toBe(false);
  });

  it("migrate:v48 payload 已有 agentsSidebarOpen=true → 保持 true", () => {
    const migrated = getMigrate()({ agentsSidebarOpen: true }, 48);
    expect(migrated.agentsSidebarOpen).toBe(true);
  });

  it("migrate:v48 payload 缺 agentsSidebarOpen → 补默认 true(v48 起默认显示)", () => {
    const migrated = getMigrate()({ codingMode: true }, 48);
    expect(migrated.agentsSidebarOpen).toBe(true);
  });

  // v52(2026-09-22 快速决策层):llm 子对象新增 decisionEnabled(默认开)。
  // 旧 payload 的 llm 天然缺该字段,migrate 补 true;显式 false 必须保留
  // (用户关过的开关不能被升级冲掉 —— 同 v48 门控的教训)。
  it("migrate:v51 payload 的 llm 缺 decisionEnabled → 补默认 true(快速决策层默认开)", () => {
    const migrated = getMigrate()(
      { llm: { provider: "yunhou", model: "deepseek-v4-flash" } },
      51,
    );
    expect((migrated.llm as { decisionEnabled?: boolean }).decisionEnabled).toBe(
      true,
    );
  });

  it("migrate:v51 payload 已有 llm.decisionEnabled=false → 保留 false(不 clobber)", () => {
    const migrated = getMigrate()({ llm: { decisionEnabled: false } }, 51);
    expect((migrated.llm as { decisionEnabled?: boolean }).decisionEnabled).toBe(
      false,
    );
  });

  it("migrate:v51 payload 已有 llm.decisionEnabled=true → 保持 true", () => {
    const migrated = getMigrate()({ llm: { decisionEnabled: true } }, 51);
    expect((migrated.llm as { decisionEnabled?: boolean }).decisionEnabled).toBe(
      true,
    );
  });
});
