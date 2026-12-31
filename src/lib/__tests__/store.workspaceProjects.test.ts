import { beforeEach, describe, expect, it } from "vitest";
import { useStore } from "../store";

describe("store: persist v69 (workspaceProjects & autoProjectCollapsed)", () => {
  beforeEach(() => {
    useStore.setState({
      workspaceProjects: [],
      autoProjectCollapsed: {},
    });
  });

  it("persist version 为 72，v67 → v72 migrate 补齐默认字段并清洗非法数据", () => {
    const opts = useStore.persist.getOptions();
    expect(opts.version).toBe(72);
    const migrate = opts.migrate!;

    const migrated = migrate({ updateChannel: "beta" }, 67) as unknown as {
      workspaceProjects: unknown[];
      autoProjectCollapsed: Record<string, boolean>;
    };
    expect(migrated.workspaceProjects).toEqual([]);
    expect(migrated.autoProjectCollapsed).toEqual({});

    const sanitized = migrate(
      {
        workspaceProjects: [
          {
            id: "ok-git",
            name: "  Kaya  ",
            kind: "git",
            repoKey: "github.com/org/kaya",
            repoUrl: "https://github.com/org/kaya",
            knownDirs: ["/a", "/a", 123],
            collapsed: true,
            createdAt: 100,
          },
          { id: "bad-git-no-key", name: "Bad", kind: "git", collapsed: false, createdAt: 101 },
          { id: "bad-kind", name: "Bad", kind: "svn", collapsed: false, createdAt: 102 },
        ],
        autoProjectCollapsed: {
          "auto:git:github.com/org/x": true,
          "bad-val": "yes",
        },
      },
      67,
    ) as unknown as {
      workspaceProjects: Array<{ id: string; name: string; knownDirs?: string[] }>;
      autoProjectCollapsed: Record<string, boolean>;
    };

    expect(sanitized.workspaceProjects).toHaveLength(1);
    expect(sanitized.workspaceProjects[0]!.name).toBe("Kaya");
    expect(sanitized.workspaceProjects[0]!.knownDirs).toEqual(["/a"]);
    expect(sanitized.autoProjectCollapsed).toEqual({ "auto:git:github.com/org/x": true });
  });

  it("add / update / remove / toggleCollapsed / recordProjectKnownDir 维护唯一性与容量上限", () => {
    const s = useStore.getState();
    const first = s.addWorkspaceProject({
      name: "Kaya",
      kind: "git",
      repoKey: "github.com/org/kaya",
      repoUrl: "https://github.com/org/kaya",
    });
    expect(first.ok).toBe(true);
    if (!first.ok) return;

    // 重复 repoKey 拒绝
    const dup = useStore.getState().addWorkspaceProject({
      name: "Kaya 2",
      kind: "git",
      repoKey: "github.com/org/kaya",
      repoUrl: "https://github.com/org/kaya",
    });
    expect(dup.ok).toBe(false);

    // 切换折叠
    useStore.getState().toggleWorkspaceProjectCollapsed(first.project.id);
    expect(useStore.getState().workspaceProjects[0]!.collapsed).toBe(true);

    // knownDirs 去重且上限 16
    for (let i = 0; i < 20; i++) {
      useStore.getState().recordProjectKnownDir(first.project.id, `/work/dir-${i}`);
    }
    const dirs = useStore.getState().workspaceProjects[0]!.knownDirs ?? [];
    expect(dirs.length).toBe(16);
    expect(dirs[0]).toBe("/work/dir-19");

    // 更新名称
    const upd = useStore.getState().updateWorkspaceProject(first.project.id, {
      name: "卡亚",
    });
    expect(upd.ok).toBe(true);
    expect(useStore.getState().workspaceProjects[0]!.name).toBe("卡亚");

    // 删除
    useStore.getState().removeWorkspaceProject(first.project.id);
    expect(useStore.getState().workspaceProjects).toEqual([]);
  });

  it("autoProjectCollapsed 超过 128 项时按最旧键裁剪", () => {
    for (let i = 0; i < 140; i++) {
      useStore.getState().toggleAutoProjectCollapsed(`auto:dir:/d/${i}`, true);
    }
    const map = useStore.getState().autoProjectCollapsed;
    expect(Object.keys(map).length).toBe(128);
    expect(map["auto:dir:/d/0"]).toBeUndefined();
    expect(map["auto:dir:/d/139"]).toBe(true);
  });

  it("recordProjectKnownDir({ moveToFront: false }) 幂等且不重排已有目录，且兼容 Windows verbatim 路径去重", () => {
    const added = useStore.getState().addWorkspaceProject({
      name: "Kaya",
      kind: "git",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
    });
    if (!added.ok) throw new Error("add failed");

    useStore.getState().recordProjectKnownDir(added.project.id, "C:\\Users\\alice\\kaya", {
      moveToFront: false,
    });
    useStore.getState().recordProjectKnownDir(added.project.id, "C:\\Users\\alice\\kaya-wt", {
      moveToFront: false,
    });
    const refBefore = useStore.getState().workspaceProjects;

    // 同一目录以 verbatim 形态再次被动记录不得触发重排或新数组引用
    useStore.getState().recordProjectKnownDir(added.project.id, "\\\\?\\C:\\Users\\alice\\kaya", {
      moveToFront: false,
    });
    expect(useStore.getState().workspaceProjects).toBe(refBefore);
    expect(useStore.getState().workspaceProjects[0]!.knownDirs).toEqual([
      "C:\\Users\\alice\\kaya-wt",
      "C:\\Users\\alice\\kaya",
    ]);
  });

  it("同版本 v69 merge 清洗脏 workspaceProjects 与 autoProjectCollapsed", () => {
    const opts = useStore.persist.getOptions();
    const merged = opts.merge!(
      {
        workspaceProjects: [
          {
            id: "ok",
            name: "合法",
            kind: "git",
            repoKey: "github.com/org/ok",
            collapsed: false,
            createdAt: 1,
          },
          { id: "bad", name: "", kind: "git", repoKey: "github.com/org/bad" },
          { id: "dup", name: "重复", kind: "git", repoKey: "github.com/org/ok" },
        ],
        autoProjectCollapsed: {
          "auto:dir:/a": true,
          "auto:dir:/b": "not-bool",
        },
      },
      useStore.getState(),
    );
    expect(merged.workspaceProjects).toHaveLength(1);
    expect(merged.workspaceProjects[0]!.id).toBe("ok");
    expect(merged.autoProjectCollapsed).toEqual({ "auto:dir:/a": true });
  });

  it("syncProjectKnownDirs 在 17+ 活跃目录下收敛到 16 条稳定不动点，不循环驱逐且保留显式启动置顶项", () => {
    const added = useStore.getState().addWorkspaceProject({
      name: "Kaya",
      kind: "git",
      repoKey: "github.com/yunhou/kaya",
      repoUrl: "https://github.com/yunhou/kaya",
      knownDirs: ["/work/explicit-mru"],
    });
    if (!added.ok) throw new Error("add failed");

    // 活跃目录 < 16 时保留显式启动置顶项顺序
    useStore.getState().syncProjectKnownDirs([
      { projectId: added.project.id, activeDirs: ["/work/wt-1", "/work/wt-2"] },
    ]);
    expect(useStore.getState().workspaceProjects[0]!.knownDirs).toEqual([
      "/work/explicit-mru",
      "/work/wt-1",
      "/work/wt-2",
    ]);
    const refAfterSmall = useStore.getState().workspaceProjects;
    useStore.getState().syncProjectKnownDirs([
      { projectId: added.project.id, activeDirs: ["/work/wt-1", "/work/wt-2"] },
    ]);
    expect(useStore.getState().workspaceProjects).toBe(refAfterSmall);

    // 18 个活跃目录：一次同步后稳定在 16 条，重复同步返回同一状态引用，绝不循环驱逐
    const active18 = Array.from({ length: 18 }, (_, i) => `/work/wt-${i + 1}`);
    useStore.getState().syncProjectKnownDirs([
      { projectId: added.project.id, activeDirs: active18 },
    ]);
    const dirsAfter18 = useStore.getState().workspaceProjects[0]!.knownDirs!;
    expect(dirsAfter18).toHaveLength(16);
    const refAfter18 = useStore.getState().workspaceProjects;
    useStore.getState().syncProjectKnownDirs([
      { projectId: added.project.id, activeDirs: active18 },
    ]);
    expect(useStore.getState().workspaceProjects).toBe(refAfter18);
  });

  it("Windows UNC 主机与共享名按大小写折叠去重", () => {
    const first = useStore.getState().addWorkspaceProject({
      name: "UNC Proj",
      kind: "directory",
      directoryPath: "\\\\Server\\Share\\Repo",
    });
    expect(first.ok).toBe(true);
    const dup = useStore.getState().addWorkspaceProject({
      name: "UNC Dup",
      kind: "directory",
      directoryPath: "//server/share/Repo/",
    });
    expect(dup.ok).toBe(false);
  });
});
