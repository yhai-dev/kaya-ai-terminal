// 综合菜单(2026-08-14):顶栏左侧 ☰ 触发,收拢全部功能入口(icon+文字)。
// spec: docs/superpowers/specs/2026-08-14-app-menu-design.md
//
// 管理/记录合并在此；工具导航走同一个草稿守卫，顶栏任务按钮是直达入口。

import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { useStore } from "../lib/store";
import { useOverlayOpening } from "../lib/useOverlayOpening";
import { newChatSession } from "../lib/newChatSession";
import { refreshCodingWatches, syncChannelCodingMode } from "../lib/codingMode";
import { ChecklistIcon, CodingIcon, MenuIcon, RobotIcon, WorkspaceIcon } from "./icons";
import { toolGroups, type ToolPage } from "../lib/appNavigation";
import { useOptionalAppNavigation } from "./AppNavigation";
import { useChatAccessLocked } from "./ChatAuthGate";

const toolIcons = {
  schedules: "clock", "coordination-rules": "network", memory: "memory",
  usage: "chart", audit: "shield", "gateway-privacy": "activity", logs: "logs",
} as const;

export type AppMenuActionId =
  | "settings"
  | "shortcuts"
  | "check_update"
  | "about"
  | "docs"
  | "agents";

function enabledMenuItems(menu: HTMLElement | null): HTMLButtonElement[] {
  return Array.from(
    menu?.querySelectorAll<HTMLButtonElement>('[role="menuitem"]:not(:disabled)') ?? [],
  );
}

export function AppMenu({
  onAction,
  onToggleFocus,
}: {
  onAction: (id: AppMenuActionId) => void;
  onToggleFocus: () => void;
}) {
  const { t } = useTranslation("common");
  const { t: tSettings } = useTranslation("settings");
  // 2026-11-21 #244:boolean open 快照分不出 A/B 打开实例(迟到 effect
  // 会误关重开的新菜单),改用单调打开实例 hook;见 useOverlayOpening.ts。
  const {
    opening,
    setOpening,
    toggleOpening,
    dismissOpening,
  } = useOverlayOpening();
  const open = opening !== null;
  const navigation = useOptionalAppNavigation();
  const [position, setPosition] = useState({ top: 48, left: 12 });
  const toggleRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const viewMode = useStore((s) => s.viewMode);
  // 2026-09-21 跨 Agent ToDoList:计数口径恢复为只算 tasks 未归档
  // (todoList 跨 Agent 条目在 Chat 的 To Do 区,不进菜单计数)。
  const taskCount = useStore((s) => s.tasks.filter((t) => !t.archived).length);
  const taskPanelOpen = useStore((s) => s.taskPanelOpen);
  const setTaskPanelOpen = useStore((s) => s.setTaskPanelOpen);
  const codingMode = useStore((s) => s.codingMode);
  const setCodingMode = useStore((s) => s.setCodingMode);
  // A5:「新对话」与 Chat 顶栏同一锁定判定 —— 失权时不得从菜单绕过。
  const chatLocked = useChatAccessLocked();

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (e: PointerEvent) => {
      const target = e.target as Node;
      if (toggleRef.current?.contains(target) || menuRef.current?.contains(target)) return;
      if (target instanceof Element && target.closest(".app-main-menu-backdrop")) return;
      // 顶栏始终可访问；让新入口自行接管焦点，不在关闭时抢回菜单按钮。
      setOpening(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229 || document.querySelector(".confirm-dialog-overlay, dialog[open]")) return;
      if (e.key === "Escape") {
        e.preventDefault();
        e.stopImmediatePropagation();
        setOpening(false);
        toggleRef.current?.focus();
      } else if (["ArrowDown", "ArrowUp", "Home", "End", "Tab"].includes(e.key)) {
        const items = enabledMenuItems(menuRef.current);
        if (!items.length) return;
        e.preventDefault();
        const index = items.indexOf(document.activeElement as HTMLButtonElement);
        const backwards = e.key === "ArrowUp" || (e.key === "Tab" && e.shiftKey);
        const next = e.key === "Home" ? 0 : e.key === "End" ? items.length - 1
          : index < 0 ? (backwards ? items.length - 1 : 0)
            : (index + (backwards ? -1 : 1) + items.length) % items.length;
        items[next]?.focus();
      }
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("keydown", onKey, true);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("keydown", onKey, true);
    };
  }, [open]);

  useLayoutEffect(() => {
    if (!open) return;
    const place = () => {
      const anchor = toggleRef.current?.getBoundingClientRect();
      const menu = menuRef.current?.getBoundingClientRect();
      if (!anchor || !menu) return;
      setPosition({
        top: Math.max(48, anchor.bottom + 8),
        left: Math.max(12, Math.min(anchor.left, window.innerWidth - menu.width - 12)),
      });
    };
    place();
    enabledMenuItems(menuRef.current)[0]?.focus();
    window.addEventListener("resize", place);
    window.addEventListener("scroll", place, true);
    return () => {
      window.removeEventListener("resize", place);
      window.removeEventListener("scroll", place, true);
    };
  }, [open]);

  // 反向互斥:顶栏 ☑ 直开面板时(顶栏不被 backdrop 遮盖),菜单让位。
  useEffect(() => {
    if (taskPanelOpen) setOpening(false);
  }, [taskPanelOpen]);

  // 原生菜单、快捷键与认证入口也能提交导航，不依赖 pointerdown 关闭。
  // 只关闭「调度该 effect 的那一帧」拥有的打开实例：被动 effect 可能
  // 晚于随后「关 A 重开 B」才落地(#244)，实例号已换代时 dismiss 自然
  // no-op;boolean 快照(只能区分调度帧开没开)分不出 A/B 实例。闭包里的
  // opening 来自 location 变化的那次渲染；不能把它放进 deps，否则开关本身
  // 会触发导航 effect、每次打开都被自关。
  useEffect(() => {
    if (opening === null) return;
    dismissOpening(opening);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [navigation?.location]);

  // 项点击:先关菜单再执行动作(动作可能开弹窗,避免叠层)。
  const run = (fn: () => void) => () => {
    setOpening(false);
    toggleRef.current?.focus();
    fn();
  };
  const openTool = (page: ToolPage) => {
    if (navigation) void navigation.navigate({ kind: "tool", page });
    else if (page === "tasks") setTaskPanelOpen(true);
  };

  return (
    <>
      <button
        ref={toggleRef}
        className="app-menu-toggle"
        onClick={() => {
          // 函数式 toggle:同一批交错的连点(如 passive flush 前的快速
          // 关→开)按队列顺序组合,不会都读到同一渲染快照。
          const next = opening === null;
          toggleOpening();
          if (next) setTaskPanelOpen(false);
        }}
        title={t("menu")}
        aria-label={t("menu")}
        aria-haspopup="menu"
        aria-expanded={open}
        data-testid="app-menu-toggle"
      >
        <MenuIcon size={16} />
      </button>
      {open && createPortal(
        <>
          <div
            className="app-menu-backdrop app-main-menu-backdrop"
            onClick={() => { setOpening(false); toggleRef.current?.focus(); }}
            data-testid="app-menu-backdrop"
          />
          <div ref={menuRef} style={position} className="app-menu app-main-menu" role="menu" data-testid="app-menu">
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={chatLocked ? undefined : run(newChatSession)}
              disabled={chatLocked}
              data-testid="app-menu-new-session"
            >
              <span className="app-menu-item-icon" aria-hidden="true">+</span>
              <span>{t("newSession")}</span>
            </button>
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={run(onToggleFocus)}
              data-testid="app-menu-focus"
            >
              <span className="app-menu-item-icon" aria-hidden="true">⛶</span>
              <span>{viewMode === "split" ? t("focus") : t("exitFocus")}</span>
            </button>
            {/* coding 模式开关:与顶栏 coding-mode-toggle 同一逻辑
                (App.tsx),开启时补一次 waiting_now 回填;开启态用 ✓ meta 标示。
                2026-11-09(BYOK 全功能):coding 不再是付费功能,已登录即可
                开启/关闭,无软门。 */}
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={run(() => {
                const next = !codingMode;
                setCodingMode(next);
                syncChannelCodingMode(next);
                if (next) void refreshCodingWatches();
              })}
              data-testid="app-menu-coding-mode"
            >
              <span className="app-menu-item-icon" aria-hidden="true">
                <CodingIcon size={16} />
              </span>
              <span>{t("codingModeLabel")}</span>
              {codingMode && <span className="app-menu-item-meta">✓</span>}
            </button>
            <div className="app-menu-divider" />
            {toolGroups.map((group) => <div key={group.id} role="group" aria-label={tSettings(`tools.${group.id}`)}>
              <div className="settings-nav-group-title">{tSettings(`tools.${group.id}`)}</div>
              {group.pages.map((page) => <button key={page} role="menuitem" className="app-menu-item"
                data-testid={`app-menu-${page}`} onClick={run(() => openTool(page))}>
                <span className="app-menu-item-icon" aria-hidden="true">
                  {page === "tasks" ? <ChecklistIcon /> : <WorkspaceIcon name={toolIcons[page]} />}
                </span>
                <span>{tSettings(`tool.${page}`)}</span>
                {page === "tasks" && taskCount > 0 && <span className="app-menu-item-meta">
                  {t("taskPanel.count", { count: taskCount })}
                </span>}
              </button>)}
            </div>)}
            <div className="app-menu-divider" />
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={run(() => onAction("agents"))}
              data-testid="app-menu-agents"
            >
              <span className="app-menu-item-icon" aria-hidden="true">
                <RobotIcon size={16} />
              </span>
              <span>{t("agents")}</span>
            </button>
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={run(() => onAction("settings"))}
              data-testid="app-menu-settings"
            >
              <span className="app-menu-item-icon" aria-hidden="true">⚙</span>
              <span>{t("settings")}</span>
            </button>
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={run(() => onAction("shortcuts"))}
              data-testid="app-menu-shortcuts"
            >
              <span className="app-menu-item-icon" aria-hidden="true">⌘</span>
              <span>{tSettings("tab.shortcuts")}</span>
            </button>
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={run(() => onAction("check_update"))}
              data-testid="app-menu-check-update"
            >
              <span className="app-menu-item-icon" aria-hidden="true">↻</span>
              <span>{tSettings("update.title")}</span>
            </button>
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={run(() => onAction("about"))}
              data-testid="app-menu-about"
            >
              <span className="app-menu-item-icon" aria-hidden="true">ⓘ</span>
              <span>{tSettings("about.title")}</span>
            </button>
            <button
              role="menuitem"
              className="app-menu-item"
              onClick={run(() => onAction("docs"))}
              data-testid="app-menu-docs"
            >
              <span className="app-menu-item-icon" aria-hidden="true">📖</span>
              <span>{t("docs")}</span>
            </button>
          </div>
        </>, document.body
      )}
    </>
  );
}
