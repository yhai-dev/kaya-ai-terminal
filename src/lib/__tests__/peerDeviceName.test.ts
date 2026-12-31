// peerDeviceName 纯函数测试(2026-11-21,Task 2):
// sanitizePeerDeviceName 的预截断改 `for ... of` + break(按 code point
// 迭代、不切 surrogate pair、不扫描长尾)后,这些用例锁定可观察行为:
// 前 256 code point 边界、超范围字、astral 字符、控制 / 零宽、纯空白、
// 普通名;peerDeviceDisplayName 的空名回落 device ID。
import { describe, it, expect } from "vitest";
import {
  sanitizePeerDeviceName,
  peerDeviceDisplayName,
} from "../peerDeviceName";

describe("sanitizePeerDeviceName", () => {
  it("普通名(含 CJK / 空格内部)原样保留", () => {
    expect(sanitizePeerDeviceName("公司 PC-01")).toBe("公司 PC-01");
    expect(sanitizePeerDeviceName("a")).toBe("a");
  });

  it("非字符串输入按空名处理", () => {
    expect(sanitizePeerDeviceName(undefined)).toBe("");
    expect(sanitizePeerDeviceName(42)).toBe("");
    expect(sanitizePeerDeviceName(null)).toBe("");
  });

  it("控制字符与不可见双向 / 零宽字符被清除,其余字压缩递补", () => {
    // C0 / DEL / C1 + ALM / ZWSP / LRE / RLO 等展示欺骗字符。
    expect(sanitizePeerDeviceName("\u0000a\u0001b\u001Fc\u007Fd\u009Fe\u061Cf\u200Bg\u200Fh\u202Ai\u202Ej\u2060k\uFEFFl")).toBe("abcdefghijkl");
    expect(sanitizePeerDeviceName("Studio\u2065\u206A\u206F Mac")).toBe("Studio Mac");
  });

  it("首尾空白 trim,内部空白保留", () => {
    expect(sanitizePeerDeviceName("  家里 Mac  ")).toBe("家里 Mac");
    expect(sanitizePeerDeviceName("　")).toBe("");
  });

  it("纯控制 / 纯零宽 / 纯空白名清洗为空串", () => {
    expect(sanitizePeerDeviceName("\u0000\u202E")).toBe("");
    expect(sanitizePeerDeviceName("\u200B\uFEFF")).toBe("");
    expect(sanitizePeerDeviceName("   ")).toBe("");
  });

  it("超 128 code point 截断到 128(预截断 256 之后的事)", () => {
    expect(sanitizePeerDeviceName("a".repeat(300))).toBe("a".repeat(128));
    // 200 个合法字 + 100 个零宽:预截断先取前 256 位(200 字 + 56 零宽),
    // 清洗清掉零宽剩 200 字,最后的 128 上限仍生效。
    expect(sanitizePeerDeviceName("b".repeat(200) + "\u200B".repeat(100))).toBe(
      "b".repeat(128),
    );
  });

  it("预截断边界:255 个可清洗零宽 + 第 256 位 astral 字保留,第 257 位不递补", () => {
    // 前 255 位是零宽(清洗后消失),第 256 位是 astral 字(1 个 code
    // point):预截断窗口恰好把它放进来,清洗后只剩它 —— 证明预截断按
    // code point 计数(不切 surrogate pair)且先于清洗。
    const boundary = "\u200B".repeat(255) + "😀";
    expect(sanitizePeerDeviceName(boundary)).toBe("😀");
    // 第 257 位普通字在预截断窗口之外:不进清洗,也不得在零宽被清掉后递补。
    expect(sanitizePeerDeviceName(boundary + "e")).toBe("😀");
  });

  it("恰好 256 个可清洗字符 + 后续合法字:全窗口清空,合法字不可见", () => {
    // 256 个零宽恰占满预截断窗口:清洗后为空串;跟在窗口外的合法字
    // 没有机会进入清洗(若实现先清洗再截断,它会留下来)。
    expect(sanitizePeerDeviceName("\u200B".repeat(256) + "公司")).toBe("");
    // 对照:255 个零宽 + 合法字,「公」在第 256 位(窗口内)保留,
    // 「司」在第 257 位不可见。
    expect(sanitizePeerDeviceName("\u200B".repeat(255) + "公司")).toBe("公");
  });

  it("超范围(256 之后)的控制 / 零宽字符不参与清洗,也不递补", () => {
    // 第 300 位是零宽:超出预截断窗口,本来也进不了清洗;前 128 字原样。
    expect(sanitizePeerDeviceName("f".repeat(299) + "\u200B")).toBe("f".repeat(128));
  });

  it("astral 字符按 code point 计数,不切 surrogate pair", () => {
    // 😀 是 1 个 code point(2 个 UTF-16 code unit)。
    const emoji = "😀".repeat(200);
    const out = sanitizePeerDeviceName(emoji + "tail");
    expect(out).toBe("😀".repeat(128));
    // 结果必须是合法 Unicode 字符串(无孤立 surrogate)。
    expect([...out]).toHaveLength(128);
  });
});

describe("peerDeviceDisplayName", () => {
  it("清洗后为空回落 device ID", () => {
    expect(peerDeviceDisplayName("\u200B", "dev-b")).toBe("dev-b");
    expect(peerDeviceDisplayName("   ", "dev-c")).toBe("dev-c");
    expect(peerDeviceDisplayName(undefined, "dev-d")).toBe("dev-d");
  });

  it("正常名原样使用,device ID 只是兜底", () => {
    expect(peerDeviceDisplayName("公司 PC", "dev-b")).toBe("公司 PC");
  });
});
