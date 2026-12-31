// 共享内联图标 —— 避免多处复制同一段 SVG。

/** 人形剪影(head + shoulders),fill=currentColor 跟随容器配色。
 *  用在顶栏 AccountChip(14px)和 Settings → 账户资料卡头像(20px)。 */
export function PersonIcon({ size = 14 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="currentColor"
      aria-hidden="true"
    >
      <circle cx="8" cy="5" r="3.1" />
      <path d="M8 9.5c-3.6 0-6.1 2.3-6.1 5.1 0 .7.5 1.4 1.4 1.4h9.4c.9 0 1.4-.7 1.4-1.4 0-2.8-2.5-5.1-6.1-5.1z" />
    </svg>
  );
}

/** 任务清单图标（带勾选点的列表）。fill/stroke=currentColor 跟随配色。 */
export function ChecklistIcon({ size = 16 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="m1.5 4 1.5 1.5 2.5-3M8 4h6m-12.5 6L3 11.5l2.5-3M8 10h6" />
    </svg>
  );
}

/** 文件夹图标(运行中 agent 卡片的 cwd 行,2026-09-17)。
 *  stroke=currentColor 跟随容器配色。 */
export function FolderIcon({ size = 12 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M1.5 3.5h4l1.5 2h7.5v7a1 1 0 0 1-1 1h-11a1 1 0 0 1-1-1v-9z" />
    </svg>
  );
}

/** Git 分支图标（项目文件夹与任务卡片分支行）。 */
export function GitBranchIcon({ size = 12 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <circle cx="4.5" cy="3.5" r="1.7" />
      <circle cx="4.5" cy="12.5" r="1.7" />
      <circle cx="11.5" cy="6" r="1.7" />
      <path d="M4.5 5.2v5.6M11.5 7.7c0 2.1-1.5 3-4.2 3H4.5" />
    </svg>
  );
}

/** Git 仓库图标（Git 仓库型项目文件夹头部）。 */
export function GitRepoIcon({ size = 12 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M3 2.5h9a1.5 1.5 0 0 1 1.5 1.5v8.5h-9A1.5 1.5 0 0 0 3 14V2.5Z" />
      <path d="M3 12.5h10.5M6 2.5v10" />
    </svg>
  );
}

/** 机器人图标（Agents 管理中心）。stroke=currentColor 跟随容器配色。
 *  用在顶栏 agents-btn(16px)与 AppMenu 菜单项。 */
export function RobotIcon({ size = 16 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.4"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M5.5 1.5v1.6M10.5 1.5v1.6" />
      <rect x="2.2" y="3.6" width="11.6" height="8" rx="2.2" />
      <circle cx="6" cy="7.4" r="0.9" fill="currentColor" stroke="none" />
      <circle cx="10" cy="7.4" r="0.9" fill="currentColor" stroke="none" />
      <path d="M6.2 10.2h3.6M2.2 6.4H1M14.8 6.4h-1.2M2.2 9.4H1M14.8 9.4h-1.2" />
    </svg>
  );
}

/** 镜像图标(两个错位重叠的圆角矩形,前实后虚)。2026-08-23 新增:
 *  用在顶栏「镜像桌面聊天到 IM 渠道」开关(16px,coding 模式图标旁)。
 *  stroke=currentColor 跟随容器配色。 */
export function MirrorIcon({ size = 16 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.7"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <rect x="1.5" y="4.5" width="9" height="8" rx="2" />
      <path d="M6.5 4.5V3.6c0-1.2.9-2.1 2.1-2.1h4c1.1 0 2 1 2 2.1v5.8c0 1.2-.9 2.1-2 2.1h-.9" />
    </svg>
  );
}

/** coding 模式图标(加粗终端窗框 + 提示符与光标)。2026-08-18 重设计:
 *  旧版 1.4 细线在 16px 下毫无存在感,窗框与提示符统一加粗到 1.7。
 *  stroke=currentColor 跟随容器配色。用在顶栏 coding 模式开关(16px)。 */
export function CodingIcon({ size = 16 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.7"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <rect x="1.5" y="2.5" width="13" height="11" rx="2.4" />
      <path d="M4.5 5.9L7.2 8l-2.7 2.1" />
      <path d="M8.8 10.4h2.9" />
    </svg>
  );
}

/** 汉堡菜单图标(三条横线)。stroke=currentColor 跟随容器配色。
 *  用在顶栏左侧 AppMenu 触发器(16px)。 */
export function MenuIcon({ size = 16 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.5"
      strokeLinecap="round"
      aria-hidden="true"
    >
      <path d="M2 4h12M2 8h12M2 12h12" />
    </svg>
  );
}

/** 模型图标(芯片/CPU 意象,模型切换器)。2026-08-29 模型一级公民:
 *  用在顶栏 model-switcher-btn(16px)。stroke=currentColor 跟随配色。 */
export function ModelIcon({ size = 16 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.4"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <rect x="3.5" y="3.5" width="9" height="9" rx="1.8" />
      <rect x="6.2" y="6.2" width="3.6" height="3.6" rx="0.8" />
      <path d="M6 1.5v2M10 1.5v2M6 12.5v2M10 12.5v2M1.5 6h2M1.5 10h2M12.5 6h2M12.5 10h2" />
    </svg>
  );
}

/** 工作区工具沿用现有 16px 描边图标体系。 */
export function WorkspaceIcon({ name, size = 16 }: {
  name: "split" | "chat" | "terminal" | "settings" | "attach" | "send" | "stop" | "more"
    | "plus" | "chevron" | "inbox" | "clock" | "network" | "memory" | "chart" | "shield" | "activity" | "logs";
  size?: number;
}) {
  const paths = {
    split: <><rect x="1.5" y="2.5" width="13" height="11" rx="1.5" /><path d="M8 2.5v11" /></>,
    chat: <path d="M3 2.5h10a1.5 1.5 0 0 1 1.5 1.5v6a1.5 1.5 0 0 1-1.5 1.5H6l-3.5 3v-3A1.5 1.5 0 0 1 1.5 10V4A1.5 1.5 0 0 1 3 2.5Z" />,
    terminal: <><rect x="1.5" y="2.5" width="13" height="11" rx="1.5" /><path d="m4 6 2 2-2 2m4 0h4" /></>,
    settings: <><path d="m6 1.5-.5 2-2 .5-1.5 2 1 2-1 2 1.5 2 2 .5.5 2h4l.5-2 2-.5 1.5-2-1-2 1-2-1.5-2-2-.5-.5-2Z" /><circle cx="8" cy="8" r="2.3" /></>,
    attach: <path d="m6 8 4-4a2 2 0 0 1 3 3l-6 6a3.5 3.5 0 0 1-5-5l6-6m-3 9 6-6" />,
    send: <path d="M8 13V3m-4 4 4-4 4 4" />,
    stop: <rect x="4" y="4" width="8" height="8" rx="1" fill="currentColor" />,
    more: <><circle cx="3" cy="8" r=".8" /><circle cx="8" cy="8" r=".8" /><circle cx="13" cy="8" r=".8" /></>,
    plus: <path d="M8 3v10M3 8h10" />,
    chevron: <path d="m4 6 4 4 4-4" />,
    inbox: <><path d="m1.5 9 2.5-6h8l2.5 6v4h-13Z" /><path d="M1.5 9h4l1 2h3l1-2h4" /></>,
    clock: <><circle cx="8" cy="8" r="6" /><path d="M8 4v4l3 2" /></>,
    network: <><rect x="6" y="1.5" width="4" height="4" rx="1" /><rect x="1.5" y="10.5" width="4" height="4" rx="1" /><rect x="10.5" y="10.5" width="4" height="4" rx="1" /><path d="M8 5.5v2.5H3.5v2.5M8 8h4.5v2.5" /></>,
    memory: <><rect x="2.5" y="2" width="11" height="12" rx="1.5" /><path d="M5.5 2v12M8 6h3M8 9h3" /></>,
    chart: <path d="M2 2v12h12M5 10V7m4 3V4m4 6V6" />,
    shield: <path d="m8 1.5 5.5 2v4c0 3-2 5-5.5 7-3.5-2-5.5-4-5.5-7v-4Z" />,
    activity: <path d="M1 8h3l2-5 4 10 2-5h3" />,
    logs: <><path d="M4 1.5h6l3 3v10H3v-13ZM10 1.5v3h3M6 8h4M6 11h4" /></>,
  };
  return <svg width={size} height={size} viewBox="0 0 16 16" fill="none"
    stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
    {paths[name]}
  </svg>;
}

/** Google 登录品牌图标（标准四色 G）。 */
export function GoogleIcon({ size = 15 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 18 18"
      fill="none"
      aria-hidden="true"
      className="oauth-btn-icon"
    >
      <path
        d="M17.64 9.205c0-.639-.057-1.252-.164-1.841H9v3.481h4.844a4.14 4.14 0 0 1-1.796 2.716v2.259h2.908c1.702-1.567 2.684-3.875 2.684-6.615Z"
        fill="#4285F4"
      />
      <path
        d="M9 18c2.43 0 4.467-.806 5.956-2.18l-2.908-2.259c-.806.54-1.837.86-3.048.86-2.344 0-4.328-1.584-5.036-3.711H.957v2.332A8.997 8.997 0 0 0 9 18Z"
        fill="#34A853"
      />
      <path
        d="M3.964 10.71A5.41 5.41 0 0 1 3.682 9c0-.593.102-1.17.282-1.71V4.958H.957A8.996 8.996 0 0 0 0 9c0 1.452.348 2.827.957 4.042l3.007-2.332Z"
        fill="#FBBC05"
      />
      <path
        d="M9 3.58c1.321 0 2.508.454 3.44 1.345l2.582-2.58C13.463.891 11.426 0 9 0A8.997 8.997 0 0 0 .957 4.958L3.964 7.29C4.672 5.163 6.656 3.58 9 3.58Z"
        fill="#EA4335"
      />
    </svg>
  );
}

/** GitHub 登录品牌图标（Octocat，跟随当前文字色）。 */
export function GitHubIcon({ size = 15 }: { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="currentColor"
      aria-hidden="true"
      className="oauth-btn-icon"
    >
      <path d="M8 0C3.58 0 0 3.58 0 8c0 3.54 2.29 6.53 5.47 7.59.4.07.55-.17.55-.38 0-.19-.01-.82-.01-1.49-2.01.37-2.53-.49-2.69-.94-.09-.23-.48-.94-.82-1.13-.28-.15-.68-.52-.01-.53.63-.01 1.08.58 1.23.82.72 1.21 1.87.87 2.33.66.07-.52.28-.87.51-1.07-1.78-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82.64-.18 1.32-.27 2-.27s1.36.09 2 .27c1.53-1.04 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.27.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48 0 1.07-.01 1.93-.01 2.2 0 .21.15.46.55.38A8.01 8.01 0 0 0 16 8c0-4.42-3.58-8-8-8Z" />
    </svg>
  );
}
