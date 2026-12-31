import { describe, it, expect } from "vitest";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { filterSlashCommands, SLASH_COMMANDS } from "../slashCommands";

// slash 命令菜单过滤逻辑(2026-08-18):弹出门禁(^/\S*$)+ 前缀过滤。
describe("filterSlashCommands", () => {
  it("裸 '/' 返回全部注册命令", () => {
    expect(filterSlashCommands("/")).toEqual([...SLASH_COMMANDS]);
  });

  it("前缀过滤:/ag 只命中 agents", () => {
    expect(filterSlashCommands("/ag").map((c) => c.name)).toEqual(["agents"]);
  });

  it("/compact 已注册(2026-10-02):/com 前缀命中 compact", () => {
    expect(filterSlashCommands("/com").map((c) => c.name)).toEqual(["compact"]);
  });

  it("大小写不敏感:/A 命中 agents", () => {
    expect(filterSlashCommands("/A").map((c) => c.name)).toEqual(["agents"]);
  });

  it("0 命中返回空数组(未知命令留给 agent 转发路径,不弹菜单)", () => {
    expect(filterSlashCommands("/xyz")).toEqual([]);
  });

  it("带参数(含空格)不弹菜单", () => {
    expect(filterSlashCommands("/agents ")).toEqual([]);
    expect(filterSlashCommands("/auto --now")).toEqual([]);
  });

  it("非 / 开头返回空数组", () => {
    expect(filterSlashCommands("")).toEqual([]);
    expect(filterSlashCommands("hello")).toEqual([]);
  });
});

// 2026-10-28(fix round 1,I1):前端已退出人审 —— 斜杠菜单的宣传文案必须
// 只描述「查看本地记忆概览 / 统计」(stats),不得再广告 /memory review。
describe("slash 菜单文案:memory 只提 stats(2026-10-28 I1)", () => {
  const catalogDir = resolve(__dirname, "../../../public/locales");
  const readDesc = (locale: string): string => {
    const chat = JSON.parse(
      readFileSync(resolve(catalogDir, locale, "chat.json"), "utf8"),
    ) as { commands: Record<string, string> };
    return chat.commands.descMemory ?? "";
  };

  it("memory 命令仍注册在菜单里(名字不变)", () => {
    expect(SLASH_COMMANDS.some((c) => c.name === "memory")).toBe(true);
    const memory = SLASH_COMMANDS.find((c) => c.name === "memory")!;
    expect(memory.descriptionKey).toBe("commands.descMemory");
  });

  it.each(["zh-CN", "en"])("%s descMemory 只描述概览/统计,不含 review", (locale) => {
    const desc = readDesc(locale);
    expect(desc.length).toBeGreaterThan(0);
    expect(desc.toLowerCase()).toContain("stats");
    expect(desc.toLowerCase()).not.toContain("review");
    expect(desc).not.toContain("审查");
    expect(desc).not.toContain("待审");
  });
});
