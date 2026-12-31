import { describe, it, expect } from "vitest";
import { filterAgentMentions } from "../agentMentions";
import type { RunningAgentInfo } from "../runningAgents";

function agent(overrides: Partial<RunningAgentInfo>): RunningAgentInfo {
  return {
    paneId: "pane-1",
    agentId: "kimi-code",
    displayName: "Kimi Code",
    instanceId: "Kimi Code #1",
    instanceNumber: 1,
    state: "idle",
    excerpt: "",
    excerptSticky: false,
    options: [],
    seq: 0,
    ...overrides,
  };
}

const AGENTS: RunningAgentInfo[] = [
  agent({ paneId: "pane-1", agentId: "kimi-code", displayName: "Kimi Code", instanceId: "Kimi Code #1" }),
  agent({ paneId: "pane-2", agentId: "claude-code", displayName: "Claude Code", instanceId: "Claude Code #2", instanceNumber: 2, seq: 1 }),
];

describe("filterAgentMentions — @token 门禁", () => {
  it("裸 @ 弹出全部候选", () => {
    const r = filterAgentMentions("@", AGENTS);
    expect(r).not.toBeNull();
    expect(r!.query).toBe("");
    expect(r!.tokenStart).toBe(0);
    expect(r!.matches).toHaveLength(2);
  });

  it("@ 前是空白时弹出(消息中段 mention)", () => {
    const r = filterAgentMentions("帮忙看下 @", AGENTS);
    expect(r).not.toBeNull();
    expect(r!.tokenStart).toBe(5);
  });

  it("@ 前是换行时弹出", () => {
    expect(filterAgentMentions("第一行\n@", AGENTS)).not.toBeNull();
  });

  it("@ 前是非空白字符(邮箱形态)不弹", () => {
    expect(filterAgentMentions("a@b", AGENTS)).toBeNull();
  });

  it("token 含空白后不弹(@ 已结束)", () => {
    expect(filterAgentMentions("@kimi 帮忙", AGENTS)).toBeNull();
  });

  it("token 含第二个 @ 不弹", () => {
    expect(filterAgentMentions("@a@b", AGENTS)).toBeNull();
  });

  it("空文本不弹", () => {
    expect(filterAgentMentions("", AGENTS)).toBeNull();
  });
});

describe("filterAgentMentions — 过滤", () => {
  it("AGY 的本机和远端实例都不进入派工候选，原协作实例仍可选择", () => {
    const agy = agent({ agentId: "antigravity-cli", displayName: "Antigravity CLI" });
    const agents = [...AGENTS, agy, { ...agy, paneId: "remote:b:p", origin: { deviceId: "b", deviceName: "B" } }];
    expect(filterAgentMentions("@", agents)?.matches).toEqual(AGENTS);
    expect(filterAgentMentions("@antigravity", agents)?.matches).toEqual([]);
  });

  it("按 displayName 子串过滤(大小写不敏感)", () => {
    const r = filterAgentMentions("@KIMI", AGENTS);
    expect(r!.matches.map((a) => a.paneId)).toEqual(["pane-1"]);
  });

  it("按 agentId 子串过滤", () => {
    const r = filterAgentMentions("@claude", AGENTS);
    expect(r!.matches.map((a) => a.paneId)).toEqual(["pane-2"]);
  });

  it("按 instanceId 子串过滤(序号把手)", () => {
    const r = filterAgentMentions("@#2", AGENTS);
    expect(r!.matches.map((a) => a.paneId)).toEqual(["pane-2"]);
  });

  it("中文子串过滤", () => {
    const zh = [agent({ displayName: "小云 agent", instanceId: "小云 agent #1" })];
    const r = filterAgentMentions("@小云", zh);
    expect(r!.matches).toHaveLength(1);
  });

  it("无匹配返回空数组(菜单仍弹,显示无匹配提示)", () => {
    const r = filterAgentMentions("@zzz", AGENTS);
    expect(r).not.toBeNull();
    expect(r!.matches).toEqual([]);
  });

  it("无运行中 agent 时空查询返回空数组", () => {
    const r = filterAgentMentions("@", []);
    expect(r!.matches).toEqual([]);
  });

  // 2026-09-17 可辨识性:菜单展示 cwd,过滤同样要能按目录/标题命中,
  // 否则「看得见的目录却搜不到」自相矛盾。
  it("按 cwd 子串过滤(extraText 提供)", () => {
    const r = filterAgentMentions("@kaya-repo", AGENTS, (a) =>
      a.paneId === "pane-1" ? "~/github/kaya-repo" : "~/github/website",
    );
    expect(r!.matches.map((a) => a.paneId)).toEqual(["pane-1"]);
  });

  it("按 tab 标题子串过滤(extraText 提供)", () => {
    const r = filterAgentMentions("@官网", AGENTS, (a) =>
      a.paneId === "pane-2" ? "官网改版" : "修 bug",
    );
    expect(r!.matches.map((a) => a.paneId)).toEqual(["pane-2"]);
  });

  // v46(2026-09-19):Composer 的 agentMentionSearchText 把 tab project
  // 注入 extraText —— 菜单第二行显示项目名,过滤同样要能按项目名命中,
  // 与 cwd/tab 标题同款「看得见就搜得到」口径。
  it("按项目名子串过滤(extraText 含 project,v46)", () => {
    const r = filterAgentMentions("@官网", AGENTS, (a) =>
      a.paneId === "pane-1" ? "官网改版 ~/github/website" : "支付重构 ~/github/pay",
    );
    expect(r!.matches.map((a) => a.paneId)).toEqual(["pane-1"]);
  });

  it("extraText 缺省时行为不变(只匹配名称字段)", () => {
    const r = filterAgentMentions("@yunhou", AGENTS);
    expect(r!.matches).toEqual([]);
  });

  // 2026-09-19 两级匹配:身份字段(含 identityText = 项目标签)有命中
  // 时只显示身份命中项 —— 否则短查询(@u)被 cwd 子串(~Downloads/
  // yunhou 目录里的 u)淹没,看起来就像「不过滤」(实测截图场景)。
  it("两级:身份(项目)命中优先,压制 cwd 的宽命中", () => {
    // 两个都是 kimi(名称字段不含 "u";注意别用 Claude —— claude 含 u,
    // 本身就是身份命中,测不出压制语义)。与用户实测截图同形态。
    const twoKimi = [
      AGENTS[0],
      agent({ paneId: "pane-2", instanceId: "Kimi Code #2", seq: 1 }),
    ];
    const r = filterAgentMentions(
      "@u",
      twoKimi,
      // 两个 agent 的 cwd 都含 "u"(yunhou)—— 宽匹配全中。
      () => "~/Downloads/github/yunhou",
      (a) => (a.paneId === "pane-1" ? "users" : ""),
    );
    expect(r!.matches.map((a) => a.paneId)).toEqual(["pane-1"]);
  });

  it("两级:身份零命中时回落上下文匹配(目录过滤能力保留)", () => {
    const r = filterAgentMentions(
      "@website",
      AGENTS,
      (a) => (a.paneId === "pane-2" ? "~/github/website" : "~/github/api"),
      () => "",
    );
    expect(r!.matches.map((a) => a.paneId)).toEqual(["pane-2"]);
  });

  it("两级:名称字段本身就是身份(@claude 不被他人 cwd 稀释)", () => {
    const r = filterAgentMentions(
      "@claude",
      AGENTS,
      () => "~/claude-playground",
      () => "",
    );
    expect(r!.matches.map((a) => a.paneId)).toEqual(["pane-2"]);
  });

  // 2026-10-16(跨机协同 Task 12):远程实例的 origin.deviceName 是身份字段
  // —— 菜单第二行标设备,「看得见搜得到」;身份命中压制他人 cwd 宽命中。
  it("远程实例:origin.deviceName 作身份字段命中(无 identityText 也中)", () => {
    const remote = agent({
      paneId: "remote:dev-b:t1",
      origin: { deviceId: "dev-b", deviceName: "公司 PC" },
    });
    const r = filterAgentMentions("@公司", [...AGENTS, remote]);
    expect(r!.matches.map((a) => a.paneId)).toEqual(["remote:dev-b:t1"]);
  });

  it("远程实例:设备名身份命中压制本地 cwd 宽命中(两级语义不漂移)", () => {
    const remote = agent({
      paneId: "remote:dev-b:t1",
      origin: { deviceId: "dev-b", deviceName: "yunhou-pc" },
    });
    const r = filterAgentMentions(
      "@yunhou",
      [...AGENTS, remote],
      // 两个本地 agent 的 cwd 都含 yunhou(宽命中),远程靠设备名身份命中。
      () => "~/Downloads/github/yunhou",
      () => "",
    );
    expect(r!.matches.map((a) => a.paneId)).toEqual(["remote:dev-b:t1"]);
  });
});

describe("filterAgentMentions — tokenStart(选中后补全带入输入框)", () => {
  it("中段 mention 的 tokenStart 指向 @ 字符", () => {
    const text = "hello @kimi";
    const r = filterAgentMentions(text, AGENTS);
    expect(r!.tokenStart).toBe(6);
    expect(text.slice(0, r!.tokenStart)).toBe("hello ");
  });

  it("多行文本的 tokenStart", () => {
    const text = "line1\nline2 @cl";
    const r = filterAgentMentions(text, AGENTS);
    expect(text.slice(0, r!.tokenStart)).toBe("line1\nline2 ");
  });
});
