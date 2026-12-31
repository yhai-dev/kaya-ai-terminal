import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { useStore, type Task, type TaskFolder } from "../lib/store";
import { askConfirm } from "../lib/confirmDialog";
import { useOptionalAppNavigation, useScopedDraft } from "./AppNavigation";

function TaskRow({ task }: { task: Task }) {
  const { t } = useTranslation("common");
  const updateTask = useStore((s) => s.updateTask);
  const deleteTask = useStore((s) => s.deleteTask);
  const toggleTask = useStore((s) => s.toggleTask);
  const toggleTaskInProgress = useStore((s) => s.toggleTaskInProgress);
  const toggleTaskArchived = useStore((s) => s.toggleTaskArchived);
  const taskFolders = useStore((s) => s.taskFolders);
  const moveTaskToFolder = useStore((s) => s.moveTaskToFolder);
  const [editing, setEditing] = useState(false);
  const [text, setText] = useState(task.title);

  const commit = () => {
    const title = text.trim();
    if (title && title !== task.title) updateTask(task.id, { title });
    setEditing(false);
  };

  // v46 归档行:只留标题 + 恢复/删除 —— 勾选、进行中、编辑、分组
  // 操作对不可见的归档任务没有意义;folderId 在 store 里原样保留,
  // 恢复后落回原分组。
  if (task.archived) {
    return (
      <li className="task-panel-item task-panel-item--archived">
        <span className="task-panel-item-title" title={task.title}>
          {task.title}
        </span>
        <div className="task-panel-item-actions">
          <button
            className="ghost-btn task-panel-item-unarchive"
            onClick={() => toggleTaskArchived(task.id)}
            aria-label={t("taskPanel.unarchive")}
            title={t("taskPanel.unarchive")}
            data-testid="task-unarchive"
          >
            ↩
          </button>
          <button
            className="ghost-btn task-panel-item-delete"
            onClick={() => deleteTask(task.id)}
            aria-label={t("taskPanel.deleteLabel")}
            data-testid="task-delete"
          >
            🗑
          </button>
        </div>
      </li>
    );
  }

  return (
    <li
      className={`task-panel-item${task.completed ? " task-panel-item--done" : ""}${
        task.inProgress && !task.completed ? " task-panel-item--in-progress" : ""
      }${editing ? " task-panel-item--editing" : ""}`}
    >
      <input
        type="checkbox"
        checked={task.completed}
        onChange={() => toggleTask(task.id)}
        aria-label={t("taskPanel.toggleLabel")}
        data-testid="task-toggle"
      />
      {!task.completed && (
        <button
          className="ghost-btn task-panel-item-progress"
          onClick={() => toggleTaskInProgress(task.id)}
          aria-label={t("taskPanel.inProgressLabel")}
          aria-pressed={task.inProgress === true}
          title={t("taskPanel.inProgressLabel")}
          data-testid="task-in-progress"
        >
          {task.inProgress ? "⏸" : "▶"}
        </button>
      )}
      {task.inProgress && !task.completed && (
        <span className="task-panel-item-badge" data-testid="task-in-progress-badge">
          {t("taskPanel.inProgressBadge")}
        </span>
      )}
      {editing ? (
        <input
          className="task-panel-edit-input"
          value={text}
          autoFocus
          onChange={(e) => setText(e.target.value)}
          onBlur={commit}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return;
            if (e.key === "Enter") {
              commit();
            }
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopPropagation();
              setText(task.title);
              setEditing(false);
            }
          }}
          data-local-escape
          data-testid="task-edit-input"
        />
      ) : (
        <span
          className="task-panel-item-title"
          // 超过 2 行被 line-clamp 截断时,原生 tooltip 展示完整标题。
          title={task.title}
          onDoubleClick={() => { setEditing(true); setText(task.title); }}
        >
          {task.title}
        </span>
      )}
      {/* 操作区绝对定位悬浮在行右侧,不占布局空间,把宽度让给标题/输入框;
          编辑态由 CSS 整体隐藏。 */}
      <div className="task-panel-item-actions">
        {taskFolders.length > 0 && (
          <select
            className="task-panel-item-move"
            value={task.folderId ?? ""}
            onChange={(e) => moveTaskToFolder(task.id, e.target.value || null)}
            aria-label={t("taskPanel.moveToFolder")}
            data-testid="task-move"
          >
            <option value="">{t("taskPanel.ungrouped")}</option>
            {taskFolders.map((f) => (
              <option key={f.id} value={f.id}>{f.name}</option>
            ))}
          </select>
        )}
        <button
          className="ghost-btn task-panel-item-edit"
          onClick={() => { setEditing(true); setText(task.title); }}
          aria-label={t("taskPanel.editLabel")}
          data-testid="task-edit"
        >
          ✎
        </button>
        <button
          className="ghost-btn task-panel-item-archive"
          onClick={() => toggleTaskArchived(task.id)}
          aria-label={t("taskPanel.archive")}
          title={t("taskPanel.archive")}
          data-testid="task-archive"
        >
          📥
        </button>
        <button
          className="ghost-btn task-panel-item-delete"
          onClick={() => deleteTask(task.id)}
          aria-label={t("taskPanel.deleteLabel")}
          data-testid="task-delete"
        >
          🗑
        </button>
      </div>
    </li>
  );
}

function FolderBlock({
  folder,
  tasks,
}: {
  folder: TaskFolder;
  tasks: Task[];
}) {
  const { t } = useTranslation("common");
  const toggleFolderCollapsed = useStore((s) => s.toggleFolderCollapsed);
  const renameFolder = useStore((s) => s.renameFolder);
  const deleteFolder = useStore((s) => s.deleteFolder);
  const [editing, setEditing] = useState(false);
  const [text, setText] = useState(folder.name);

  const commitRename = () => {
    const name = text.trim();
    if (name && name !== folder.name) renameFolder(folder.id, name);
    setEditing(false);
  };

  const onDelete = async () => {
    // 有任务时需确认;删除不级联,组内任务移回未分组(store 侧保证)。
    if (tasks.length > 0) {
      const ok = await askConfirm({
        message: t("taskPanel.deleteFolderConfirm", { name: folder.name, count: tasks.length }),
      });
      if (!ok) return;
    }
    deleteFolder(folder.id);
  };

  return (
    <div className="task-panel-folder" data-testid={`task-folder-${folder.id}`}>
      <div
        className="task-panel-folder-header"
        onClick={() => toggleFolderCollapsed(folder.id)}
        data-testid="task-folder-header"
      >
        <span className="task-panel-folder-arrow">{folder.collapsed ? "▸" : "▾"}</span>
        {editing ? (
          <input
            className="task-panel-edit-input task-panel-folder-edit-input"
            value={text}
            autoFocus
            onClick={(e) => e.stopPropagation()}
            onChange={(e) => setText(e.target.value)}
            onBlur={commitRename}
            onKeyDown={(e) => {
              if (e.nativeEvent.isComposing || e.keyCode === 229) return;
              if (e.key === "Enter") {
                commitRename();
              }
              if (e.key === "Escape") {
                e.preventDefault();
                e.stopPropagation();
                setText(folder.name);
                setEditing(false);
              }
            }}
            data-local-escape
            data-testid="task-folder-rename-input"
          />
        ) : (
          <span className="task-panel-folder-name">{folder.name}</span>
        )}
        <span className="task-panel-folder-count" data-testid="task-folder-count">
          {t("taskPanel.count", { count: tasks.length })}
        </span>
        <button
          className="ghost-btn task-panel-folder-edit"
          onClick={(e) => { e.stopPropagation(); setEditing(true); setText(folder.name); }}
          aria-label={t("taskPanel.renameFolderLabel")}
          data-testid="task-folder-rename"
        >
          ✎
        </button>
        <button
          className="ghost-btn task-panel-folder-delete"
          onClick={(e) => { e.stopPropagation(); void onDelete(); }}
          aria-label={t("taskPanel.deleteFolderLabel")}
          data-testid="task-folder-delete"
        >
          🗑
        </button>
      </div>
      {!folder.collapsed && (
        <ul className="task-panel-folder-list">
          {tasks.map((task) => (
            <TaskRow key={task.id} task={task} />
          ))}
        </ul>
      )}
    </div>
  );
}

// 2026-08-20:展示排序 —— 进行中 > 未开始 > 已完成;同档位保持
// 原有顺序(stable sort)。只影响渲染,不动 store 里的持久化顺序。
function sortTasksForDisplay(list: Task[]): Task[] {
  const rank = (task: Task) => (task.completed ? 2 : task.inProgress ? 0 : 1);
  return [...list].sort((a, b) => rank(a) - rank(b));
}

export function TaskPanel({ presentation = "panel" }: { presentation?: "panel" | "page" }) {
  const { t } = useTranslation("common");
  const tasks = useStore((s) => s.tasks);
  const taskFolders = useStore((s) => s.taskFolders);
  const addTasks = useStore((s) => s.addTasks);
  const addFolder = useStore((s) => s.addFolder);
  const open = useStore((s) => s.taskPanelOpen);
  const setOpen = useStore((s) => s.setTaskPanelOpen);
  const navigation = useOptionalAppNavigation();
  const [draft, setDraft] = useState("");
  // 分组过滤器:"all" 全部 / "" 未分组 / 具体 folder id;同时兼作
  // 新建任务的目标分组("all" 与 "" 都落到未分组)。2026-08-20:
  // 用户把这个位置的控件当过滤器用却「不生效」——它原本只是新建
  // 任务的目标分组,改成真过滤,一个控件两种用途。
  const [folderFilter, setFolderFilter] = useState("all");
  // 「新建文件夹」行内输入框开关 + 草稿。
  const [folderDraftOpen, setFolderDraftOpen] = useState(false);
  const [folderDraft, setFolderDraft] = useState("");
  // v46:「已归档」section 折叠态 —— 组件局部 useState,不持久化
  // (归档是次要视图,默认收起;FolderBlock 的 collapsed 才随 store 持久化)。
  const [archivedCollapsed, setArchivedCollapsed] = useState(true);
  useScopedDraft({
    id: "tasks:new", label: t("taskPanel.title"), isDirty: () => draft !== "",
    isSaving: () => false, discard: () => setDraft(""),
  });
  useScopedDraft({
    id: "tasks:folder", label: t("taskPanel.newFolder"), isDirty: () => folderDraft !== "",
    isSaving: () => false, discard: () => setFolderDraft(""),
  });
  const close = async () => {
    if (!navigation || await navigation.confirmLeave()) setOpen(false);
  };
  const closeFolderDraft = async () => {
    if (navigation && !await navigation.confirmLeave()) return;
    setFolderDraft("");
    setFolderDraftOpen(false);
  };

  useEffect(() => {
    if (!open || presentation === "page") return;
    const onKey = (e: KeyboardEvent) => {
      const target = e.target;
      if (target instanceof HTMLElement && target.classList.contains("task-panel-edit-input")) {
        return;
      }
      // 文件夹新建输入框自己消费 Escape(关输入框),不关整个面板。
      if (target instanceof HTMLElement && target.classList.contains("task-panel-folder-input")) {
        return;
      }
      if (e.key === "Escape") void close();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [open, presentation, navigation, setOpen]);

  // review 2026-08-19/2026-08-20:folderFilter 是组件局部 state,选中的
  // 文件夹被删除后会留下死 id。这里派生出 effectiveFolderFilter:
  // 悬空 id 一律回落「全部」,渲染与 select 显示都只认派生值 ——
  // 不依赖 effect 事后归位,从根上消除删除瞬间的一帧空白与错位。
  // (store 层对悬空 id 的防御仍然保留,双保险。)
  const effectiveFolderFilter =
    folderFilter !== "all" && folderFilter !== "" &&
    !taskFolders.some((f) => f.id === folderFilter)
      ? "all"
      : folderFilter;

  if (!open && presentation !== "page") return null;

  const submitAdd = () => {
    if (!draft.trim()) return;
    // 「全部」/「未分组」视图下新建落到未分组;具体文件夹视图下落进该组。
    const targetFolderId = effectiveFolderFilter === "all" || effectiveFolderFilter === "" ? null : effectiveFolderFilter;
    addTasks([draft.trim()], targetFolderId);
    setDraft("");
  };

  const submitFolder = () => {
    if (!folderDraft.trim()) return;
    addFolder(folderDraft.trim());
    setFolderDraft("");
    setFolderDraftOpen(false);
  };

  // 未分组区:过滤为全部/未分组时,有未分组任务或没有任何文件夹才显示。
  // v46:主列表一律不含归档任务(归档集中在底部「已归档」section)。
  const activeTasks = tasks.filter((task) => !task.archived);
  const archivedTasks = tasks.filter((task) => task.archived);
  const ungroupedTasks = sortTasksForDisplay(activeTasks.filter((task) => !task.folderId));
  const showUngrouped =
    (effectiveFolderFilter === "all" || effectiveFolderFilter === "") &&
    (ungroupedTasks.length > 0 || taskFolders.length === 0);
  // 过滤为具体文件夹时只渲染该组;「未分组」过滤下不渲染任何文件夹块。
  const visibleFolders =
    effectiveFolderFilter === "all"
      ? taskFolders
      : effectiveFolderFilter === ""
        ? []
        : taskFolders.filter((f) => f.id === effectiveFolderFilter);
  // 过滤结果为空(如「未分组」视图下没有未分组任务)时,按空态处理,
  // 避免面板主体一片空白让人以为坏了。
  const filteredEmpty = visibleFolders.length === 0 && !showUngrouped;

  return (
    <>
      {presentation === "panel" && <div
        className="task-panel-backdrop"
        onClick={() => void close()}
        data-testid="task-panel-backdrop"
      />}
      <div className={`task-panel${presentation === "page" ? " task-panel--page" : ""}`} data-testid="task-panel">
      <div className="task-panel-header">
        <span className="task-panel-title">{t("taskPanel.title")}</span>
        <span className="task-panel-count" data-testid="task-panel-count">
          {/* v46:header 总数只算未归档(归档任务在底部 section 单独计数)。 */}
          {t("taskPanel.count", { count: activeTasks.length })}
        </span>
        {presentation === "panel" && <button
          className="ghost-btn task-panel-close"
          onClick={() => void close()}
          aria-label={t("taskPanel.close")}
          data-testid="task-panel-close"
        >
          ×
        </button>}
      </div>
      <div className="task-panel-add-row">
        {taskFolders.length > 0 && (
          <select
            className="task-panel-folder-select"
            value={effectiveFolderFilter}
            onChange={(e) => setFolderFilter(e.target.value)}
            aria-label={t("taskPanel.filterFolder")}
            data-testid="task-panel-folder-select"
          >
            <option value="all">{t("taskPanel.all")}</option>
            <option value="">{t("taskPanel.ungrouped")}</option>
            {taskFolders.map((f) => (
              <option key={f.id} value={f.id}>{f.name}</option>
            ))}
          </select>
        )}
        <input
          className="task-panel-add"
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              // IME 合成中的 Enter(选候选字)不算提交 —— 与 Composer.tsx 一致。
              const ne = e.nativeEvent as KeyboardEvent;
              if (ne.isComposing || ne.keyCode === 229) return;
              e.preventDefault();
              submitAdd();
            }
          }}
          placeholder={t("taskPanel.addPlaceholder")}
          aria-label={t("taskPanel.addPlaceholder")}
          data-testid="task-panel-add-input"
        />
        <button
          className="ghost-btn task-panel-new-folder"
          onClick={() => {
            if (folderDraftOpen) void closeFolderDraft();
            else setFolderDraftOpen(true);
          }}
          aria-label={t("taskPanel.newFolder")}
          data-testid="task-panel-new-folder"
        >
          📁+
        </button>
      </div>
      {folderDraftOpen && (
        <input
          className="task-panel-add task-panel-folder-input"
          value={folderDraft}
          autoFocus
          onChange={(e) => setFolderDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || e.keyCode === 229) return;
            if (e.key === "Enter") {
              e.preventDefault();
              submitFolder();
            }
            if (e.key === "Escape") {
              e.preventDefault();
              e.stopPropagation();
              void closeFolderDraft();
            }
          }}
          data-local-escape
          placeholder={t("taskPanel.folderNamePlaceholder")}
          aria-label={t("taskPanel.folderNamePlaceholder")}
          data-testid="task-panel-folder-input"
        />
      )}
      {(tasks.length === 0 && taskFolders.length === 0) || filteredEmpty ? (
        <div className="task-panel-empty" data-testid="task-panel-empty">
          {/* 过滤后为空时用更准确的文案,避免「暂无任务」误导 */}
          {filteredEmpty ? t("taskPanel.emptyFiltered") : t("taskPanel.empty")}
        </div>
      ) : (
        <div className="task-panel-groups">
          {showUngrouped && (
            <div className="task-panel-folder" data-testid="task-folder-ungrouped">
              {taskFolders.length > 0 && (
                <div className="task-panel-folder-header task-panel-folder-header--static">
                  <span className="task-panel-folder-name">{t("taskPanel.ungrouped")}</span>
                  <span className="task-panel-folder-count">
                    {t("taskPanel.count", { count: ungroupedTasks.length })}
                  </span>
                </div>
              )}
              <ul className="task-panel-list">
                {ungroupedTasks.map((task) => (
                  <TaskRow key={task.id} task={task} />
                ))}
              </ul>
            </div>
          )}
          {visibleFolders.map((folder) => (
            <FolderBlock
              key={folder.id}
              folder={folder}
              tasks={sortTasksForDisplay(activeTasks.filter((task) => task.folderId === folder.id))}
            />
          ))}
        </div>
      )}
      {/* v46 已归档 section:照 FolderBlock 折叠模式(▸/▾ + 计数 + 条件
          渲染列表),折叠态是组件局部 state 不持久化。空归档不渲染。 */}
      {archivedTasks.length > 0 && (
        <div className="task-panel-folder task-panel-archived" data-testid="task-archived-section">
          <div
            className="task-panel-folder-header"
            onClick={() => setArchivedCollapsed((v) => !v)}
            data-testid="task-archived-header"
          >
            <span className="task-panel-folder-arrow">{archivedCollapsed ? "▸" : "▾"}</span>
            <span className="task-panel-folder-name">{t("taskPanel.archivedSection")}</span>
            <span className="task-panel-folder-count" data-testid="task-archived-count">
              {t("taskPanel.count", { count: archivedTasks.length })}
            </span>
          </div>
          {!archivedCollapsed && (
            <ul className="task-panel-folder-list">
              {archivedTasks.map((task) => (
                <TaskRow key={task.id} task={task} />
              ))}
            </ul>
          )}
        </div>
      )}
      </div>
    </>
  );
}
