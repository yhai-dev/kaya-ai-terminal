import { createContext, useCallback, useContext, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { AppLocation, NavigationOrigin } from "../lib/appNavigation";
import { confirmDraftLeave, type ScopedDraft } from "../lib/navigationDrafts";
import { findPaneById, useStore } from "../lib/store";
import { getRunningAgent } from "../lib/runningAgents";
import { useTranslation } from "react-i18next";

async function originIsCurrent(origin: NavigationOrigin) {
  const identity = origin.agent;
  if (!identity) return true;
  // 普通编辑器只消费草稿钩子，不应因此初始化跨机后台任务。
  const peer = identity.kind === "remote" ? await import("../lib/peerSync") : undefined;
  const agent = getRunningAgent(identity.paneId);
  if (!agent || agent.agentId !== identity.agentId) return false;
  if (identity.kind === "remote") return agent.origin?.deviceId === identity.deviceId
    && agent.generation === identity.generation
    && !!peer?.listPeerDevices().some((device) => device.device_id === identity.deviceId && device.online);
  const pane = findPaneById(useStore.getState().terminal.tabs, identity.paneId)?.pane;
  return !agent.origin && pane?.sessionId === identity.sessionId && agent.seq === identity.instanceSeq;
}

export function useAppNavigationController(initialLocation: AppLocation = { kind: "workspace" }) {
  const { t } = useTranslation("settings");
  const [location, setLocation] = useState<AppLocation>(initialLocation);
  const [lastSettings, setLastSettings] = useState<Extract<AppLocation, { kind: "settings" }>>(
    initialLocation.kind === "settings" ? initialLocation : { kind: "settings", page: "models" },
  );
  const [returnOrigin, setReturnOrigin] = useState<NavigationOrigin | undefined>();
  const [backLocation, setBackLocation] = useState<AppLocation | undefined>();
  const [notice, setNotice] = useState<string | undefined>();
  const current = useRef(location);
  const history = useRef<NavigationOrigin[]>([]);
  const drafts = useRef(new Map<string, ScopedDraft>());
  const busy = useRef(false);
  const checkingLeave = useRef(false);
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);

  const registerDraft = useCallback((draft: ScopedDraft) => {
    drafts.current.set(draft.id, draft);
    return () => {
      if (drafts.current.get(draft.id) === draft) drafts.current.delete(draft.id);
    };
  }, []);

  const confirmLeave = useCallback(async () => {
    if (checkingLeave.current) return false;
    checkingLeave.current = true;
    try {
      const scopes = [...drafts.current.values()];
      for (const scope of scopes) {
        const isCurrent = () => mounted.current && drafts.current.get(scope.id) === scope;
        if (!await confirmDraftLeave(scope, isCurrent)) return false;
      }
      return mounted.current && scopes.length === drafts.current.size
        && scopes.every((scope) => drafts.current.get(scope.id) === scope);
    } finally {
      checkingLeave.current = false;
    }
  }, []);

  const transition = useCallback(async (to: AppLocation, origin?: NavigationOrigin, returning = false) => {
    if (busy.current) return false;
    busy.current = true;
    try {
      if (!await confirmLeave()) return false;
      const stale = returning && origin && !await originIsCurrent(origin);
      if (!mounted.current) return false;
      if (stale && origin) {
        to = origin.location.kind === "settings"
          ? { kind: "settings", page: "agents" } : { kind: "workspace" };
        origin = { location: to };
      }
      setNotice(stale ? t("navigation.targetUnavailable") : undefined);
      if (returning) history.current.pop();
      else if (origin) history.current.push(origin);
      else if (current.current.kind === "workspace" && to.kind !== "workspace") {
        history.current = [{ location: current.current, focusId: document.activeElement?.id || undefined }];
      } else if (to.kind === "workspace") history.current = [];
      current.current = to;
      setLocation(to);
      setReturnOrigin(returning ? origin : undefined);
      setBackLocation(history.current.at(-1)?.location);
      if (to.kind === "settings") setLastSettings(to);
      return true;
    } finally {
      busy.current = false;
    }
  }, [confirmLeave, t]);

  const navigate = useCallback((to: AppLocation, origin?: NavigationOrigin) =>
    transition(to, origin), [transition]);
  const back = useCallback(() => {
    const origin = history.current.at(-1);
    return transition(origin?.location ?? { kind: "workspace" }, origin, true);
  }, [transition]);

  return { location, lastSettings, returnOrigin, backLocation, notice, navigate, back, registerDraft, confirmLeave };
}

export type AppNavigationController = ReturnType<typeof useAppNavigationController>;
export const AppNavigationContext = createContext<AppNavigationController | null>(null);
export const useOptionalAppNavigation = () => useContext(AppNavigationContext);
export function useAppNavigation() {
  const navigation = useOptionalAppNavigation();
  if (!navigation) throw new Error("AppNavigationContext is required");
  return navigation;
}

// 注册身份仅跟随 scope 变更；输入更新只替换方法读数，不让迟到 save 获得新对象权限。
export function useScopedDraft(draft: ScopedDraft) {
  const navigation = useOptionalAppNavigation();
  const latest = useRef(draft);
  useLayoutEffect(() => { latest.current = draft; });
  const register = navigation?.registerDraft;
  const hasSave = !!draft.save;
  useLayoutEffect(() => {
    if (!register) return;
    return register({
      id: draft.id,
      get label() { return latest.current.label; },
      isDirty: () => latest.current.isDirty(),
      isSaving: () => latest.current.isSaving(),
      discard: () => latest.current.discard(),
      ...(hasSave ? { save: () => latest.current.save?.() ?? Promise.resolve(false) } : {}),
    });
  }, [register, draft.id, hasSave]);
}
