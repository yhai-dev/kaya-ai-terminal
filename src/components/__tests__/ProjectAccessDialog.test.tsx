// 阶段二项目能力接入对话框(2026-11-02)。
//
// 覆盖口径:
// - 只由本地实例入口打开;远程实例无入口(在 AgentsSidebar 测试之外
//   单独锁定);
// - 加载成功后展示项目根、标准用户根、快照状态;
// - 接入携带 project + grant revision;旧 revision 冲突可见、不静默;
// - 实例已换(agent_id 不符)时禁止操作;
// - 撤回只作用于当前 (project, agent)。
import { describe, it, expect, beforeEach, vi } from "vitest";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

vi.mock("../../lib/tauri", () => ({
  agentRuntimeInstanceGet: vi.fn(),
}));

vi.mock("../../lib/coordination", () => ({
  coordinationProjectAccessGet: vi.fn(),
  coordinationProjectEnroll: vi.fn(),
  coordinationProjectRefresh: vi.fn(),
  coordinationProjectRevoke: vi.fn(),
}));

import { agentRuntimeInstanceGet } from "../../lib/tauri";
import {
  coordinationProjectAccessGet,
  coordinationProjectEnroll,
  coordinationProjectRefresh,
  coordinationProjectRevoke,
  type CoordinationProjectAccessView,
} from "../../lib/coordination";
import { ProjectAccessDialog } from "../ProjectAccessDialog";
import type {
  CapabilityDefinition,
  CapabilityKind,
} from "../../lib/coordinationTypes";

const mockedInstance = vi.mocked(agentRuntimeInstanceGet);

const accessView = (
  overrides: Partial<CoordinationProjectAccessView> = {},
): CoordinationProjectAccessView => ({
  project: {
    project_id: "prj-1",
    device_id: "device-1",
    canonical_root: "/Users/u/project",
    kind: "repository",
    parent_id: null,
    aliases: [],
    enrollment: "metadata_only",
    revision: 1,
  },
  grant: null,
  snapshot: null,
  standard_user_roots: [
    { root_id: "claude-config", path: "/Users/u/.claude", kind: "directory" },
  ],
  ...overrides,
});

describe("ProjectAccessDialog", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockedInstance.mockResolvedValue({
      tab_id: "pane-1",
      agent_id: "claude-code",
      generation: "42:1700000000",
    });
  });

  it("loads and shows the project root and standard user roots", async () => {
    vi.mocked(coordinationProjectAccessGet).mockResolvedValue(accessView());
    render(
      <ProjectAccessDialog
        paneId="pane-1"
        agentId="claude-code"
        instanceId="Claude #1"
        onClose={() => {}}
      />,
    );
    expect(await screen.findByTestId("project-access-root")).toHaveTextContent(
      "/Users/u/project",
    );
    expect(screen.getByTestId("project-access-user-roots")).toHaveTextContent(
      "/Users/u/.claude",
    );
    expect(screen.getByTestId("project-access-snapshot")).toHaveTextContent("尚未扫描");
  });

  it("enrolls with both revisions and the selected scopes", async () => {
    vi.mocked(coordinationProjectAccessGet).mockResolvedValue(accessView());
    vi.mocked(coordinationProjectEnroll).mockResolvedValue(
      accessView({
        project: { ...accessView().project, enrollment: "enrolled", revision: 2 },
        grant: {
          project_id: "prj-1",
          agent_id: "claude-code",
          include_user_config: true,
          user_roots: [],
          extra_roots: [],
          granted_at: "2026-11-02T00:00:00Z",
          revision: 1,
        },
      }),
    );
    render(
      <ProjectAccessDialog
        paneId="pane-1"
        agentId="claude-code"
        instanceId="Claude #1"
        onClose={() => {}}
      />,
    );
    await userEvent.click(await screen.findByTestId("project-access-include-user"));
    await userEvent.type(
      screen.getByTestId("project-access-extra-roots"),
      "/Users/u/extra\n",
    );
    await userEvent.click(screen.getByTestId("project-access-enroll"));
    await waitFor(() =>
      expect(coordinationProjectEnroll).toHaveBeenCalledWith({
        tab_id: "pane-1",
        agent_id: "claude-code",
        generation: "42:1700000000",
        expected_project_revision: 1,
        expected_grant_revision: null,
        include_user_config: true,
        extra_roots: ["/Users/u/extra"],
      }),
    );
    expect(await screen.findByTestId("project-access-refresh")).toBeInTheDocument();
  });

  it("shows a revision conflict instead of silently overwriting", async () => {
    vi.mocked(coordinationProjectAccessGet).mockResolvedValue(accessView());
    vi.mocked(coordinationProjectEnroll).mockRejectedValue(
      new Error("project_revision_conflict"),
    );
    render(
      <ProjectAccessDialog
        paneId="pane-1"
        agentId="claude-code"
        instanceId="Claude #1"
        onClose={() => {}}
      />,
    );
    await userEvent.click(await screen.findByTestId("project-access-enroll"));
    expect(await screen.findByTestId("project-access-action-error")).toHaveTextContent(
      "项目或授权已被更新",
    );
  });

  it("blocks actions when the pane now runs another agent", async () => {
    mockedInstance.mockResolvedValue({
      tab_id: "pane-1",
      agent_id: "kimi-code",
      generation: "43:1700000001",
    });
    render(
      <ProjectAccessDialog
        paneId="pane-1"
        agentId="claude-code"
        instanceId="Claude #1"
        onClose={() => {}}
      />,
    );
    expect(await screen.findByTestId("project-access-invalid")).toBeInTheDocument();
    expect(screen.queryByTestId("project-access-enroll")).toBeNull();
    expect(coordinationProjectAccessGet).not.toHaveBeenCalled();
  });

  it("renders the four capability kinds and declared scalars from a snapshot", async () => {
    const definition = (
      id: string,
      kind: CapabilityKind,
      name: string,
    ): CapabilityDefinition => ({
      definition_id: id,
      agent_id: "claude-code",
      project_id: "prj-1",
      kind,
      name,
      scope: "project",
      invocation: "automatic",
      enabled: true,
      restrictions: { actions: ["read"], model_capabilities: [], unknown: false },
      source: { root_id: "project", relative_path: `.claude/${name}`, content_hash: "b".repeat(64) },
      observed_at: "2026-11-02T00:00:00Z",
      conflict: null,
    });
    vi.mocked(coordinationProjectAccessGet).mockResolvedValue(
      accessView({
        snapshot: {
          project_id: "prj-1",
          agent_id: "claude-code",
          revision: 1,
          content_hash: "c".repeat(64),
          definitions: [
            definition("d1", "skill", "review"),
            definition("d2", "subagent", "planner"),
            definition("d3", "mcp", "github"),
            definition("d4", "rule", "AGENTS"),
          ],
          declared: {
            fields: {
              model: {
                value: "declared-model",
                source: "project:.claude/settings.json",
                observed_at: "2026-11-02T00:00:00Z",
                generation: null,
                confidence: "declared",
                stale_after: null,
              },
            },
            profiles: {},
            coverage: [],
          },
          edges: [],
          observed_at: "2026-11-02T00:00:00Z",
          stale_after: "2999-01-01T00:00:00Z",
          last_attempt_at: "2026-11-02T00:00:00Z",
          state: "ready",
          diagnostics: [{ code: "extra_root_not_authorized", source: null }],
        },
      }),
    );
    render(
      <ProjectAccessDialog
        paneId="pane-1"
        agentId="claude-code"
        instanceId="Claude #1"
        onClose={() => {}}
      />,
    );
    const definitions = await screen.findByTestId("project-access-definitions");
    for (const name of ["review", "planner", "github", "AGENTS"]) {
      expect(definitions).toHaveTextContent(name);
    }
    expect(screen.getByTestId("project-access-declared")).toHaveTextContent(
      "declared-model",
    );
    expect(screen.getByTestId("project-access-diagnostics")).toHaveTextContent(
      "extra_root_not_authorized",
    );
  });

  it("refresh and revoke reuse the current grant revision", async () => {
    const granted = accessView({
      project: { ...accessView().project, enrollment: "enrolled", revision: 2 },
      grant: {
        project_id: "prj-1",
        agent_id: "claude-code",
        include_user_config: false,
        user_roots: [],
        extra_roots: [],
        granted_at: "2026-11-02T00:00:00Z",
        revision: 4,
      },
    });
    vi.mocked(coordinationProjectAccessGet).mockResolvedValue(granted);
    vi.mocked(coordinationProjectRefresh).mockResolvedValue(granted);
    vi.mocked(coordinationProjectRevoke).mockResolvedValue(
      accessView({ project: { ...accessView().project, revision: 3 } }),
    );
    render(
      <ProjectAccessDialog
        paneId="pane-1"
        agentId="claude-code"
        instanceId="Claude #1"
        onClose={() => {}}
      />,
    );
    await userEvent.click(await screen.findByTestId("project-access-refresh"));
    await waitFor(() =>
      expect(coordinationProjectRefresh).toHaveBeenCalledWith({
        project_id: "prj-1",
        agent_id: "claude-code",
        expected_project_revision: 2,
        expected_grant_revision: 4,
      }),
    );
    await userEvent.click(screen.getByTestId("project-access-revoke"));
    await waitFor(() =>
      expect(coordinationProjectRevoke).toHaveBeenCalledWith({
        project_id: "prj-1",
        agent_id: "claude-code",
        expected_project_revision: 2,
        expected_grant_revision: 4,
      }),
    );
  });

  it("drops an action result that lands after the pane changed", async () => {
    vi.mocked(coordinationProjectAccessGet).mockResolvedValue(accessView());
    let resolveEnroll: (view: CoordinationProjectAccessView) => void = () => {};
    vi.mocked(coordinationProjectEnroll).mockImplementation(
      () =>
        new Promise<CoordinationProjectAccessView>((resolve) => {
          resolveEnroll = resolve;
        }),
    );
    const { rerender } = render(
      <ProjectAccessDialog
        paneId="pane-1"
        agentId="claude-code"
        instanceId="Claude #1"
        onClose={() => {}}
      />,
    );
    await userEvent.click(await screen.findByTestId("project-access-enroll"));
    rerender(
      <ProjectAccessDialog
        paneId="pane-2"
        agentId="claude-code"
        instanceId="Claude #2"
        onClose={() => {}}
      />,
    );
    await act(async () => {
      resolveEnroll(
        accessView({
          project: {
            ...accessView().project,
            canonical_root: "/Users/u/stale",
            revision: 9,
          },
        }),
      );
    });
    expect(screen.getByTestId("project-access-root")).toHaveTextContent(
      "/Users/u/project",
    );
    expect(screen.queryByText("/Users/u/stale")).toBeNull();
  });
});
