// settings.json locale 契约(2026-08-09 更新检测 + 快捷键 tab + 菜单整合):
// zh-CN / en 必须同步;「帮助」tab 已改名「快捷键」(链接区迁到系统菜单);
// update.hint 指向官网;availableToast 指向  菜单「检查更新…」。
// 2026-08-09 v2:关于 / 检查更新拆成两个弹窗 —— about.* 只剩极简版权字段,
// 更新相关文案全部在 update.*(hint 从 about.hint 迁入)。
import { describe, it, expect } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

function load(locale: string): Record<string, any> {
  return JSON.parse(
    readFileSync(
      resolve(__dirname, `../../../public/locales/${locale}/settings.json`),
      "utf8",
    ),
  );
}

const UPDATE_KEYS = [
  "title",
  "checking",
  "available",
  "availableWithStage",
  "currentVersion",
  "currentVersionWithStage",
  "upToDate",
  "waitingForChannel",
  "waitingDetail",
  "candidateChanged",
  "candidateChangedResolved",
  "channelLabel",
  "failed",
  "invalidResult",
  "download",
  "retry",
  "hint",
  "hintIntl",
  "availableToast",
];
const UPDATE_CHANNEL_KEYS = ["stable", "beta", "alpha"];
const UPDATE_STAGE_KEYS = ["stable", "rc", "beta", "alpha"];
const ABOUT_KEYS = [
  "title",
  "version",
  "debugSuffix",
  "copyright",
  "loading",
  "loadError",
];
const SHORTCUT_KEYS = [
  "newTab",
  "closePaneOrTabOrApp",
  "splitVertical",
  "splitHorizontal",
  "paneNavigate",
  "switchTabN",
  "prevNextTab",
  "toggleFocus",
  "resetFontSize",
  "fontSizeUp",
  "fontSizeDown",
  "closeModal",
];

describe("settings locale — update & shortcuts keys", () => {
  for (const locale of ["zh-CN", "en"]) {
    it(`${locale}: tab.shortcuts / about.* / update.* / shortcuts.* 全部存在`, () => {
      const d = load(locale);
      expect(typeof d.tab.shortcuts, "tab.shortcuts").toBe("string");
      for (const k of ABOUT_KEYS) {
        expect(typeof d.about[k], `about.${k}`).toBe("string");
      }
      for (const k of UPDATE_KEYS) {
        expect(typeof d.update[k], `update.${k}`).toBe("string");
      }
      for (const k of UPDATE_CHANNEL_KEYS) {
        expect(typeof d.update.channels[k], `update.channels.${k}`).toBe("string");
        expect(typeof d.update.channelRisk[k], `update.channelRisk.${k}`).toBe("string");
      }
      for (const k of UPDATE_STAGE_KEYS) {
        expect(typeof d.update.stages[k], `update.stages.${k}`).toBe("string");
      }
      expect(typeof d.shortcuts.title, "shortcuts.title").toBe("string");
      expect(typeof d.shortcuts.hint, "shortcuts.hint").toBe("string");
      for (const k of SHORTCUT_KEYS) {
        expect(
          typeof d.shortcuts.shortcut[k],
          `shortcuts.shortcut.${k}`,
        ).toBe("string");
      }
    });

    it(`${locale}: 关于与更新入口有翻译，旧帮助入口已移除`, () => {
      const d = load(locale);
      expect(d.tab.help, "tab.help should be gone").toBeUndefined();
      expect(d.tab.about, "tab.about").toEqual(expect.any(String));
      expect(d.tab.about.trim()).not.toBe("");
      expect(d.help, "help section should be gone").toBeUndefined();
    });

    it(`${locale}: 拆分后废弃的 key 不再存在(关于不含更新,更新不含字段行)`, () => {
      const d = load(locale);
      // 关于弹窗不再持有的 key
      for (const k of [
        "hint",
        "productName",
        "bundleId",
        "gitCommit",
        "buildTime",
        "buildMode",
        "devSuffix",
      ]) {
        expect(d.about[k], `about.${k} should be gone`).toBeUndefined();
      }
      // 更新弹窗不再持有的 key
      for (const k of ["label", "check"]) {
        expect(d.update[k], `update.${k} should be gone`).toBeUndefined();
      }
    });
  }

  it("update.hint 指向官网(不再提 GitHub / 零网络 egress)", () => {
    expect(load("zh-CN").update.hint).toContain("yunhouai.com");
    expect(load("zh-CN").update.hint).not.toContain("零网络 egress");
    expect(load("en").update.hint).toContain("yunhouai.com");
    expect(load("en").update.hint).not.toContain("zero network egress");
  });

  it("update.hintIntl 指向国际站 yhai.dev(REGION=intl 分流)", () => {
    for (const locale of ["zh-CN", "en"]) {
      const hint = load(locale).update.hintIntl;
      expect(hint, `${locale} update.hintIntl`).toContain("yhai.dev");
      expect(hint, `${locale} update.hintIntl`).not.toContain("yunhou.ai");
      expect(hint, `${locale} update.hintIntl`).not.toContain("yunhouai.com");
    }
  });

  it("account.loginProviderIntl 指向国际站 yhai.dev 且保持国内站不变", () => {
    for (const locale of ["zh-CN", "en"]) {
      const account = load(locale).account;
      expect(account.loginProviderIntl, `${locale} account.loginProviderIntl`).toContain("yhai.dev");
      expect(account.loginProviderIntl, `${locale} account.loginProviderIntl`).not.toContain("yunhou.ai");
      expect(account.loginProviderIntl, `${locale} account.loginProviderIntl`).not.toContain("yunhouai.com");
      expect(account.loginProvider, `${locale} account.loginProvider`).toContain("yunhouai.com");
    }
  });

  it("about.copyright 是公司全称(与 yunhouai.com 一致)", () => {
    expect(load("zh-CN").about.copyright).toContain("北京云猴智能科技有限公司");
    expect(load("en").about.copyright).toContain(
      "Beijing Yunhou Intelligent Technology Co., Ltd.",
    );
  });

  it("availableToast 指向  菜单「检查更新…」(不再提 设置 / 关于),且文案无占位空格", () => {
    expect(load("zh-CN").update.availableToast).not.toContain("设置");
    expect(load("en").update.availableToast).not.toContain("Settings");
    // review 修复:文案曾带双空格(菜单名占位未填)—— 锁死不再出现
    expect(load("zh-CN").update.availableToast).not.toContain("  ");
    expect(load("en").update.availableToast).not.toContain("  ");
    expect(load("zh-CN").update.availableToast).toContain("检查更新");
    expect(load("en").update.availableToast).toContain("Check for Updates");
  });
});
