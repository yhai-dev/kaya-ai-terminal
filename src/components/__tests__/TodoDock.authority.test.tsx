import { act, render, screen } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { invokeMock } from "../../test/setup";
import {
  coordinationCutoverComplete, coordinationCutoverStatus, coordinationSchedulingAuthority,
  type SchedulingAuthoritySnapshot,
} from "../../lib/coordination";
import { TodoDock } from "../TodoDock";

vi.mock("../CoordinationWorkDock", () => ({ CoordinationWorkDock: () => <div>可靠工作视图</div> }));

it("complete 已提交但回执丢失后，status 回读恢复已挂载 Dock", async () => {
  invokeMock.mockImplementation((command) => {
    if (command === "coordination_scheduling_authority") return Promise.resolve({ authority: "migrating", writer_epoch: 1, tombstone: true });
    if (command === "coordination_cutover_complete") return Promise.reject(new Error("receipt lost"));
    if (command === "coordination_cutover_status") return Promise.resolve({ snapshot: { authority: "coordination", writer_epoch: 1, tombstone: true } });
    return Promise.resolve(undefined);
  });
  render(<TodoDock />);
  await act(async () => {});
  await act(async () => {
    await expect(coordinationCutoverComplete(1)).rejects.toThrow("receipt lost");
    await coordinationCutoverStatus();
  });
  expect(screen.getByText("可靠工作视图")).toBeInTheDocument();
});

it("初始 authority 读取失败后，后续成功读取恢复 Dock", async () => {
  invokeMock.mockRejectedValueOnce(new Error("unavailable"));
  render(<TodoDock />);
  await act(async () => {});
  invokeMock.mockResolvedValue({ authority: "coordination", writer_epoch: 1, tombstone: true });
  await act(async () => { await coordinationSchedulingAuthority(); });
  expect(screen.getByText("可靠工作视图")).toBeInTheDocument();
});

it("较旧 status 回读不能覆盖同 epoch 较新的成功回读", async () => {
  invokeMock.mockResolvedValue({ authority: "migrating", writer_epoch: 1, tombstone: true });
  render(<TodoDock />);
  await act(async () => {});
  let release!: (value: unknown) => void;
  invokeMock.mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }));
  const oldRead = coordinationCutoverStatus();
  invokeMock.mockResolvedValue({ snapshot: { authority: "coordination", writer_epoch: 1, tombstone: true } });
  await act(async () => { await coordinationCutoverStatus(); });
  await act(async () => {
    release({ snapshot: { authority: "migrating", writer_epoch: 1, tombstone: true } });
    await oldRead;
  });
  expect(screen.getByText("可靠工作视图")).toBeInTheDocument();
});

it("已完成 mutation 不被在其等待期间启动的旧快照回读降级", async () => {
  invokeMock.mockResolvedValue({ authority: "migrating", writer_epoch: 1, tombstone: true });
  render(<TodoDock />);
  await act(async () => {});
  let complete!: (value: unknown) => void;
  let read!: (value: unknown) => void;
  invokeMock.mockImplementationOnce(() => new Promise((resolve) => { complete = resolve; }));
  const mutation = coordinationCutoverComplete(1);
  invokeMock.mockImplementationOnce(() => new Promise((resolve) => { read = resolve; }));
  const readback = coordinationCutoverStatus();
  await act(async () => {
    complete({ snapshot: { authority: "coordination", writer_epoch: 1, tombstone: true } });
    await mutation;
    read({ snapshot: { authority: "migrating", writer_epoch: 1, tombstone: true } });
    await readback;
  });
  expect(screen.getByText("可靠工作视图")).toBeInTheDocument();
});

it("高 epoch 回读可推进迁移，低 epoch 的较新请求不可倒灌", async () => {
  invokeMock.mockResolvedValue({ authority: "coordination", writer_epoch: 1, tombstone: true });
  render(<TodoDock />);
  await act(async () => {});
  invokeMock.mockResolvedValue({ snapshot: { authority: "migrating", writer_epoch: 2, tombstone: true } });
  await act(async () => { await coordinationCutoverStatus(); });
  expect(screen.getByRole("status")).toHaveTextContent("正在迁移");
  invokeMock.mockResolvedValue({ snapshot: { authority: "coordination", writer_epoch: 1, tombstone: true } });
  await act(async () => { await coordinationCutoverStatus(); });
  expect(screen.getByRole("status")).toHaveTextContent("正在迁移");
});

it("后发读取失败不阻断先发读取的有效恢复", async () => {
  invokeMock.mockResolvedValue({ authority: "migrating", writer_epoch: 1, tombstone: true });
  render(<TodoDock />);
  await act(async () => {});
  let release!: (value: unknown) => void;
  invokeMock.mockImplementationOnce(() => new Promise((resolve) => { release = resolve; }));
  const oldRead = coordinationCutoverStatus();
  invokeMock.mockRejectedValueOnce(new Error("unavailable"));
  await expect(coordinationCutoverStatus()).rejects.toThrow("unavailable");
  await act(async () => {
    release({ snapshot: { authority: "coordination", writer_epoch: 1, tombstone: true } });
    await oldRead;
  });
  expect(screen.getByText("可靠工作视图")).toBeInTheDocument();
});

it("同 epoch 的初始 migrating 迟到读取不覆盖已订阅的 coordination", async () => {
  let resolveOld!: (value: SchedulingAuthoritySnapshot) => void;
  invokeMock.mockImplementation((command) => {
    if (command === "coordination_scheduling_authority") return new Promise<SchedulingAuthoritySnapshot>((resolve) => { resolveOld = resolve; });
    if (command === "coordination_cutover_complete") return Promise.resolve({ snapshot: { authority: "coordination", writer_epoch: 1, tombstone: true } });
    return Promise.resolve(undefined);
  });
  render(<TodoDock />);
  await act(async () => { await coordinationCutoverComplete(1); });
  expect(screen.getByText("可靠工作视图")).toBeInTheDocument();
  await act(async () => { resolveOld({ authority: "migrating", writer_epoch: 1, tombstone: true }); });
  expect(screen.getByText("可靠工作视图")).toBeInTheDocument();
});
