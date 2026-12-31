// chat 任务意图处理。返回 true 表示已接管（调用方不再走 runAgent）。

import { useStore, type Task } from "./store";
import type { TaskIntent, TaskRef } from "./taskIntent";
import { llmExtractTasks } from "./taskClient";
import { isBuiltinProvider } from "./llm";
import { activeProfileProviderId } from "./modelLibrary";
import { isEntitlementError, entitlementFriendlyText } from "./auth";
import { localizeChatError } from "./agentErrors";
import type { ChatOptions } from "./llmClient";
import i18n from "i18next";

function buildOptions(): ChatOptions {
  const s = useStore.getState();
  const builtin = isBuiltinProvider(s.llm.provider);
  // Phase 3 Task 5:库 provider 路由(判定口径见
  // modelLibrary.ts::activeProfileProviderId —— 四个消费点共用,review I4)。
  const providerId = activeProfileProviderId(s);
  return {
    model: s.llm.model,
    reasoningModel: s.llm.reasoningModel,
    thinkingEnabled: s.llm.thinking,
    apiKey: providerId || builtin ? "" : s.llm.apiKey,
    baseUrl: s.llm.baseUrl,
    scrubLevel: s.scrubLevel,
    chatSessionId: s.chatSessionId,
    debugCapture: s.debugCapture,
    useBuiltinChat: builtin,
    maxContextMessages: s.llm.maxContextMessages,
    locale: s.locale ?? "zh-CN",
    providerId,
  };
}

function resolveTaskRef(tasks: Task[], ref: TaskRef): Task | undefined {
  // 标题优先精确匹配(2026-09-21,1b7e8224):by:"index" 的原始文本也可能
  // 恰好是某条标题(如「3」),先按标题命中;命中不了再按可见序号兜底。
  // 序号兜底口径(v46):by:"index" 的序号是**过滤归档后**的可见序号(与
  // list 分支 / TaskPanel 主列表同口径)—— 归档中间一条后按未过滤数组
  // 解析会删错任务(v2.3.4 review B)。title 分支保持全量查找(按标题
  // 命中归档条目无害)。
  const titleText = ref.by === "title" ? ref.title : String(ref.index);
  const byTitle = tasks.find((task) => task.title === titleText);
  if (byTitle) return byTitle;
  if (ref.by === "index") {
    return tasks.filter((task) => !task.archived)[ref.index - 1];
  }
  return undefined;
}

export async function handleTaskIntent(intent: TaskIntent): Promise<boolean> {
  const st = useStore.getState();

  switch (intent.kind) {
    case "extract": {
      const placeholderId = st.pushMessage({
        role: "assistant",
        content: i18n.t("chat:task.extracting"),
        kind: "info",
      });
      try {
        const drafts = await llmExtractTasks(intent.source, buildOptions());
        if (drafts.length === 0) {
          st.updateMessage(placeholderId, {
            kind: "warning",
            content: i18n.t("chat:task.extractEmpty"),
          });
          return true;
        }
        st.updateMessage(placeholderId, {
          kind: undefined,
          content: "",
          taskDraft: { tasks: drafts, status: "pending" },
        });
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        // 2026-09-06:entitlement 门禁类错误(llm_extract_tasks 的登录门 /
        // 内置模型付费门 / token 过期)不把内部格式("entitlement: …(feature=…)")
        // 上屏;文案与 chat 主路径共用同一映射(订阅过期 → 引导切自有模型,
        // 不只推续费)。
        st.updateMessage(placeholderId, {
          kind: "error",
          content: isEntitlementError(e)
            ? entitlementFriendlyText(msg)
            : i18n.t("chat:task.extractFailed", {
                error: localizeChatError(msg, i18n.t),
              }),
        });
      }
      return true;
    }

    case "list": {
      // 任务序号语义(v46):基于**过滤归档后**的可见数组编号,
      // resolveTaskRef 的 by:"index" 分支按同一可见序号解析
      // (update/delete 与列表口径一致)。有文件夹时按组输出:未分组
      // 在前,文件夹按 createdAt 序(taskFolders 本身即插入序)。
      // 归档任务不进列表、不占序号 —— 先过滤再编号,归档后剩余
      // 任务的序号连续(与 TaskPanel 主列表 / LLM 投影同口径)。
      const visible = st.tasks.filter((task) => !task.archived);
      let content: string;
      // v36: 三态图标 —— ✅ 完成 / 🔄 进行中 / ⬜ 待办(completed 优先,
      // store 层已保证两态互斥,这里仍按 completed 先判防御旧数据)。
      const statusIcon = (task: (typeof st.tasks)[number]) =>
        task.completed ? "✅" : task.inProgress ? "🔄" : "⬜";
      if (visible.length === 0) {
        content = i18n.t("chat:task.listEmpty");
      } else if (st.taskFolders.length === 0) {
        content = visible
          .map((task, i) => `${statusIcon(task)} ${i + 1}. ${task.title}`)
          .join("\n");
      } else {
        const line = (task: (typeof st.tasks)[number]) =>
          `${statusIcon(task)} ${visible.indexOf(task) + 1}. ${task.title}`;
        const groups: string[] = [];
        const ungrouped = visible.filter((task) => !task.folderId);
        if (ungrouped.length > 0) {
          groups.push(
            [i18n.t("chat:task.ungrouped"), ...ungrouped.map(line)].join("\n"),
          );
        }
        for (const folder of st.taskFolders) {
          const inFolder = visible.filter((task) => task.folderId === folder.id);
          if (inFolder.length === 0) continue;
          groups.push([`📁 ${folder.name}`, ...inFolder.map(line)].join("\n"));
        }
        // 组间空行分隔,多组时不粘连(ungrouped 组头不带 📁,与文件夹区分)。
        content = groups.join("\n\n");
      }
      st.pushMessage({ role: "assistant", content });
      return true;
    }

    case "add": {
      st.addTasks([intent.title]);
      st.pushMessage({ role: "assistant", content: i18n.t("chat:task.added", { title: intent.title }) });
      return true;
    }

    case "update": {
      const task = resolveTaskRef(st.tasks, intent.ref);
      if (!task) {
        st.pushMessage({ role: "assistant", content: i18n.t("chat:task.notFound") });
        return true;
      }
      const title = intent.newTitle.trim();
      if (!title) {
        st.pushMessage({ role: "assistant", content: i18n.t("chat:task.emptyTitle") });
        return true;
      }
      st.updateTask(task.id, { title });
      st.pushMessage({ role: "assistant", content: i18n.t("chat:task.updated", { title }) });
      return true;
    }

    case "delete": {
      const task = resolveTaskRef(st.tasks, intent.ref);
      if (!task) {
        st.pushMessage({ role: "assistant", content: i18n.t("chat:task.notFound") });
        return true;
      }
      st.deleteTask(task.id);
      st.pushMessage({ role: "assistant", content: i18n.t("chat:task.deleted", { title: task.title }) });
      return true;
    }

    case "clear": {
      const count = st.tasks.length;
      if (count === 0) {
        st.pushMessage({ role: "assistant", content: i18n.t("chat:task.listEmpty") });
        return true;
      }
      st.deleteAllTasks();
      st.pushMessage({ role: "assistant", content: i18n.t("chat:task.cleared", { count }) });
      return true;
    }

    case "none":
      return false;
  }
}
