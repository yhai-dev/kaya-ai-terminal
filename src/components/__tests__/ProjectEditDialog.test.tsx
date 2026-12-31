import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

vi.mock("../../lib/tauri", async () => {
  const actual = await vi.importActual<typeof import("../../lib/tauri")>("../../lib/tauri");
  return {
    ...actual,
    gitProjectNormalizeUrl: vi.fn(),
    gitProjectResolve: vi.fn(),
    validateDir: vi.fn(),
  };
});

import { gitProjectNormalizeUrl, gitProjectResolve, validateDir } from "../../lib/tauri";
import { useStore } from "../../lib/store";
import { ProjectEditDialog } from "../ProjectEditDialog";

describe("ProjectEditDialog", () => {
  beforeEach(() => {
    useStore.setState({ workspaceProjects: [], autoProjectCollapsed: {} });
    vi.mocked(gitProjectNormalizeUrl).mockReset();
    vi.mocked(gitProjectResolve).mockReset();
    vi.mocked(validateDir).mockReset();
  });

  it("新建 Git 项目：自动归一化链接、预览 repo_key 并自动预填项目名", async () => {
    vi.mocked(gitProjectNormalizeUrl).mockResolvedValue({
      repo_key: "github.com/yunhou/kaya",
      repo_name: "kaya",
      display_url: "https://github.com/yunhou/kaya",
    });
    const onClose = vi.fn();
    render(<ProjectEditDialog mode="create" onClose={onClose} />);

    const urlInput = screen.getByTestId("project-edit-repo-url");
    await userEvent.type(urlInput, "https://github.com/Yunhou/Kaya.git");
    await userEvent.tab();

    await waitFor(() => {
      expect(screen.getByTestId("project-edit-repo-preview")).toHaveTextContent(
        "github.com/yunhou/kaya",
      );
    });
    expect(screen.getByTestId("project-edit-name")).toHaveValue("kaya");

    await userEvent.click(screen.getByTestId("project-edit-save"));
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));

    const saved = useStore.getState().workspaceProjects;
    expect(saved).toHaveLength(1);
    expect(saved[0]!.kind).toBe("git");
    expect(saved[0]!.name).toBe("kaya");
    expect(saved[0]!.repoKey).toBe("github.com/yunhou/kaya");
  });

  it("新建本地目录项目时若目录已有 Git remote，阻止误存并支持一键切换为 Git 项目", async () => {
    vi.mocked(validateDir).mockResolvedValue({ exists: true, is_dir: true, writable: true });
    vi.mocked(gitProjectResolve).mockResolvedValue({
      "/Users/alice/github/kaya": {
        kind: "git_repo",
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
        top_level: "/Users/alice/github/kaya",
        branch: "main",
      },
    });
    vi.mocked(gitProjectNormalizeUrl).mockResolvedValue({
      repo_key: "github.com/yunhou/kaya",
      repo_name: "kaya",
      display_url: "https://github.com/yunhou/kaya",
    });

    const onClose = vi.fn();
    render(<ProjectEditDialog mode="create" onClose={onClose} />);

    await userEvent.click(screen.getByTestId("project-edit-kind-directory"));
    await userEvent.type(screen.getByTestId("project-edit-name"), "Kaya Dir");
    await userEvent.type(screen.getByTestId("project-edit-dir-path"), "/Users/alice/github/kaya");
    await userEvent.click(screen.getByTestId("project-edit-save"));

    const switchHint = await screen.findByTestId("project-edit-switch-git");
    expect(switchHint).toHaveTextContent("github.com/yunhou/kaya");
    expect(onClose).not.toHaveBeenCalled();
    expect(useStore.getState().workspaceProjects).toHaveLength(0);

    await userEvent.click(screen.getByTestId("project-edit-switch-git-btn"));
    expect(screen.getByTestId("project-edit-repo-url")).toHaveValue(
      "https://github.com/yunhou/kaya",
    );

    await userEvent.click(screen.getByTestId("project-edit-save"));
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(useStore.getState().workspaceProjects[0]!.kind).toBe("git");
  });

  it("重复 repoKey 阻止保存并内联报错；从自动分组保存时继承折叠态", async () => {
    vi.mocked(gitProjectNormalizeUrl).mockResolvedValue({
      repo_key: "github.com/yunhou/kaya",
      repo_name: "kaya",
      display_url: "https://github.com/yunhou/kaya",
    });
    useStore.getState().toggleAutoProjectCollapsed("auto:git:github.com/yunhou/kaya", true);

    const onClose = vi.fn();
    const firstRender = render(
      <ProjectEditDialog
        mode="promote"
        initial={{
          kind: "git",
          name: "kaya",
          repoKey: "github.com/yunhou/kaya",
          repoUrl: "https://github.com/yunhou/kaya",
          autoGroupKey: "auto:git:github.com/yunhou/kaya",
          knownDirs: ["/Users/alice/github/kaya"],
        }}
        onClose={onClose}
      />,
    );

    await userEvent.click(screen.getByTestId("project-edit-save"));
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
    expect(useStore.getState().workspaceProjects[0]!.collapsed).toBe(true);
    expect(useStore.getState().workspaceProjects[0]!.knownDirs).toEqual([
      "/Users/alice/github/kaya",
    ]);
    firstRender.unmount();

    // 再次创建相同 repoKey 报错
    const onClose2 = vi.fn();
    render(<ProjectEditDialog mode="create" onClose={onClose2} />);
    await userEvent.type(screen.getByTestId("project-edit-name"), "Kaya Dup");
    await userEvent.type(
      screen.getByTestId("project-edit-repo-url"),
      "https://github.com/yunhou/kaya",
    );
    await userEvent.click(screen.getByTestId("project-edit-save"));
    expect(await screen.findByTestId("project-edit-error")).toBeVisible();
    expect(onClose2).not.toHaveBeenCalled();
  });

  it("未手改名称时修改 Git URL 会自动刷新名称，且提交中 Escape / cancel 不关闭弹窗", async () => {
    vi.mocked(gitProjectNormalizeUrl)
      .mockResolvedValueOnce({
        repo_key: "github.com/org/first-repo",
        repo_name: "first-repo",
        display_url: "https://github.com/org/first-repo",
      })
      .mockResolvedValueOnce({
        repo_key: "github.com/org/second-repo",
        repo_name: "second-repo",
        display_url: "https://github.com/org/second-repo",
      });

    const onClose = vi.fn();
    render(<ProjectEditDialog mode="create" onClose={onClose} />);
    const urlInput = screen.getByTestId("project-edit-repo-url");
    const nameInput = screen.getByTestId("project-edit-name") as HTMLInputElement;

    await userEvent.type(urlInput, "https://github.com/org/first-repo.git");
    fireEvent.blur(urlInput);
    await waitFor(() => expect(nameInput.value).toBe("first-repo"));

    await userEvent.clear(urlInput);
    await userEvent.type(urlInput, "https://github.com/org/second-repo.git");
    urlInput.blur();
    await waitFor(() => expect(nameInput.value).toBe("second-repo"));

    // 提交阻塞期间，Escape 与 dialog cancel 事件都不得提前关窗
    let resolvePending!: (v: { repo_key: string; repo_name: string; display_url: string }) => void;
    vi.mocked(gitProjectNormalizeUrl).mockImplementationOnce(
      () => new Promise((r) => { resolvePending = r; }),
    );
    await userEvent.click(screen.getByTestId("project-edit-save"));
    expect(screen.getByTestId("project-edit-save")).toBeDisabled();
    fireEvent.keyDown(document, { key: "Escape" });
    fireEvent(screen.getByTestId("project-edit-dialog"), new Event("cancel", { cancelable: true }));
    expect(onClose).not.toHaveBeenCalled();

    resolvePending({
      repo_key: "github.com/org/second-repo",
      repo_name: "second-repo",
      display_url: "https://github.com/org/second-repo",
    });
    await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
  });

  it("目录项目保存遇 Git 解析失败/unavailable 时保守拒绝，且 promote 改仓时不泄露原 knownDirs", async () => {
    vi.mocked(validateDir).mockResolvedValue({ exists: true, is_dir: true, writable: true });

    // 1) 目录项目解析抛错与 unavailable 均 fail-closed，不得保存未规范路径
    vi.mocked(gitProjectResolve)
      .mockRejectedValueOnce(new Error("ipc error"))
      .mockResolvedValueOnce({ "/Users/alice/notes/../escape": { kind: "unavailable" } });

    const onClose1 = vi.fn();
    const r1 = render(<ProjectEditDialog mode="create" onClose={onClose1} />);
    await userEvent.click(screen.getByTestId("project-edit-kind-directory"));
    await userEvent.type(screen.getByTestId("project-edit-name"), "Notes");
    await userEvent.type(
      screen.getByTestId("project-edit-dir-path"),
      "/Users/alice/notes/../escape",
    );
    await userEvent.click(screen.getByTestId("project-edit-save"));
    expect(await screen.findByTestId("project-edit-error")).toBeVisible();
    expect(useStore.getState().workspaceProjects).toHaveLength(0);

    await userEvent.click(screen.getByTestId("project-edit-save"));
    expect(await screen.findByTestId("project-edit-error")).toBeVisible();
    expect(useStore.getState().workspaceProjects).toHaveLength(0);
    expect(onClose1).not.toHaveBeenCalled();
    r1.unmount();

    // 2) promote 模式把仓库链接改到其他仓库时，绝不把原仓库的 knownDirs 带过去
    vi.mocked(gitProjectNormalizeUrl).mockResolvedValue({
      repo_key: "github.com/org/other-repo",
      repo_name: "other-repo",
      display_url: "https://github.com/org/other-repo",
    });
    const onClose2 = vi.fn();
    render(
      <ProjectEditDialog
        mode="promote"
        initial={{
          kind: "git",
          name: "kaya",
          repoKey: "github.com/yunhou/kaya",
          repoUrl: "https://github.com/yunhou/kaya",
          autoGroupKey: "auto:git:github.com/yunhou/kaya",
          knownDirs: ["/Users/alice/github/kaya"],
        }}
        onClose={onClose2}
      />,
    );
    const urlInput = screen.getByTestId("project-edit-repo-url");
    await userEvent.clear(urlInput);
    await userEvent.type(urlInput, "https://github.com/org/other-repo.git");
    await userEvent.click(screen.getByTestId("project-edit-save"));
    await waitFor(() => expect(onClose2).toHaveBeenCalledTimes(1));
    expect(useStore.getState().workspaceProjects[0]!.repoKey).toBe("github.com/org/other-repo");
    expect(useStore.getState().workspaceProjects[0]!.knownDirs).toBeUndefined();
  });

  it("修改 repoUrl 或提交非法 URL 时立即清除旧 normalizedRepo 预览", async () => {
    vi.mocked(gitProjectNormalizeUrl)
      .mockResolvedValueOnce({
        repo_key: "github.com/yunhou/kaya",
        repo_name: "kaya",
        display_url: "https://github.com/yunhou/kaya",
      })
      .mockResolvedValueOnce(null as never);

    render(<ProjectEditDialog mode="create" onClose={vi.fn()} />);
    const urlInput = screen.getByTestId("project-edit-repo-url");
    await userEvent.type(urlInput, "https://github.com/yunhou/kaya.git");
    await userEvent.tab();
    expect(await screen.findByTestId("project-edit-repo-preview")).toHaveTextContent(
      "github.com/yunhou/kaya",
    );

    // 修改输入即刻清除旧预览，提交失败后也不得残留预览
    await userEvent.clear(urlInput);
    await userEvent.type(urlInput, "not-a-valid-repo");
    expect(screen.queryByTestId("project-edit-repo-preview")).toBeNull();
    await userEvent.click(screen.getByTestId("project-edit-save"));
    expect(await screen.findByTestId("project-edit-error")).toBeVisible();
    expect(screen.queryByTestId("project-edit-repo-preview")).toBeNull();
  });
});
