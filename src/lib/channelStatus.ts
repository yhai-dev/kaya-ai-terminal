// IM 渠道状态全局轮询(2026-09-01,spec:
// docs/superpowers/specs/2026-09-01-mirror-follow-binding-design.md)。
// 此前 channel_status 只有 SettingsChannel 面板内 5s 轮询一个消费点,
// 顶栏镜像 icon 只能反映开关偏好、不反映渠道死活。上提为全局 15s
// 轮询 + focus 补拉,结果缓存进 store(运行时字段,不持久化)。

import { channelStatus } from "./channelClient";
import { useStore } from "./store";

const POLL_INTERVAL_MS = 15_000;

/** 手动补拉一次(Settings 面板 5s 快轮询、启动渠道成功后复用)。 */
export async function refreshChannelStatusOnce(): Promise<void> {
  try {
    const s = await channelStatus();
    // 测试 mock 可能 resolve undefined,守一下(同 SettingsChannel 先例)
    if (s) useStore.getState().setChannelStatus(s);
  } catch {
    // 失败保留旧缓存 —— 网络抖动不该闪 icon
  }
}

let installed = false;
let stopFn: (() => void) | null = null;

/** 安装全局轮询(幂等:重复调用返回同一个停止函数)。 */
export function startChannelStatusPolling(): () => void {
  if (installed && stopFn) return stopFn;
  installed = true;
  void refreshChannelStatusOnce();
  const timer = setInterval(() => void refreshChannelStatusOnce(), POLL_INTERVAL_MS);
  const onFocus = () => void refreshChannelStatusOnce();
  window.addEventListener("focus", onFocus);
  stopFn = () => {
    clearInterval(timer);
    window.removeEventListener("focus", onFocus);
    installed = false;
    stopFn = null;
  };
  return stopFn;
}
