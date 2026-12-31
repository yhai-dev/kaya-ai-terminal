import { describe, it, expect, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, act, waitFor } from "@testing-library/react";
import { SettingsSchedules } from "../SettingsSchedules";
import { useStore } from "../../lib/store";
import { truncateToUtf8Bytes } from "../../lib/userInputGuard";
import { toastWarningMock } from "../../test/setup";
import { SettingsNavigationHarness } from "../../test/SettingsNavigationHarness";
import { getDraftLeave, resolveDraftLeave } from "../../lib/navigationDrafts";

afterEach(() => resolveDraftLeave("continue"));

describe("SettingsSchedules", () => {
  beforeEach(() => {
    useStore.setState({ schedules: [] });
    toastWarningMock.mockClear();
  });

  it("未提交的新建表单离页不能代为创建，显式添加后无残留草稿", async () => {
    render(<SettingsNavigationHarness><SettingsSchedules /></SettingsNavigationHarness>);
    fireEvent.change(screen.getByTestId("schedule-form-interval"), { target: { value: "25" } });
    fireEvent.change(screen.getByTestId("schedule-form-prompt"), { target: { value: "检查结果" } });
    fireEvent.click(screen.getByText("Leave editor"));
    await waitFor(() => expect(getDraftLeave()?.canSave).toBe(false));
    await act(async () => resolveDraftLeave("continue"));
    expect(useStore.getState().schedules).toEqual([]);
    expect(screen.getByTestId("schedule-form-prompt")).toHaveValue("检查结果");
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(useStore.getState().schedules).toHaveLength(1);
    fireEvent.click(screen.getByText("Leave editor"));
    expect(await screen.findByText("Destination reached")).toBeInTheDocument();
    expect(getDraftLeave()).toBeNull();
  });

  it("空列表渲染空态;新建 interval 任务进 store", () => {
    render(<SettingsSchedules />);
    expect(screen.getByTestId("settings-schedules-empty")).toBeInTheDocument();
    fireEvent.change(screen.getByTestId("schedule-form-prompt"), {
      target: { value: "每 10 分钟看看终端有没有报错" },
    });
    fireEvent.change(screen.getByTestId("schedule-form-interval"), {
      target: { value: "10" },
    });
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    const s = useStore.getState().schedules;
    expect(s).toHaveLength(1);
    expect(s[0]).toMatchObject({
      prompt: "每 10 分钟看看终端有没有报错",
      kind: "interval",
      intervalMinutes: 10,
      enabled: true,
    });
    expect(screen.getByTestId("schedule-form-prompt")).toHaveValue("");
  });

  it("空 prompt / interval < 1 拒绝(warning toast,不进 store)", () => {
    render(<SettingsSchedules />);
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(toastWarningMock).toHaveBeenCalled();
    fireEvent.change(screen.getByTestId("schedule-form-prompt"), {
      target: { value: "x" },
    });
    fireEvent.change(screen.getByTestId("schedule-form-interval"), {
      target: { value: "0" },
    });
    // R8 复审:清空 mock 再点,断言 intervalInvalid 分支的 toast 确实发出
    // —— 否则删掉 SettingsSchedules 对应 showToast 行套件照绿(漏断言)。
    toastWarningMock.mockClear();
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(toastWarningMock).toHaveBeenCalled();
    expect(useStore.getState().schedules).toEqual([]);
  });

  it("切到 daily 显示时间输入;新建 daily 任务", () => {
    render(<SettingsSchedules />);
    fireEvent.click(screen.getByTestId("schedule-kind-daily"));
    fireEvent.change(screen.getByTestId("schedule-form-prompt"), {
      target: { value: "日报" },
    });
    fireEvent.change(screen.getByTestId("schedule-form-daily-time"), {
      target: { value: "09:30" },
    });
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(useStore.getState().schedules[0]).toMatchObject({
      kind: "daily",
      dailyTime: "09:30",
    });
  });

  // Task 4 评审待办:dailyTime 越界(「25:00」永不 due)表单层兜底拒绝。
  // R2-G12 现场验证:jsdom 对 type="time" 的非法值按 spec 归一为空串
  // (input.value setter sanitization),「25:00」leg 实际走的是空值分支;
  // 范围校验分支(hour>23 / minute>59)由 parseDailyTime 纯函数单测覆盖
  // (src/lib/__tests__/schedules.test.ts),此处只锁组件层拒绝行为。
  it("daily 时间非法(jsdom 归一为空 / 空值)拒绝提交", () => {
    render(<SettingsSchedules />);
    fireEvent.click(screen.getByTestId("schedule-kind-daily"));
    fireEvent.change(screen.getByTestId("schedule-form-prompt"), {
      target: { value: "日报" },
    });
    const timeInput = screen.getByTestId("schedule-form-daily-time") as HTMLInputElement;
    fireEvent.change(timeInput, {
      target: { value: "25:00" },
    });
    // jsdom 归一佐证:非法 time 值进不了组件 state,落为空串分支
    expect(timeInput.value).toBe("");
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(toastWarningMock).toHaveBeenCalled();
    expect(useStore.getState().schedules).toEqual([]);

    // 空值(jsdom 可直写,绕过 type="time" 原生约束)同样拒绝
    toastWarningMock.mockClear();
    fireEvent.change(screen.getByTestId("schedule-form-daily-time"), {
      target: { value: "" },
    });
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(toastWarningMock).toHaveBeenCalled();
    expect(useStore.getState().schedules).toEqual([]);
  });

  it("列表行:启停切换 + 删除", () => {
    useStore.setState({
      schedules: [{
        id: "sch_1", prompt: "检查构建", kind: "interval",
        intervalMinutes: 10, enabled: true, createdAt: 1,
      }],
    });
    render(<SettingsSchedules />);
    fireEvent.click(screen.getByTestId("schedule-toggle-sch_1"));
    expect(useStore.getState().schedules[0]!.enabled).toBe(false);
    fireEvent.click(screen.getByTestId("schedule-delete-sch_1"));
    expect(useStore.getState().schedules).toEqual([]);
  });

  it("字段缺失/非法的脏任务显示「已失效」占位(R4-J2)", () => {
    // 同版本 rehydrate 走 merge 不过 migrate,脏持久化仍可能进 store ——
    // describeKind 不渲染「每  分钟」/「每天  」残句,显示占位文案。
    useStore.setState({
      schedules: [
        { id: "sch_bad_i", prompt: "a", kind: "interval",
          enabled: true, createdAt: 1 }, // 缺 intervalMinutes
        { id: "sch_bad_d", prompt: "b", kind: "daily",
          dailyTime: "25:00", enabled: true, createdAt: 2 }, // 越界
        { id: "sch_ok", prompt: "c", kind: "daily",
          dailyTime: "09:00", enabled: true, createdAt: 3 },
      ],
    });
    render(<SettingsSchedules />);
    const badI = screen.getByTestId("schedule-row-sch_bad_i");
    const badD = screen.getByTestId("schedule-row-sch_bad_d");
    const ok = screen.getByTestId("schedule-row-sch_ok");
    expect(badI.textContent).toContain("已失效");
    expect(badI.textContent).not.toContain("每  分钟");
    expect(badD.textContent).toContain("已失效");
    expect(ok.textContent).toContain("每天 09:00");
    expect(ok.textContent).not.toContain("已失效");
  });

  it("超长 prompt(>32 KiB 字节)提交:截断入库 + toast 告知,不再静默(R6-L3)", () => {
    // jsdom 不强制 maxLength(程序直写 value 绕过),而 UI 的
    // maxLength=32768 是 UTF-16 单元上限 —— 全中文 12000 字 ≈36 KiB
    // 字节,真实输入也能超字节级上限。截断必须与 store/guard 同一把尺,
    // 且 toast 告知用户发生了截断。
    render(<SettingsSchedules />);
    const raw = "巡".repeat(12_000);
    fireEvent.change(screen.getByTestId("schedule-form-prompt"), {
      target: { value: raw },
    });
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(toastWarningMock).toHaveBeenCalledWith(
      expect.stringContaining("截断"),
    );
    const s = useStore.getState().schedules;
    expect(s).toHaveLength(1); // 截断后照常入库,不是拒绝
    expect(s[0]!.prompt).toBe(truncateToUtf8Bytes(raw, 32 * 1024).text);
  });

  it("合法 interval 任务显示「每 10 分钟」而非「已失效」(R5-K8,防条件写反的镜像回归)", () => {
    // R4-J2 只锁了脏任务显示占位;若 describeKind 条件写反,合法任务会
    // 全显示「已失效」而测试照绿 —— 补一条正向断言锁合法分支。
    useStore.setState({
      schedules: [{
        id: "sch_ok_i", prompt: "检查构建", kind: "interval",
        intervalMinutes: 10, enabled: true, createdAt: 1,
      }],
    });
    render(<SettingsSchedules />);
    const row = screen.getByTestId("schedule-row-sch_ok_i");
    expect(row.textContent).toContain("每 10 分钟");
    expect(row.textContent).not.toContain("已失效");
  });

  it("超长 prompt 列表摘要按 code point 截断带「…」(R7,防回退成 String.slice 骑 emoji)", () => {
    // 59 个 ASCII + emoji(占 2 个 UTF-16 单元)+ 10 个 ASCII = 70 个
    // code point。若摘要回退成 String.slice(0, 60),第 60 个 UTF-16 单元
    // 恰好是 emoji 的高位代理,摘要会以孤代理收尾(显示乱码)且 ≠ 期望值。
    const prompt = "a".repeat(59) + "🚀" + "b".repeat(10);
    useStore.setState({
      schedules: [{
        id: "sch_long", prompt, kind: "interval",
        intervalMinutes: 10, enabled: true, createdAt: 1,
      }],
    });
    render(<SettingsSchedules />);
    const summary = screen
      .getByTestId("schedule-row-sch_long")
      .querySelector(".settings-schedules-prompt");
    expect(summary).not.toBeNull();
    expect(summary!.textContent).toBe("a".repeat(59) + "🚀…");
  });

  it("脏真值 enabled(同版本 rehydrate 浅合并路径)checkbox 不勾选(R7,R6-L2 回归锁)", () => {
    // checked={task.enabled === true} 的回归锁:enabled: "yes" 不得显示
    // 勾选,否则 UI 与 isDue 的 fail-closed 判定自相矛盾。
    useStore.setState({
      schedules: [{
        id: "sch_dirty", prompt: "检查构建", kind: "interval",
        intervalMinutes: 10, enabled: "yes" as any, createdAt: 1,
      }],
    });
    render(<SettingsSchedules />);
    expect(screen.getByTestId("schedule-toggle-sch_dirty")).not.toBeChecked();
  });

  it("次数上限:合法值随任务入库;留空 = 不限(v41)", () => {
    render(<SettingsSchedules />);
    fireEvent.change(screen.getByTestId("schedule-form-prompt"), {
      target: { value: "发 10 次 hello" },
    });
    fireEvent.change(screen.getByTestId("schedule-form-max-runs"), {
      target: { value: "10" },
    });
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(useStore.getState().schedules[0]).toMatchObject({ maxRuns: 10 });
    // 提交后输入框清空
    expect(screen.getByTestId("schedule-form-max-runs")).toHaveValue(null);

    // 留空 = 不限(不带 maxRuns 字段)
    fireEvent.change(screen.getByTestId("schedule-form-prompt"), {
      target: { value: "不限次数" },
    });
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(useStore.getState().schedules[1]!.maxRuns).toBeUndefined();
  });

  it("次数上限脏值(0 / 负数)提交拒绝:warning toast,不进 store", () => {
    render(<SettingsSchedules />);
    fireEvent.change(screen.getByTestId("schedule-form-prompt"), {
      target: { value: "x" },
    });
    fireEvent.change(screen.getByTestId("schedule-form-max-runs"), {
      target: { value: "0" },
    });
    fireEvent.click(screen.getByTestId("schedule-form-add"));
    expect(toastWarningMock).toHaveBeenCalled();
    expect(useStore.getState().schedules).toEqual([]);
  });

  it("列表行:有 maxRuns 时显示触发进度 runCount/maxRuns", () => {
    useStore.setState({
      schedules: [
        {
          id: "sch_prog", prompt: "检查构建", kind: "interval",
          intervalMinutes: 10, enabled: true, createdAt: 1,
          maxRuns: 10, runCount: 3,
        },
        {
          id: "sch_nolimit", prompt: "无上限", kind: "interval",
          intervalMinutes: 10, enabled: true, createdAt: 2,
        },
      ],
    });
    render(<SettingsSchedules />);
    const prog = screen.getByTestId("schedule-progress-sch_prog");
    expect(prog.textContent).toContain("3");
    expect(prog.textContent).toContain("10");
    // 无 maxRuns 的行不渲染进度
    expect(screen.queryByTestId("schedule-progress-sch_nolimit")).toBeNull();
  });
});
