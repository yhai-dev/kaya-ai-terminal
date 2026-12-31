import { describe, it, expect, vi, beforeEach } from "vitest";
import { streamText } from "ai";
import { invokeMock } from "../../test/setup";
import { useStore } from "../store";
import { buildJudgeModel } from "../llm";
import { createJudgeFetch } from "../judgeTransport";
import { evaluateLlmJudge } from "../auditEval";
import wire from "../../../tests/fixtures/audit-judge-wire.json";

beforeEach(() => {
  useStore.setState({
    llm: {
      ...useStore.getInitialState().llm,
      provider: "openai-compatible",
      apiKey: wire.request.api_key,
      baseUrl: "https://judge.test/v1",
      model: "normal-model",
      reasoningModel: "judge-reasoner",
    },
    activeModelId: "builtin",
    modelLibraryProviders: [],
  });
});

describe("audit judge Rust transport", () => {
  it("real SDK sends only judge IPC and preserves text and reasoning SSE", async () => {
    const webFetch = vi.spyOn(globalThis, "fetch").mockRejectedValue(new Error("WebView network forbidden"));
    invokeMock.mockImplementation(async (command) => {
      if (command === "audit_judge_reserve") return "request-1";
      if (command === "audit_judge_fetch") return wire.response;
      throw new Error("unexpected command");
    });
    const model = buildJudgeModel()!;
    const result = streamText({
      model,
      messages: [{ role: "user", content: "audit fixture" }],
      maxRetries: 0,
    });
    expect(await result.text).toBe('{"ok":true}');
    expect(await result.reasoningText).toBe("checked privacy");
    expect(invokeMock).toHaveBeenCalledWith("audit_judge_fetch", {
      requestId: "request-1",
      args: expect.objectContaining({ url: wire.request.url, api_key: wire.request.api_key }),
    });
    const sent = invokeMock.mock.calls.find(([c]) => c === "audit_judge_fetch")![1] as { args: { body: string } };
    expect(JSON.parse(sent.args.body)).toMatchObject(JSON.parse(wire.request.body));
    expect(webFetch).not.toHaveBeenCalled();
  });
});

const requestInit = (signal?: AbortSignal): RequestInit => ({
  method: "POST", body: wire.request.body, signal,
});

it("rejects aborted requests before reservation", async () => {
  const abort = new AbortController();
  abort.abort();
  await expect(createJudgeFetch("key")(wire.request.url, requestInit(abort.signal)))
    .rejects.toHaveProperty("name", "AbortError");
  expect(invokeMock).not.toHaveBeenCalled();
});

it("abort before reserve response cancels the eventual id without sending fetch", async () => {
  let reserved!: (id: string) => void;
  invokeMock.mockImplementation((command) => command === "audit_judge_reserve"
    ? new Promise((resolve) => { reserved = resolve; }) : Promise.resolve());
  const abort = new AbortController();
  const request = createJudgeFetch("key")(wire.request.url, requestInit(abort.signal));
  abort.abort();
  await expect(request).rejects.toHaveProperty("name", "AbortError");
  reserved("early-abort");
  await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledWith("audit_judge_cancel", { requestId: "early-abort" }));
  expect(invokeMock.mock.calls.some(([c]) => c === "audit_judge_fetch")).toBe(false);
});

it("abort during fetch cancels Rust once and discards late response", async () => {
  let respond!: (response: typeof wire.response) => void;
  invokeMock.mockImplementation((command) => {
    if (command === "audit_judge_reserve") return Promise.resolve("active");
    if (command === "audit_judge_fetch") return new Promise((resolve) => { respond = resolve; });
    return Promise.resolve();
  });
  const abort = new AbortController();
  const request = createJudgeFetch("key")(wire.request.url, requestInit(abort.signal));
  await vi.waitFor(() => expect(respond).toBeTypeOf("function"));
  abort.abort();
  await expect(request).rejects.toHaveProperty("name", "AbortError");
  respond(wire.response);
  await Promise.resolve();
  expect(invokeMock.mock.calls.filter(([c]) => c === "audit_judge_cancel")).toEqual([
    ["audit_judge_cancel", { requestId: "active" }],
  ]);
});

it("abort after success does not retain listeners or issue a late cancel", async () => {
  invokeMock.mockImplementation(async (command) => command === "audit_judge_reserve" ? "done" : wire.response);
  const abort = new AbortController();
  const response = await createJudgeFetch("key")(wire.request.url, requestInit(abort.signal));
  expect(response.status).toBe(200);
  abort.abort();
  expect(invokeMock.mock.calls.some(([c]) => c === "audit_judge_cancel")).toBe(false);
});

it("sanitizes IPC failure details and never falls back to WebView fetch", async () => {
  const webFetch = vi.spyOn(globalThis, "fetch");
  invokeMock.mockRejectedValue("URL https://secret.example/sk-key leaked transcript");
  await expect(createJudgeFetch("key")(wire.request.url, requestInit()))
    .rejects.toThrow("audit_judge_transport_failed");
  expect(webFetch).not.toHaveBeenCalled();
});

it("forwards fixed backend error categories", async () => {
  invokeMock.mockRejectedValue("audit_judge_proxy_unavailable");
  await expect(createJudgeFetch("key")(wire.request.url, requestInit()))
    .rejects.toThrow("audit_judge_proxy_unavailable");
});

it("real SDK failures never log their transcript, key, or URL", async () => {
  const errorLog = vi.spyOn(console, "error").mockImplementation(() => {});
  const privateText = `private audit transcript ${wire.request.api_key} ${wire.request.url}`;
  invokeMock.mockImplementation(async (command) => command === "audit_judge_reserve" ? "failure" : {
    status: 401, content_type: "application/json",
    body: '{"error":{"message":"audit_judge_upstream_error","type":"upstream_error"}}',
  });
  // 用真实 SDK 先确认错误对象确实携带请求正文与 URL，避免只测固定 mock 异常。
  let sdkError: unknown;
  const sdk = streamText({
    model: buildJudgeModel()!, messages: [{ role: "user", content: privateText }],
    maxRetries: 0, onError: ({ error }) => { sdkError = error; },
  });
  await expect(sdk.text).rejects.toThrow();
  const sensitiveError = JSON.stringify(sdkError);
  for (const value of [privateText, wire.request.api_key, wire.request.url]) {
    expect(sensitiveError).toContain(value);
  }
  const result = await evaluateLlmJudge([{
    kind: "user-input", ts: 0, sessionId: "test", text: privateText,
  }], buildJudgeModel()!);
  expect(result.ok).toBe(false);
  expect(errorLog).not.toHaveBeenCalled();
  const report = JSON.stringify(result);
  for (const privateValue of [privateText, wire.request.api_key, wire.request.url]) {
    expect(report).not.toContain(privateValue);
  }
});

it("audit evaluator with real SDK preserves normal result and reasoning", async () => {
  invokeMock.mockImplementation(async (command) => command === "audit_judge_reserve" ? "evaluated" : wire.response);
  const result = await evaluateLlmJudge([], buildJudgeModel()!);
  expect(result).toMatchObject({ ok: true, cot: "checked privacy", rawResponse: '{"ok":true}' });
});

it("rejects unrecognized strings even when they resemble a judge error code", async () => {
  invokeMock.mockRejectedValue("audit_judge_private_key");
  await expect(createJudgeFetch("key")(wire.request.url, requestInit()))
    .rejects.toThrow("audit_judge_transport_failed");
});

it.each([204, 205, 304])("preserves bodyless HTTP status %s without throwing Response constructor errors", async (status) => {
  invokeMock.mockImplementation(async (command) => command === "audit_judge_reserve" ? "bodyless" : {
    status, content_type: "application/json", body: "",
  });
  const response = await createJudgeFetch("key")(wire.request.url, requestInit());
  expect(response.status).toBe(status);
  expect(await response.text()).toBe("");
});
