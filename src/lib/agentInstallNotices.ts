// 2026-08-21(agent_manage 配套):聊天发起的 agent 安装/更新在
// 「编程 Agent」tab(原 AgentsPanel,2026-10-12 并入设置页)未打开时没有
// 可见进度 —— App boot 处注册的全局轻量监听,
// Done 事件时 toast 成功/失败。Log 事件不 toast(会刷屏);面板打开时的
// 内联进度照旧,toast 是补充而非替代(保持最小实现,不做「面板打开则
// 跳过」的面板状态耦合)。事件 payload 与 src/lib/agents.ts 的 InstallEvent
// 同构(Rust InstallEvent,serde tag = kind)。
import { listen } from "@tauri-apps/api/event";
import i18n from "i18next";
import type { InstallEvent } from "./agents";
import { formatCodexRuntimeError } from "./codexRuntime";
import { toast } from "./toast";
import { useStore } from "./store";

/**
 * 装完 agent 的一次性「要分析一下配置吗?」引导。
 *
 * 一次性语义:**展示即落 persist 标记**(configOptimizePromptDismissed),
 * 重启后不再弹 —— 用户没理它也是一种回答。「不再提示」按钮显式关掉。
 * 点「分析配置」发起 host 回合(LLM 读现状 → 提交提案 → 出建议卡)。
 */
async function promptConfigOptimize(agentId: string, displayName: string): Promise<void> {
  const store = useStore.getState();
  if (store.configOptimizePromptDismissed) return;
  store.setConfigOptimizePromptDismissed(true);
  const { analyzeAgentConfig } = await import("./configOptimize");
  toast.action(
    i18n.t("settings:agents.configOptimize.promptAfterInstall", { agent: displayName }),
    [
      {
        label: i18n.t("settings:agents.configOptimize.analyze"),
        onClick: () => {
          void analyzeAgentConfig(agentId);
        },
      },
      {
        label: i18n.t("settings:agents.configOptimize.promptDismiss"),
        onClick: () => {
          // 显式「不再提示」:标记已落盘(展示时已落,这里是冗余确认 ——
          // 关掉这条引导本身就是「不再问」)。
          useStore.getState().setConfigOptimizePromptDismissed(true);
        },
      },
    ],
    15_000,
  );
}

/** 监听 `agents-install` / `agents-update` / `agents-uninstall` 的 Done 事件并 toast。
 *  返回 unlisten 函数(App boot cleanup 用)。 */
export async function installAgentInstallNotices(): Promise<() => void> {
  const handler =
    (action: "install" | "update" | "uninstall") =>
    (e: { payload: InstallEvent }): void => {
      const evt = e.payload;
      if (evt.kind !== "done") return;
      // 2026-10-06(P1-3):toast 用显示名(Done 携带),不再是裸 agent_id。
      const name = evt.display_name ?? evt.agent_id;
      // 卸载文案单独一组 key(2026-08-27):doneOk/doneFail 只说「安装/更新」。
      const okKey =
        action === "uninstall" ? "chat:agentInstall.doneOkUninstall" : "chat:agentInstall.doneOk";
      const failKey =
        action === "uninstall"
          ? "chat:agentInstall.doneFailUninstall"
          : "chat:agentInstall.doneFail";
      if (evt.success) {
        toast.info(i18n.t(okKey, { agent: name }));
        // 2026-10-21(通用 Agent 配置优化):装完 agent 的一次性引导 ——
        // 「要分析一下配置吗?」。**一次性**:展示即落 persist 标记,不再
        // 弹出(用户明确表达过「不用了」,反复弹是骚扰)。「不再提示」按钮
        // 显式关掉它。
        if (action === "install") {
          void promptConfigOptimize(evt.agent_id, name);
        }
        // W3.4(2026-08-28):装完 detect 不到(npm prefix 不在 PATH)的
        // 警告在全局路径同样不能丢 —— 「编程 Agent」tab 未打开 / chat 发起的
        // 安装也走这里。空串 = prefix 也没查到,给通用文案(与
        // SettingsAgents 的 W3.4 分支同语义,i18n key 复用 settings 段)。
        // 面板打开时这里的 toast 与面板内 toast 会双份 —— 与 info
        // toast 相同的「补充而非替代」既有接受设计(见文件头注释),
        // 刻意不做「面板打开则跳过」的状态耦合(review 2026-08-28 R2M1)。
        if (evt.warning !== null && evt.warning !== undefined) {
          toast.warning(
            evt.warning
              ? i18n.t("settings:agents.installNotOnPath", {
                  agent: name,
                  prefix: evt.warning,
                })
              : i18n.t("settings:agents.installNotDetected", { agent: name }),
          );
        }
        if (evt.codex_chat_error) {
          toast.warning(formatCodexRuntimeError(evt.codex_chat_error, i18n.t));
        }
      } else {
        toast.error(i18n.t(failKey, { agent: name }));
      }
    };
  const unlistens = await Promise.all([
    listen<InstallEvent>("agents-install", handler("install")),
    listen<InstallEvent>("agents-update", handler("update")),
    listen<InstallEvent>("agents-uninstall", handler("uninstall")),
  ]);
  return () => unlistens.forEach((u) => u());
}
