// src/components/__tests__/App.cssSurface.test.ts
//
// 2026-10-20(#112 评审 I-2):CSS 变量 typo 的 tripwire。
//
// 背景:同一类 bug 已返工两次 —— `.preset-picker`(#110 修)与
// `.settings-channel-modal`(#112 修)都写了 `var(--bg-elevated, #fff)`,
// 而 `--bg-elevated` **并不存在**(:root 里只有 `--bg-elev`)→ 落到 `#fff`
// 兜底,深色 app 里弹出白面板。jsdom 不加载样式表、e2e 也不断言样式,
// 所以**没有任何测试能发现它** —— 只能锁 CSS 源码。
//
// 锁法(照 App.codingMode.test.tsx / ConfirmDialog.test.tsx 先例):读 App.css
// 源码为文本,**剥掉注释**后再断言 —— 注释里可以自由提及变量名(本文件
// 与源码注释都会写 "var(--bg-elevated)" 作为反例说明),只有**规则体**里
// 的引用才是真引用。

import { describe, it, expect } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const APP_CSS = readFileSync(resolve(__dirname, "../../App.css"), "utf8");
// 剥注释:规则体之外的说明文字不算引用。
const APP_CSS_RULES = APP_CSS.replace(/\/\*[\s\S]*?\*\//g, "");

describe("App.css 表面变量锁(#112 review I-2)", () => {
  it("B 工作区使用中性表面且 live pane 不做尺寸动画", () => {
    expect(APP_CSS_RULES).toMatch(/--bg:\s*#111214/);
    expect(APP_CSS_RULES).toMatch(/--bg-terminal:\s*#0e1012/);
    expect(APP_CSS_RULES).not.toMatch(/letter-spacing:\s*[^0\s][^;]*;/);
    const paneRules = [...APP_CSS_RULES.matchAll(/\.pane(?:[.\w-]*)?\s*\{([^}]+)\}/g)];
    for (const [, rules] of paneRules) {
      expect(rules).not.toMatch(/transition:\s*(?:all|width|height)/);
    }
  });
  it("不使用不存在的 --bg-elevated(:root 只有 --bg-elev)", () => {
    // `--bg-elevated` 从未在 :root 定义 → var() 必然落到兜底值。
    // 兜底值在本项目一律是浅色(#fff),在深色 app 里表现为白面板。
    expect(APP_CSS_RULES).not.toContain("var(--bg-elevated");
    // 变量声明本身也不该有(声明了不用 / 拼错名都会误导后来人)。
    expect(APP_CSS_RULES).not.toMatch(/--bg-elevated\s*:/);
    // --bg-elev 才是真身(存在且在用)。
    expect(APP_CSS_RULES).toMatch(/--bg-elev\s*:/);
  });

  it("两个弹窗表面都用深色表面 token(--bg-soft),不用 #fff 兜底", () => {
    // .preset-picker(#110 修)与 .settings-channel-modal(#112 修):
    // 两者都是叠在深色遮罩上的浮层,白底 = 主题割裂。
    const picker = APP_CSS_RULES.match(/\.preset-picker\s*\{[^}]*\}/)?.[0] ?? "";
    const channelModal =
      APP_CSS_RULES.match(/\.settings-channel-modal\s*\{[^}]*\}/)?.[0] ?? "";
    expect(picker).toContain("var(--bg-soft)");
    expect(channelModal).toContain("var(--bg-soft)");
    expect(picker).not.toContain("#fff");
    expect(channelModal).not.toContain("#fff");
  });

  it("脉冲 / 旋转动效在 prefers-reduced-motion 下停掉", () => {
    // 2026-10-26 review Minor:徽标脉冲与下载 spinner 是**无限**动画,
    // 前庭敏感用户必须能关掉。jsdom 不加载样式表、e2e 也不断言样式,
    // 所以只能锁 CSS 源码(照本文件既有先例)。
    const reduced = APP_CSS_RULES.match(
      /@media\s*\(prefers-reduced-motion:\s*reduce\)\s*\{[\s\S]*?\n\}/,
    );
    expect(reduced).not.toBeNull();
    const block = reduced![0];
    // 同步徽标(.status-pill--busy)与同类无限动效都要停。
    expect(block).toMatch(/\.status-pill--busy\s*\{[^}]*animation:\s*none/);
    expect(block).toMatch(/\.dot-running\s*\{[^}]*animation:\s*none/);
    expect(block).toMatch(/\.update-spinner\s*\{[^}]*animation:\s*none/);

    // 同优先级时后声明者胜:media 块必须晚于每一个原始 animation 规则,
    // 否则只断言「规则存在」会在级联实际失效时假绿。
    for (const selector of [
      ".status-pill--busy",
      ".dot-running",
      ".update-spinner",
    ]) {
      const originalRule = APP_CSS_RULES.indexOf(selector);
      expect(originalRule).toBeGreaterThanOrEqual(0);
      expect(reduced!.index!).toBeGreaterThan(originalRule);
    }
  });
});

describe("消息图片占位与缩略图同尺寸(滚动卸载零抖动)", () => {
  /** 取某选择器的规则体(源码文本,已剥注释)。 */
  function ruleBody(selector: string): string {
    const idx = APP_CSS_RULES.indexOf(`${selector} {`);
    expect(idx).toBeGreaterThanOrEqual(0);
    const start = APP_CSS_RULES.indexOf("{", idx);
    const end = APP_CSS_RULES.indexOf("}", start);
    expect(end).toBeGreaterThan(start);
    return APP_CSS_RULES.slice(start + 1, end);
  }

  it("离屏占位与 <img> 共用 120px 方槽,卸载/挂载之间不改变布局", () => {
    // 2026-11-12 Task 7 的离屏占位:exit 卸载 <img> 换占位。缩略图本身
    // 就是方裁切(object-fit: cover),所以占位必须用同一组几何声明 ——
    // 否则回滚成「按原图长宽比」的槽位就会在每次滚动进出时抖动。
    const img = ruleBody(".message-images img");
    const placeholder = ruleBody(".message-image-placeholder");
    for (const body of [img, placeholder]) {
      expect(body).toMatch(/max-width:\s*120px\s*;/);
      expect(body).toMatch(/aspect-ratio:\s*1\s*;/);
    }
    expect(img).toMatch(/object-fit:\s*cover\s*;/);
  });

  it("非交互页面标题 [data-surface-heading] 编程式聚焦时不绘制原生焦点外框", () => {
    const headingFocus = APP_CSS_RULES.match(
      /\[data-surface-heading\]:focus\s*\{[^}]*\}/,
    );
    expect(headingFocus).not.toBeNull();
    expect(headingFocus![0]).toMatch(/outline:\s*none\s*;/);
  });

  it("TabOverview 筛选输入框宽度足以完整容纳英文占位符", () => {
    const overviewCss = readFileSync(
      resolve(__dirname, "../TabOverviewStatus.css"),
      "utf8",
    ).replace(/\/\*[\s\S]*?\*\//g, "");
    const inputRule = overviewCss.match(/\.overview-filters\s+input\s*\{[^}]*\}/);
    expect(inputRule).not.toBeNull();
    const widthMatch = inputRule![0].match(/width:\s*min\((\d+)px,/);
    expect(widthMatch).not.toBeNull();
    expect(Number(widthMatch![1])).toBeGreaterThanOrEqual(220);
  });
});
