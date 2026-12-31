// E51 retry 的图片暂存(2026-10-02 粘贴图片;2026-10-03 从 llm.ts 抽成
// 叶子模块):llmEventListener 的 400 引导闭环(chat_finished error 分支,
// 「带图回合被上游 400 拒且条目 vision="on" 时追加设置引导」)也要读它,
// 而 llm.ts 已经 import llmEventListener,反向 import 会成环 —— 暂存独立
// 成叶,三方(llm.ts 写 / MessageItem 重试读 / llmEventListener 读)都从这取。
//
// 生命周期口径与 store.lastSentText 一致(见 llm.ts runAgent):模块级
// 运行时变量,不落 persist(base64 大图落 localStorage 会爆配额);host
// 自动回合入 runAgent 时清空(自动指令不是用户文本,重试语义不通);
// 空数组视同无图。可见性由 lastSentText 门控(RetryAction 在其为 null
// 时不渲染);成功收尾由 llmEventListener 在清 lastSentText 的同一分支
// 清本暂存(2026-10-04 perf D3 —— 此前成功收尾后 base64 大图仍被钉住
// 直到下次发送覆写)。

import type { OutboundImage } from "./llm";

let lastSentImages: OutboundImage[] | null = null;

/** runAgent 入口写暂存(host 回合 / 无图传 null)。 */
export function setLastSentImages(images: OutboundImage[] | null): void {
  lastSentImages = images;
}

/** E51 retry 出口(MessageItem.RetryAction)与 400 引导闭环
 *  (llmEventListener)读暂存图片。 */
export function getLastSentImages(): OutboundImage[] | null {
  return lastSentImages;
}
