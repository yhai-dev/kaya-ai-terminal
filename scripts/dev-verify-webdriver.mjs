// Task 1(设计 §5.1/§5.2):dev-only 嵌入式 WebDriver 的动态端口交接与
// 健康检查。supervisor 是端口的唯一所有者:先持有回环临时 listener 取
// 得端口、启动前释放并立即交给应用(TAURI_WEBDRIVER_PORT),同机 harness
// 串行化该交接 —— 该窗口不伪称原子分配,归属校验由后续 trace proxy 负责。
//
// 红线:这里的一切请求只打调用方显式给出的回环端口;默认 4445 只出现在
// 测试的探针断言里,生产路径永不触碰(交接失败 = startup_failed,绝不
// 回退共享端口)。
import { createServer } from "node:http";

const STATUS_PATH = "/status";

/** 预约一个回环动态端口,release 前端口由本预约独占持有(幂等)。 */
export async function reserveWebDriverPort() {
  // 永不 accept 业务请求:纯占位 listener,证明端口可用并持有交接所有权。
  const listener = createServer((_req, res) => {
    res.writeHead(503);
    res.end();
  });
  await new Promise((resolve, reject) => {
    listener.once("error", reject);
    listener.listen(0, "127.0.0.1", resolve);
  });
  const address = listener.address();
  if (!address || typeof address === "string") {
    listener.close();
    throw new Error("startup_failed: reserveWebDriverPort 无实际端口");
  }
  let released = false;
  return {
    port: address.port,
    /** 释放交接窗口;幂等,重复调用无副作用。 */
    async release() {
      if (released) return;
      released = true;
      await new Promise((resolve) => listener.close(resolve));
    },
  };
}

function assertValidPort(port) {
  if (!Number.isInteger(port) || port < 1 || port > 65535) {
    throw new TypeError(`invalid webdriver port: ${JSON.stringify(port)}`);
  }
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/**
 * 轮询本运行嵌入式 WebDriver 的 GET /status,ready 即返回。
 * 只打 127.0.0.1:<port>/status:健康检查路径不会创建 session,也不
 * 接受任何上游 URL / redirect。超时或端口被非 WebDriver 服务占用都
 * 报 startup_failed(插件端口冲突不能返回 running)。
 */
export async function waitForWebDriver({ port, timeoutMs = 30_000, fetchImpl = fetch } = {}) {
  assertValidPort(port);
  if (!(timeoutMs > 0)) throw new TypeError("timeoutMs must be positive");
  if (typeof fetchImpl !== "function") throw new TypeError("fetchImpl must be a function");
  const url = `http://127.0.0.1:${port}${STATUS_PATH}`;
  const deadline = Date.now() + timeoutMs;
  let lastError = null;
  for (;;) {
    const remaining = deadline - Date.now();
    if (remaining <= 0) break;
    try {
      const res = await fetchImpl(url, {
        signal: AbortSignal.timeout(Math.min(2_000, remaining)),
      });
      if (res.ok) {
        const body = await res.json().catch(() => null);
        // W3C WebDriver /status 契约:value.ready === true 才算就绪。
        if (body?.value?.ready === true) return { status: "ready" };
      }
    } catch (error) {
      lastError = error;
    }
    await sleep(Math.min(200, Math.max(0, deadline - Date.now())));
  }
  const cause = lastError ? `: ${lastError.message ?? lastError}` : "";
  throw new Error(`startup_failed: webdriver /status not ready on 127.0.0.1:${port}${cause}`);
}
