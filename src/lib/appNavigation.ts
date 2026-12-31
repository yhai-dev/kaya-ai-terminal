export const settingsGroups = [
  { id: "models-agents", pages: ["models", "agents", "gateway"] },
  { id: "ai", pages: ["execution", "search", "memory-preferences", "coordination"] },
  { id: "connections", pages: ["proxy", "channel", "remote", "peer"] },
  { id: "privacy", pages: ["output-protection", "data-sharing"] },
  { id: "preferences", pages: ["appearance-terminal", "shortcuts"] },
  { id: "account-support", pages: ["account", "about"] },
] as const;

export const toolGroups = [
  { id: "management", pages: ["tasks", "schedules", "coordination-rules", "memory"] },
  { id: "records", pages: ["usage", "audit", "gateway-privacy", "logs"] },
] as const;

export type SettingsPage = (typeof settingsGroups)[number]["pages"][number];
export type ToolPage = (typeof toolGroups)[number]["pages"][number];
export type AppLocation =
  | { kind: "workspace" }
  | { kind: "settings"; page: SettingsPage; providerId?: string; modelId?: string; agentId?: string }
  | { kind: "tool"; page: ToolPage };

// 只用于返回定位；不能作为任何终端写入或授权的依据。
export type NavigationAgentOrigin =
  | { kind: "local"; paneId: string; sessionId: string; agentId: string; instanceSeq: number }
  | { kind: "remote"; paneId: string; deviceId: string; agentId: string; generation: string };
export type NavigationOrigin = {
  location: AppLocation;
  focusId?: string;
  agent?: NavigationAgentOrigin;
  reopenLaunch?: boolean;
};

export function normalizeLegacyDestination(value: string): AppLocation {
  if (value === "general") return { kind: "settings", page: "appearance-terminal" };
  if (value === "applog" || value === "debug") return { kind: "tool", page: "logs" };
  for (const group of toolGroups) {
    for (const page of group.pages) if (page === value) return { kind: "tool", page };
  }
  for (const group of settingsGroups) {
    for (const page of group.pages) if (page === value) return { kind: "settings", page };
  }
  return { kind: "settings", page: "models" };
}
