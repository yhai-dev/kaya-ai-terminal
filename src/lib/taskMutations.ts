// src/lib/taskMutations.ts
//
// 任务清单受控写(2026-10-04):task_list 工具的 task_mutation_requested
// 事件处理器。真相源在前端 store(tasks 切片),Rust 不持有清单状态
// (QueueMutationRequested 先例,见 queueMutations.ts);create 无授权卡
// —— 校验通过即落。校验规则:mutation_id 去重 / 当前桌面会话 /
// action 白名单(目前只有 create)/ title trim 非空且 ≤200 字符 /
// folder 按名字解析(未知 fail-closed)/ 同名未完成条目去重。
// 校验失败一律忽略 + warn 级 app_log(不报错给 LLM,防重试风暴)。

import i18n from "i18next";
import { useStore } from "./store";
import { appendAppLog } from "./tauri";
import { toast } from "./toast";
import { getCurrentTurnConversationId } from "./llmEventListener";
import type { TaskMutationEvt } from "./llmTypes";

// create 的 title 长度上限(字符数,与 Rust task_list.rs 的
// MAX_TASK_TITLE_CHARS 同口径,改动两侧同步)。
const MAX_TASK_TITLE_CHARS = 200;

// 校验失败的统一观测口:fire-and-forget,日志失败绝不阻断事件处理。
function warnIgnored(reason: string, extra?: Record<string, unknown>): void {
  void appendAppLog("tasks", "warn", { event: "mutation_ignored", reason, ...extra }).catch(() => {});
}

// mutation_id 消费:记录已处理 id 防重 —— 同一 mutation 事件重放(重连/
// 镜像扇出)只落一次。容量封顶,先进先出(队列事件短命,500 足够覆盖
// 任何重放窗口)。与 queueMutations 同一规约。
const processedMutationIds = new Set<string>();
function seenMutation(id: string): boolean {
  if (processedMutationIds.has(id)) return true;
  processedMutationIds.add(id);
  if (processedMutationIds.size > 500) {
    const oldest = processedMutationIds.values().next().value;
    if (oldest) processedMutationIds.delete(oldest);
  }
  return false;
}

export async function handleTaskMutation(evt: TaskMutationEvt): Promise<void> {
  if (seenMutation(evt.mutation_id)) {
    warnIgnored("duplicate_mutation", { mutationId: evt.mutation_id });
    return;
  }
  // 只受理桌面当前会话(防 IM/remote 会话的同名事件落桌面清单)
  if (evt.conversation_id !== getCurrentTurnConversationId()) {
    warnIgnored("foreign_conversation", { conversationId: evt.conversation_id });
    return;
  }
  // action 白名单(目前只有 create):未知值 fail-closed。
  if (evt.action !== "create") {
    warnIgnored("unknown_action", { action: evt.action });
    return;
  }
  const title = (evt.title ?? "").trim();
  if (!title) {
    warnIgnored("empty_title");
    return;
  }
  if ([...title].length > MAX_TASK_TITLE_CHARS) {
    warnIgnored("title_too_long", { length: [...title].length });
    return;
  }
  const st = useStore.getState();
  // folder 是文件夹名字(与 task_list 快照投影同口径):按名字解析 id,
  // 找不到 fail-closed(绝不静默落未分组,那是与模型意图不符的写入)。
  let folderId: string | null = null;
  const folderName = evt.folder?.trim();
  if (folderName) {
    const folder = st.taskFolders.find((f) => f.name === folderName);
    if (!folder) {
      warnIgnored("unknown_folder", { folder: folderName });
      return;
    }
    folderId = folder.id;
  }
  // 重名守卫:同名(trim 后)且未完成且未归档的条目已存在则跳过 ——
  // 已完成/已归档的同名条目不挡(清单语义上它们是历史记录)。
  if (st.tasks.some((t) => t.title.trim() === title && !t.completed && !t.archived)) {
    warnIgnored("duplicate_title", { title });
    return;
  }
  st.addTasks([title], folderId);
  toast.info(i18n.t("chat:task.addedByAgent", { title }));
}
