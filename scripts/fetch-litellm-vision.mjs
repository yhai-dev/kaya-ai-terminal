#!/usr/bin/env node
/**
 * fetch-litellm-vision.mjs — 从 LiteLLM 上游蒸馏「模型 → 是否支持图片输入」快照,
 * 产物 src/lib/data/litellmVision.json 提交进 git(与 docs/agents/ 快照先例一致),
 * 供 src/lib/imageCapability.ts 的能力判定查表(2026-10-03 设计修订:能力判定
 * 从「手写静态表按名字猜」改为「LiteLLM supports_vision 数据对齐 + 用户在模型库
 * 条目上的三态声明优先」)。
 *
 * 用法:
 *   node scripts/fetch-litellm-vision.mjs          # 抓取 + 蒸馏 + 写盘
 *   node scripts/fetch-litellm-vision.mjs --check  # 不写盘,重新抓取蒸馏后与仓库
 *                                                  # 快照比对,漂移时退出码 1
 *
 * 数据源:https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json
 * (~4400 条目;2026-10-03 实测 1755 个 supports_vision===true、457 个 false、
 * 其余缺失该字段 —— 缺失一律不进快照,查询侧落 unknown 不猜 no)。
 *
 * 蒸馏规则:
 *   - 只收 supports_vision 严格为 true / false 的条目;顶层 sample_spec 跳过。
 *   - key 归一化:小写 + 取最后一个 "/" 之后的片段
 *     (「bedrock/ap-northeast-1/deepseek.v3.2」→「deepseek.v3.2」,
 *      「azure_ai/deepseek-v4-flash」→「deepseek-v4-flash」,「gpt-4o」原样)。
 *     与 imageCapability.ts 查询侧的归一化口径一致(那里有测试锁死)。
 *   - 多 provider 撞同名归一 id 时 **true 优先**:false 误杀的方向是发送被
 *     客户端硬阻断(用户必须用「不支持」声明才能解开,伤害大);true 误判的
 *     方向是放行后上游 400 明确报错(有 400 引导文案兜底,可接受)。
 *     这是拍板过的权衡,不要改成 false 优先。
 *
 * 产物形状(按 key 排序,_meta 供追溯):
 *   { "_meta": { "source": <url>, "fetched_at": <ISO 日期>, "entries": N },
 *     "models": { "gpt-4o": true, ... } }
 *
 * 代理兜底(与 fetch-agent-docs.mjs 同款,2026-09-19 起):Node 内置 fetch
 * (undici)不读 HTTP_PROXY/HTTPS_PROXY;策略 = 直连优先,网络层失败(DNS /
 * 超时 / 连接拒绝 —— HTTP 状态码错误不算)或 403 时经 HTTP CONNECT 代理重试
 * 一次。代理解析顺序:KAYA_FETCH_PROXY > HTTPS_PROXY > https_proxy >
 * HTTP_PROXY > http_proxy;未配置任何代理环境变量时默认直连(不硬编码本机端口);
 * 显式直连:KAYA_FETCH_PROXY=direct(或 none / 空串)。
 *
 * 仅使用 Node 18+ 内置模块,无 npm 依赖。本脚本仅开发期使用,不进应用运行时。
 */

import http from 'node:http';
import tls from 'node:tls';
import { readFile, writeFile, mkdir } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const OUT_FILE = path.join(REPO_ROOT, 'src', 'lib', 'data', 'litellmVision.json');
const SOURCE_URL =
  'https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json';
const FETCHED_DATE = new Date().toISOString().slice(0, 10);

const UA = { 'User-Agent': 'kaya-fetch-litellm-vision (vision capability snapshot tool)' };

// ---------------------------------------------------------------------------
// 蒸馏(纯函数,node --test 直接测;见 scripts/fetch-litellm-vision.test.mjs)
// ---------------------------------------------------------------------------

/** LiteLLM 原始条目 key → 归一 id:小写 + 最后一个 "/" 之后的片段。 */
export function normalizeModelKey(key) {
  const lower = String(key).trim().toLowerCase();
  const idx = lower.lastIndexOf('/');
  return idx === -1 ? lower : lower.slice(idx + 1);
}

/**
 * 蒸馏:LiteLLM model_prices JSON(顶层对象)→ { "<归一 id>": true|false }。
 * 只收 supports_vision 严格布尔;撞名 true 优先(见文件头权衡说明)。
 */
export function distillVision(raw) {
  const out = {};
  for (const [key, entry] of Object.entries(raw)) {
    if (key === 'sample_spec' || entry === null || typeof entry !== 'object') continue;
    const sv = entry.supports_vision;
    if (sv !== true && sv !== false) continue;
    const nk = normalizeModelKey(key);
    if (!nk) continue;
    // true 优先:已 true 的不许被后续 false 打回(误杀方向是硬阻断)。
    out[nk] = out[nk] === true ? true : sv;
  }
  return out;
}

/** 渲染产物 JSON 文本(models 按 key 排序;末尾换行)。 */
export function renderSnapshot(models, { source = SOURCE_URL, fetchedAt = FETCHED_DATE } = {}) {
  const sorted = Object.fromEntries(
    Object.entries(models).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0)),
  );
  const doc = {
    _meta: { source, fetched_at: fetchedAt, entries: sorted ? Object.keys(sorted).length : 0 },
    models: sorted,
  };
  return JSON.stringify(doc, null, 2) + '\n';
}

/** --check 比对:忽略 fetched_at(每次运行都会变),其余逐字节一致。 */
export function snapshotEqual(aText, bText) {
  const strip = (t) => {
    const doc = JSON.parse(t);
    if (doc._meta) delete doc._meta.fetched_at;
    return doc;
  };
  try {
    return JSON.stringify(strip(aText)) === JSON.stringify(strip(bText));
  } catch {
    return false;
  }
}

// ---------------------------------------------------------------------------
// 抓取(代理兜底逻辑拷贝自 fetch-agent-docs.mjs,2026-09-19/20 的实测结论
// 一并保留 —— 两处实现保持同构,改一边记得看另一边)
// ---------------------------------------------------------------------------

export function resolveProxy(env = process.env) {
  const explicit = env.KAYA_FETCH_PROXY;
  if (explicit !== undefined) {
    const v = explicit.trim();
    if (v === '' || v.toLowerCase() === 'direct' || v.toLowerCase() === 'none') return null;
    return v;
  }
  for (const key of ['HTTPS_PROXY', 'https_proxy', 'HTTP_PROXY', 'http_proxy']) {
    const v = env[key]?.trim();
    if (v) return v;
  }
  return null;
}

// 日志里只打印脱敏后的代理地址(剥掉 userinfo,防凭据进 console/CI 日志)
function redactProxyUrl(proxyUrl) {
  try {
    const u = new URL(proxyUrl);
    return `${u.protocol}//${u.host}`;
  } catch {
    return '<invalid proxy url>';
  }
}

// chunked 响应体解码(代理通道用)。必须见到 0 长度终止块才算完整。
function decodeChunked(buf) {
  const out = [];
  let pos = 0;
  let terminated = false;
  while (pos < buf.length) {
    const lineEnd = buf.indexOf('\r\n', pos);
    if (lineEnd === -1) break;
    const size = parseInt(buf.subarray(pos, lineEnd).toString('latin1').split(';')[0], 16);
    if (!Number.isFinite(size) || size < 0) break;
    if (size === 0) {
      terminated = true;
      break;
    }
    if (lineEnd + 2 + size + 2 > buf.length) break; // 数据块不完整
    out.push(buf.subarray(lineEnd + 2, lineEnd + 2 + size));
    pos = lineEnd + 2 + size + 2; // 数据块 + 结尾 CRLF
  }
  if (!terminated) {
    throw new Error('chunked 响应体被截断(未见到 0 长度终止块)');
  }
  return Buffer.concat(out);
}

// 经 HTTP CONNECT 代理发一次 GET(仅 https 目标)。不能用 https.request 的
// createConnection 模式(实测被静默忽略),改为 CONNECT 隧道 + TLS 之上手写
// HTTP/1.1(Connection: close,读到 EOF 即完整响应)。
function proxyHttpRequest(url, proxyUrl, { headers = {}, timeoutMs = 30_000 } = {}) {
  return new Promise((resolve, reject) => {
    const target = new URL(url);
    if (target.protocol !== 'https:') {
      reject(new Error(`代理仅支持 https 目标: ${url}`));
      return;
    }
    const proxy = new URL(proxyUrl);
    const proxyLabel = redactProxyUrl(proxyUrl);
    let done = false;
    const fail = (e) => {
      if (!done) {
        done = true;
        reject(e);
      }
    };
    const connectHeaders = {};
    if (proxy.username || proxy.password) {
      const creds = `${decodeURIComponent(proxy.username)}:${decodeURIComponent(proxy.password)}`;
      connectHeaders['Proxy-Authorization'] =
        `Basic ${Buffer.from(creds, 'utf8').toString('base64')}`;
    }
    const connectReq = http.request({
      host: proxy.hostname,
      port: Number(proxy.port) || (proxy.protocol === 'https:' ? 443 : 80),
      method: 'CONNECT',
      path: `${target.hostname}:${target.port || 443}`,
      headers: connectHeaders,
      timeout: timeoutMs,
    });
    connectReq.on('connect', (res, socket) => {
      if (res.statusCode !== 200) {
        socket.destroy();
        fail(new Error(`代理 CONNECT 被拒: HTTP ${res.statusCode}(${proxyLabel})`));
        return;
      }
      const tlsSocket = tls.connect({ socket, servername: target.hostname });
      const timer = setTimeout(() => {
        tlsSocket.destroy();
        fail(new Error(`代理请求超时(${timeoutMs}ms): ${url}`));
      }, timeoutMs);
      tlsSocket.on('error', (e) => {
        clearTimeout(timer);
        fail(e);
      });
      tlsSocket.on('secureConnect', () => {
        const lines = [
          `GET ${target.pathname}${target.search} HTTP/1.1`,
          `Host: ${target.host}`,
          ...Object.entries({ ...UA, ...headers }).map(([k, v]) => `${k}: ${v}`),
          'Connection: close',
          '\r\n',
        ];
        tlsSocket.write(lines.join('\r\n'));
        const chunks = [];
        tlsSocket.on('data', (c) => chunks.push(c));
        tlsSocket.on('close', () => {
          clearTimeout(timer);
          if (done) return;
          done = true;
          const buf = Buffer.concat(chunks);
          const sep = buf.indexOf('\r\n\r\n');
          if (sep === -1) {
            reject(new Error(`代理响应畸形(未找到头部结束): ${url}`));
            return;
          }
          const headLines = buf.subarray(0, sep).toString('latin1').split('\r\n');
          const status = Number(headLines[0].split(' ')[1]) || 0;
          const respHeaders = {};
          for (const l of headLines.slice(1)) {
            const i = l.indexOf(':');
            if (i > 0) respHeaders[l.slice(0, i).trim().toLowerCase()] = l.slice(i + 1).trim();
          }
          let body = buf.subarray(sep + 4);
          if ((respHeaders['transfer-encoding'] || '').toLowerCase().includes('chunked')) {
            try {
              body = decodeChunked(body);
            } catch (e) {
              reject(new Error(`${e.message}: ${url}`));
              return;
            }
          } else if (respHeaders['content-length'] !== undefined) {
            const declared = Number(respHeaders['content-length']);
            if (Number.isFinite(declared) && body.length !== declared) {
              reject(
                new Error(
                  `代理响应体不完整(Content-Length ${declared},实际 ${body.length}): ${url}`,
                ),
              );
              return;
            }
          }
          resolve({ status, headers: respHeaders, text: body.toString('utf8') });
        });
      });
    });
    connectReq.on('timeout', () => connectReq.destroy(new Error(`代理 CONNECT 超时: ${proxyLabel}`)));
    connectReq.on('error', (e) => fail(new Error(`代理不可达 ${proxyLabel}: ${e.message}`)));
    connectReq.end();
  });
}

async function fetchViaProxy(url, proxyUrl, { headers = {}, redirectsLeft = 5 } = {}) {
  const res = await proxyHttpRequest(url, proxyUrl, { headers });
  if (
    [301, 302, 303, 307, 308].includes(res.status) &&
    res.headers.location &&
    redirectsLeft > 0
  ) {
    const next = new URL(res.headers.location, url).toString();
    return fetchViaProxy(next, proxyUrl, { headers, redirectsLeft: redirectsLeft - 1 });
  }
  if (res.status < 200 || res.status >= 300) {
    throw Object.assign(new Error(`HTTP ${res.status} for ${url}(经代理)`), {
      status: res.status,
      noRetry: res.status >= 400 && res.status < 500,
    });
  }
  return res.text;
}

async function fetchText(url, { headers = {}, retries = 2 } = {}) {
  let lastErr = null;
  for (let attempt = 0; attempt <= retries; attempt++) {
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), 30_000);
    try {
      const res = await fetch(url, { headers: { ...UA, ...headers }, signal: ctrl.signal });
      if (!res.ok) {
        throw Object.assign(new Error(`HTTP ${res.status} for ${url}`), {
          status: res.status,
          noRetry: res.status >= 400 && res.status < 500,
        });
      }
      return await res.text();
    } catch (err) {
      lastErr = err;
      if (err.noRetry || attempt === retries) break;
      await new Promise((r) => setTimeout(r, 1000 * (attempt + 1)));
    } finally {
      clearTimeout(timer);
    }
  }
  // HTTP 状态码错误(403 除外)说明上游可达,不经代理重试;网络层失败与
  // 403(出口 IP/UA 被拦)走代理兜底(与 fetch-agent-docs.mjs 同款口径)。
  if (lastErr.status && lastErr.status !== 403) throw lastErr;
  const proxy = resolveProxy();
  if (!proxy) throw lastErr;
  console.warn(`  直连失败(${lastErr.message}),经代理 ${redactProxyUrl(proxy)} 重试: ${url}`);
  try {
    return await fetchViaProxy(url, proxy, { headers });
  } catch (proxyErr) {
    if (proxyErr.status) throw proxyErr;
    console.warn(`  代理重试也失败: ${proxyErr.message}`);
    throw lastErr;
  }
}

// ---------------------------------------------------------------------------
// 主流程
// ---------------------------------------------------------------------------

async function main() {
  const checkMode = process.argv.slice(2).includes('--check');

  console.log(`抓取 LiteLLM model prices: ${SOURCE_URL}`);
  const text = await fetchText(SOURCE_URL);
  let raw;
  try {
    raw = JSON.parse(text);
  } catch (e) {
    throw new Error(`上游返回非 JSON(站点结构可能已变化): ${e.message}`);
  }
  const models = distillVision(raw);
  const count = Object.keys(models).length;
  // 健康闸:蒸馏结果异常小说明上游字段结构变了,宁可失败也不写烂快照。
  if (count < 100) {
    throw new Error(`蒸馏结果只有 ${count} 条(预期 >1000),上游结构可能已变化,拒绝写盘`);
  }
  const snapshot = renderSnapshot(models);
  console.log(`蒸馏 ${count} 条(true 优先合并后),体积 ${(Buffer.byteLength(snapshot, 'utf8') / 1024).toFixed(1)} KB`);

  if (checkMode) {
    let existing = null;
    try {
      existing = await readFile(OUT_FILE, 'utf8');
    } catch {
      /* 文件不存在 */
    }
    if (existing === null) {
      console.log('--check: 快照不存在(应新增 src/lib/data/litellmVision.json)');
      process.exit(1);
    }
    if (!snapshotEqual(existing, snapshot)) {
      console.log('--check: 上游 LiteLLM 数据与仓库快照有漂移,运行 node scripts/fetch-litellm-vision.mjs 刷新');
      process.exit(1);
    }
    console.log('--check: 快照与上游一致');
    return;
  }

  await mkdir(path.dirname(OUT_FILE), { recursive: true });
  await writeFile(OUT_FILE, snapshot, 'utf8');
  console.log(`写入 ${path.relative(REPO_ROOT, OUT_FILE)}`);
}

const isMain = process.argv[1] && fileURLToPath(import.meta.url) === path.resolve(process.argv[1]);
if (isMain) {
  main().catch((err) => {
    console.error(`抓取失败: ${err.message}`);
    process.exit(1);
  });
}
