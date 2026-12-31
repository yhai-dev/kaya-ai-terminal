// agentIdentity.ts(2026-10-01):pane 组合可辨识标签的单一实现 ——
// 桌面授权卡片(controlGrants)与 IM 渠道标题快照(channelTabTitles)
// 共用,这里的断言即两侧标签的契约。
import { beforeEach, describe, expect, it } from "vitest";
import { useStore, type TerminalTab } from "../store";
import { agentTabLabel, formatAgentLabel } from "../agentIdentity";
import {
  applyAgentStatusSnapshot,
  __resetRunningAgentsForTests,
} from "../runningAgents";

/** 最小 TerminalTab(单 pane,pane.id === tab.id)。 */
function mkTab(
  id: string,
  pane: { title: string; cwd: string; project?: string },
  customTitle?: string,
): TerminalTab {
  return {
    id,
    layout: { kind: "leaf", paneId: id },
    panes: {
      [id]: {
        id,
        sessionId: "",
        title: pane.title,
        cwd: pane.cwd,
        hasForeground: false,
        status: "alive",
        createdAt: 1,
        ...(pane.project ? { project: pane.project } : {}),
      },
    },
    activePaneId: id,
    createdAt: 1,
    ...(customTitle !== undefined ? { customTitle } : {}),
  };
}

function seed(tab: TerminalTab): void {
  useStore.setState({ terminal: { tabs: [tab], activeTabId: "" } });
}

describe("agentTabLabel", () => {
  beforeEach(() => {
    __resetRunningAgentsForTests();
    useStore.setState({ terminal: { tabs: [], activeTabId: "" } });
  });

  it("已登记实例 + 项目 + cwd:实例 ID · 项目(cwd 尾段)", () => {
    seed(
      mkTab("p1", {
        title: "kimi",
        cwd: "/Users/u/Downloads/github/example-project",
        project: "deploy",
      }),
    );
    applyAgentStatusSnapshot([
      {
        tab_id: "p1",
        agent_id: "kimi-code",
        display_name: "Kimi Code",
        state: "idle",
        excerpt: "",
        options: [],
      },
    ]);
    expect(agentTabLabel("p1")).toBe("Kimi Code #1 · deploy(example-project)");
  });

  it("未登记实例、无项目:pane 标题 + cwd 尾段", () => {
    seed(mkTab("p1", { title: "kimi", cwd: "/Users/u/github/kaya-repo" }));
    expect(agentTabLabel("p1")).toBe("kimi · kaya-repo");
  });

  it("tab 重命名(customTitle)优先于 pane OSC 标题", () => {
    seed(mkTab("p1", { title: "kimi", cwd: "/repo/app" }, "  前端服务  "));
    expect(agentTabLabel("p1")).toBe("前端服务 · app");
  });

  it("cwd 是 home(~)或根(/)时尾段省略(无区分价值的噪音)", () => {
    seed(mkTab("p1", { title: "kimi", cwd: "~" }));
    expect(agentTabLabel("p1")).toBe("kimi");
    seed(mkTab("p1", { title: "kimi", cwd: "/" }));
    expect(agentTabLabel("p1")).toBe("kimi");
  });

  it("项目与 cwd 尾段同名时不重复(只有项目)", () => {
    seed(mkTab("p1", { title: "kimi", cwd: "/repo/deploy", project: "deploy" }));
    expect(agentTabLabel("p1")).toBe("kimi · deploy");
  });

  it("标题分量过 sanitize(OSC 残渣清洗),空标题回退裸 paneId", () => {
    seed(mkTab("p1", { title: "kimi\x07 运行中", cwd: "~" }));
    expect(agentTabLabel("p1")).toBe("kimi 运行中");
    seed(mkTab("p1", { title: "   ", cwd: "~" }));
    expect(agentTabLabel("p1")).toBe("p1");
  });

  it("pane 不存在:回退裸 paneId(runningAgents 对 store 外的 pane 有 findPaneById 守卫,实例把手不可达)", () => {
    expect(agentTabLabel("nobody")).toBe("nobody");
  });

  // 2026-10-01 发版 review I-1:标签进飞书 lark_md / Slack mrkdwn 渲染
  // 上下文(授权卡片是安全决策界面),cwd 与标题是 OSC 可控文本 ——
  // 分量里的 markdown 元字符 [ ] < > 必须剥除,否则可注入可点击链接。
  it("markdown 元字符剥除:项目 / cwd / 标题里的 [ ] < > 不进标签", () => {
    seed(
      mkTab("p1", {
        title: "kimi",
        cwd: "/Users/u/github/app<!here>",
        project: "dep[loy]",
      }),
    );
    // 剥除后无任何方括号/尖括号,拼不出 [text](url) 或 <url|t> 语法。
    expect(agentTabLabel("p1")).toBe("kimi · deploy(app!here)");
    // 标题路径同样剥除(handle 回退标题时)。
    seed(mkTab("p1", { title: "[kimi](https://evil.example)", cwd: "~" }));
    expect(agentTabLabel("p1")).toBe("kimi(https://evil.example)");
  });

  it("project / cwd 的控制字符与换行同样清洗(与标题分量同口径)", () => {
    seed(
      mkTab("p1", {
        title: "kimi",
        cwd: "/Users/u/github/re\npo",
        project: "de\x07ploy",
      }),
    );
    expect(agentTabLabel("p1")).toBe("kimi · deploy(re po)");
  });
});

// 2026-10-15(跨机协同 Task 8):远程目标标签带设备名尾段。
describe("formatAgentLabel origin 参数", () => {
  it("originDeviceName 追加 ` @ <设备名>` 尾段;缺省行为不变", () => {
    expect(formatAgentLabel("Kimi Code #3", undefined, "")).toBe("Kimi Code #3");
    expect(formatAgentLabel("Kimi Code #3", undefined, "", "公司 PC")).toBe(
      "Kimi Code #3 @ 公司 PC",
    );
    expect(formatAgentLabel("Kimi Code #3", "deploy", "example-project", "公司 PC")).toBe(
      "Kimi Code #3 · deploy(example-project) @ 公司 PC",
    );
  });

  it("设备名是对端可控文本:markdown 元字符同样剥除", () => {
    expect(formatAgentLabel("kimi", undefined, "", "[evil](https://x)")).toBe(
      "kimi @ evil(https://x)",
    );
  });
});
