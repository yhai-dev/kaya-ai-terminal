#!/usr/bin/env node
/**
 * fetch-agent-docs.mjs — 抓取 4 个编程 agent 的官方文档,生成 markdown 快照到 docs/agents/<id>/。
 *
 * 用法:
 *   node scripts/fetch-agent-docs.mjs                  # 抓取全部 agent 并写盘
 *   node scripts/fetch-agent-docs.mjs --agent opencode # 只抓某一个 agent
 *   node scripts/fetch-agent-docs.mjs --check          # 不写盘,比对线上内容与本地快照,
 *                                                      # 有漂移(新增/变更/缺失)时退出码为 1
 *
 * 抓取源(每个 agent 支持多源,按顺序尝试,官方优先、镜像兜底):
 *   - opencode:    https://opencode.ai/docs/ 的 sitemap 发现页面,每页加 .md 后缀
 *                  直接返回纯 markdown(2026-08-20 实测 200 text/plain)。
 *   - claude-code: 官方站 code.claude.com 本机不可达,走 GitHub 社区镜像
 *                  (ericbuess/claude-code-docs 逐日同步官方文档;备选
 *                  thevibeworks/claude-code-docs、seilk/claude-code-docs),
 *                  经 api.github.com 的 git trees API 列目录、contents API
 *                  (Accept: application/vnd.github.raw)取文件内容。
 *                  注意:GitHub 未认证请求限速 60 次/小时,一次全量抓取约用 7 次。
 *   - kimi-code:   https://www.kimi.com/code/docs/ 仅 HTML(VitePress SSG),
 *                  从页面里的 __VP_HASH_MAP__ 发现页面清单,抓 .html 后做
 *                  简单 HTML→markdown 转换(提取 <main> 正文,去导航/页脚)。
 *   - codex:       learn.chatgpt.com/docs/**.md 直链返回纯 markdown
 *                  (2026-09-08:旧 developers.openai.com/codex/<page>.md 一律
 *                  308 跳转到 learn.chatgpt.com,故直接收新址;显式 URL 列表
 *                  逐页抓,url-list 源)。只收 usage 相关页。
 *
 * 收录范围:只收 usage 相关页面(斜杠命令、CLI 参数、快捷键、配置、权限、
 * memory、MCP、插件/hooks、故障排除等),不收 API/SDK 参考、changelog、营销页。
 * 体积预算:每 agent ≤ 300 KB(超出打印警告,裁低价值页),全部快照
 * ≤ 2 MB(与 kaya-core/build.rs 的嵌入上限 MAX_AGENT_DOCS_BYTES 对齐;
 * 2026-08-25 由 1 MB 上调至 1.5 MB:claude-code 官方 env-vars 参考页
 * 单页 466 KB;2026-09-08 再上调至 2 MB:新增 codex 5 页后总量 1.54 MB,
 * 旧上限余量不足 3 KB)。
 *
 * 每个快照文件头部注入两行注释:来源 URL 与抓取日期,供 LLM 如实说明时效。
 * 本脚本仅开发/构建期按需运行,不进应用运行时;生成的详情快照由 .gitignore
 * 忽略、不提交进仓库,本地抓取后由 crates/kaya-core/build.rs 自动内嵌。
 *
 * 代理兜底(2026-09-19):Node 内置 fetch(undici)不读 HTTP_PROXY/HTTPS_PROXY
 * 环境变量,部分网络环境抓 GitHub/OpenAI 系源会直连失败。策略:直连优先;
 * 网络层失败(DNS / 超时 / 连接拒绝 —— HTTP 状态码错误不算,上游可达)
 * 时经 HTTP CONNECT 代理重试一次;403 例外也走代理(2026-09-20:出口
 * IP/UA 被 Cloudflare 类按 bot 拦同样是 403,与 404「页面不存在」不同,
 * 换出口可能就成,实测 learn.chatgpt.com 直连 403、代理 200)。代理地址解析顺序:
 * KAYA_FETCH_PROXY > HTTPS_PROXY > https_proxy > HTTP_PROXY > http_proxy;
 * 未配置任何代理环境变量时默认直连(不硬编码本机端口);显式直连:
 * KAYA_FETCH_PROXY=direct(或 none / 空串)。代理也失败时抛原始直连错误,
 * 不掩盖真实原因。代理仅支持明文 HTTP 的 CONNECT 代理(如 Clash/v2ray
 * 的 HTTP inbound)—— proxyHttpRequest 用 node:http 与代理通信,https://
 * 代理不支持;URL 可带 user:pass(经 Proxy-Authorization 发给代理),
 * 日志一律打印剥掉 userinfo 的脱敏形态。
 *
 * 仅使用 Node 18+ 内置模块(全局 fetch / node:http / node:https /
 * node:tls / node:fs / node:path),无 npm 依赖。
 */

import http from 'node:http';
import tls from 'node:tls';
import { realpathSync } from 'node:fs';
import { mkdir, readFile, readdir, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const OUT_BASE = path.join(REPO_ROOT, 'docs', 'agents');
const FETCHED_DATE = new Date().toISOString().slice(0, 10);

// 体积预算(设计 spec §1):每 agent ≤ 300 KB(警告级),总量与
// kaya-core/build.rs 的 MAX_AGENT_DOCS_BYTES(2 MiB,2026-09-08 上调)
// 对齐
const PER_AGENT_BUDGET = 300 * 1024;
const TOTAL_BUDGET = 2048 * 1024;

// ---------------------------------------------------------------------------
// 抓取配置
// ---------------------------------------------------------------------------

const AGENTS = {
  opencode: {
    sources: [
      {
        kind: 'opencode-md',
        sitemap: 'https://opencode.ai/docs/sitemap-0.xml',
        pageUrl: (page) => `https://opencode.ai/docs/${page}.md`,
        // 只收 usage 相关页;不收 sdk/server/acp/enterprise/github/gitlab/web/zen 等
        // index 页落地为 intro.md,避免与 INDEX.md 在大小写不敏感文件系统上冲突
        pages: {
          index: 'intro.md',
          tui: 'tui.md',
          cli: 'cli.md',
          commands: 'commands.md',
          keybinds: 'keybinds.md',
          config: 'config.md',
          permissions: 'permissions.md',
          models: 'models.md',
          'mcp-servers': 'mcp-servers.md',
          plugins: 'plugins.md',
          themes: 'themes.md',
          rules: 'rules.md',
          // 快照命名避开 agents.md:大小写不敏感文件系统上 ≈ AGENTS.md,
          // 会被 agent 工具误当指令文件,故 agents 页落地为 agents-config.md
          agents: 'agents-config.md',
          tools: 'tools.md',
          troubleshooting: 'troubleshooting.md',
        },
      },
    ],
  },
  'claude-code': {
    sources: [
      // 逐日同步官方文档的社区镜像(2026-08-20 实测结构:docs/<page>.md)
      {
        kind: 'github-mirror',
        repo: 'ericbuess/claude-code-docs',
        pages: ['commands', 'goal', 'interactive-mode', 'keybindings', 'troubleshooting', 'model-config', 'env-vars', 'troubleshoot-install'],
      },
      // 备选镜像(结构未知,脚本会探目录,找不到同名页就换下一个源)
      {
        kind: 'github-mirror',
        repo: 'thevibeworks/claude-code-docs',
        pages: ['commands', 'goal', 'interactive-mode', 'keybindings', 'troubleshooting', 'model-config', 'env-vars', 'troubleshoot-install'],
      },
      {
        kind: 'github-mirror',
        repo: 'seilk/claude-code-docs',
        pages: ['commands', 'goal', 'interactive-mode', 'keybindings', 'troubleshooting', 'model-config', 'env-vars', 'troubleshoot-install'],
      },
    ],
  },
  'kimi-code': {
    sources: [
      {
        kind: 'vitepress-html',
        // 任一有效页面即可,用于解析 __VP_HASH_MAP__ 发现全站页面
        seedUrl: 'https://www.kimi.com/code/docs/en/kimi-code-cli/guides/getting-started.html',
        pageUrl: (section, page) =>
          `https://www.kimi.com/code/docs/en/kimi-code-cli/${section}/${page}.html`,
        // 只收 usage 相关;不收 server / kimi-acp / server-api(API 协议)/ migration / ides / changelog
        pages: {
          'guides/getting-started': 'getting-started.md',
          'guides/goals': 'goals.md',
          'guides/interaction': 'interaction.md',
          'guides/sessions': 'sessions.md',
          'guides/use-cases': 'use-cases.md',
          'reference/slash-commands': 'slash-commands.md',
          'reference/keyboard': 'keyboard.md',
          'reference/kimi-command': 'kimi-command.md',
          'reference/tools': 'tools.md',
          'configuration/config-files': 'config-files.md',
          'configuration/env-vars': 'env-vars.md',
          'configuration/overrides': 'overrides.md',
          'configuration/providers': 'providers.md',
          'configuration/data-locations': 'data-locations.md',
          'customization/hooks': 'hooks.md',
          'customization/mcp': 'mcp.md',
          'customization/plugins': 'plugins.md',
          'customization/skills': 'skills.md',
          'customization/themes': 'themes.md',
          // 同理避开 agents.md(≈AGENTS.md),落地为 custom-agents.md
          'customization/agents': 'custom-agents.md',
        },
      },
    ],
  },
  codex: {
    sources: [
      {
        kind: 'url-list',
        // 2026-09-08:原 developers.openai.com/codex/<page>.md 全部 308 到
        // learn.chatgpt.com/docs/**(官方文档站迁移),直接收新址;.md 直链
        // 返回纯 markdown(config-reference.md 实测 200 text/markdown)。
        // 只收 usage 相关页;developer-commands 收 surface=cli 变体
        // (过滤 web 专属内容,含 CLI flags + 全部斜杠命令)。
        pages: {
          'https://learn.chatgpt.com/docs/config-file/config-reference.md': 'config-reference.md',
          'https://learn.chatgpt.com/docs/config-file/config-basic.md': 'config-basic.md',
          'https://learn.chatgpt.com/docs/codex/cli.md': 'cli.md',
          'https://learn.chatgpt.com/docs/developer-commands.md?surface=cli': 'developer-commands.md',
          'https://learn.chatgpt.com/docs/non-interactive-mode.md': 'noninteractive.md',
        },
      },
    ],
  },
};

// ---------------------------------------------------------------------------
// 通用工具
// ---------------------------------------------------------------------------

const UA = { 'User-Agent': 'kaya-fetch-agent-docs (docs snapshot tool)' };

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

// chunked 响应体解码(代理通道用;服务器带 Connection: close 时仍可能
// 用 chunked 分帧,需显式解码)。必须见到 0 长度终止块才算完整,截断/
// 畸形一律抛错,不把半成品当成功返回。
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

// 经 HTTP CONNECT 代理发一次 GET,返回 { status, headers, text }。
// 仅支持 https 目标(所有抓取源都是 https)。
// 实现说明(2026-09-20 调试结论):不能用 https.request 的
// `createConnection: () => 已连接 socket` 模式 —— 实测该选项在此形态下
// 被静默忽略,Node 会另开直连连接(直连不可达时表现为请求超时),且
// `new https.Agent({ createConnection })` 同病。改为在 CONNECT 隧道 +
// TLS 之上手写 HTTP/1.1 请求(`Connection: close`,读到 EOF 即完整响应,
// 无需按 Content-Length 等待),已实测 Vercel(learn.chatgpt.com)与
// GitHub API 双端可用。
function proxyHttpRequest(url, proxyUrl, { headers = {}, timeoutMs = 30_000 } = {}) {
  return new Promise((resolve, reject) => {
    const target = new URL(url);
    if (target.protocol !== 'https:') {
      reject(new Error(`代理仅支持 https 目标: ${url}`));
      return;
    }
    const proxy = new URL(proxyUrl);
    // 日志只出现脱敏形态(host:port),绝不打印 userinfo
    const proxyLabel = redactProxyUrl(proxyUrl);
    let done = false;
    const fail = (e) => {
      if (!done) {
        done = true;
        reject(e);
      }
    };
    // CONNECT 请求行只带 host:port;代理凭据走 Proxy-Authorization 头,
    // 不写进请求行(也不进日志)
    const connectHeaders = {};
    if (proxy.username || proxy.password) {
      const creds = `${decodeURIComponent(proxy.username)}:${decodeURIComponent(proxy.password)}`;
      connectHeaders['Proxy-Authorization'] =
        `Basic ${Buffer.from(creds, 'utf8').toString('base64')}`;
    }
    const connectReq = http.request({
      host: proxy.hostname,
      // 未显式写端口时按协议默认端口推导(http 80 / https 443),不按 8080 瞎猜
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
            // 非 chunked 且有 Content-Length 时校验完整性,截断不当成功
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

// 代理通道抓取:跟随重定向(与全局 fetch 默认行为对齐),HTTP 错误形态
// 与直连一致(err.status 供调用方做 404 跳过等判断)。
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
        // 4xx 不重试(404 表示页面不存在,403 多为限速)
        if (res.status >= 400 && res.status < 500) {
          throw Object.assign(new Error(`HTTP ${res.status} for ${url}`), { status: res.status, noRetry: true });
        }
        throw Object.assign(new Error(`HTTP ${res.status} for ${url}`), { status: res.status });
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
  // HTTP 状态码错误说明上游可达,不是网络问题,一般不经代理重试,原样抛出;
  // 例外是 403:出口 IP / UA 被上游(Cloudflare 等)按 bot 拦也是 403,
  // 与「页面不存在」的 404 不同,换代理出口可能就成了(2026-09-20 发版实测:
  // learn.chatgpt.com 直连 403、代理 200),403 继续走下面的代理兜底。
  if (lastErr.status && lastErr.status !== 403) throw lastErr;
  const proxy = resolveProxy();
  if (!proxy) throw lastErr;
  console.warn(`  直连失败(${lastErr.message}),经代理 ${redactProxyUrl(proxy)} 重试: ${url}`);
  try {
    return await fetchViaProxy(url, proxy, { headers });
  } catch (proxyErr) {
    // 代理拿到了真实 HTTP 响应(带状态码,如 404)时它才是有效答案,原样抛出——
    // 否则 fetchOpencodeMd 的 404 跳过契约会因直连的网络错误而失效;
    // 只有代理传输层也失败时才抛原始直连错误(代理只是兜底,不掩盖真实原因)
    if (proxyErr.status) throw proxyErr;
    console.warn(`  代理重试也失败: ${proxyErr.message}`);
    throw lastErr;
  }
}

async function fetchJson(url, opts) {
  return JSON.parse(await fetchText(url, opts));
}

function withHeader(sourceUrl, body) {
  // MDX 头部 import/export(Astro/Starlight 模板噪音,只在文件起始出现)
  // 剥掉;代码示例里的 import/export(如 plugins.md 的 ts 示例)保留——
  // 只剥文件开头的连续 import/export 块。opencode 的 .md 通道可能带
  // `export const console = config.console` 这类 SvelteKit 残留 JS。
  const clean =
    body
      .replace(/^\uFEFF/, '')
      .replace(/^(?:import\s[^\n]*\n|export\s[^\n]*\n)+/, '')
      .replace(/\s+$/, '') + '\n';
  return `<!-- source: ${sourceUrl} -->\n<!-- fetched: ${FETCHED_DATE} -->\n\n${clean}`;
}

// ---------------------------------------------------------------------------
// 源 1:opencode —— sitemap 发现 + <page>.md 纯 markdown
// ---------------------------------------------------------------------------

async function fetchOpencodeMd(source) {
  const xml = await fetchText(source.sitemap);
  const locs = [...xml.matchAll(/<loc>(.*?)<\/loc>/g)].map((m) => m[1]);
  // sitemap 里同页有十几个 locale 变体;只要英文顶层 /docs/<page>/
  const available = new Set(
    locs
      .map((l) => /^https:\/\/opencode\.ai\/docs\/([^/]+)\/$/.exec(l)?.[1])
      .filter(Boolean),
  );
  const out = [];
  for (const [page, file] of Object.entries(source.pages)) {
    if (page !== 'index' && !available.has(page)) {
      console.warn(`  [opencode] sitemap 未列出 ${page},仍尝试抓取`);
    }
    const url = source.pageUrl(page);
    try {
      const md = await fetchText(url);
      out.push({ file, sourceUrl: url, body: md });
    } catch (err) {
      if (err.status === 404) {
        console.warn(`  [opencode] ${page} 不存在(404),跳过`);
      } else {
        throw err;
      }
    }
  }
  return out;
}

// ---------------------------------------------------------------------------
// 源 2:claude-code —— GitHub 社区镜像(trees API 探目录,contents API 取原文)
// ---------------------------------------------------------------------------

async function fetchGithubMirror(source) {
  const headers = { Accept: 'application/vnd.github+json' };
  // 1) 拿默认分支
  const repo = await fetchJson(`https://api.github.com/repos/${source.repo}`, { headers });
  const branch = repo.default_branch;
  // 2) 递归列目录
  const tree = await fetchJson(
    `https://api.github.com/repos/${source.repo}/git/trees/${branch}?recursive=1`,
    { headers },
  );
  const blobs = (tree.tree || []).filter((t) => t.type === 'blob' && t.path.endsWith('.md'));
  // 3) 每个目标页找路径以 /<page>.md 结尾(或恰好 <page>.md)的文件
  const found = new Map();
  for (const page of source.pages) {
    const hit = blobs.find(
      (b) => b.path === `${page}.md` || b.path.endsWith(`/${page}.md`),
    );
    if (hit) found.set(page, hit.path);
  }
  const missing = source.pages.filter((p) => !found.has(p));
  if (missing.length > 0) {
    throw new Error(`镜像 ${source.repo} 缺少页面: ${missing.join(', ')}`);
  }
  // 4) contents API + raw accept 取文件内容
  const out = [];
  for (const [page, repoPath] of found) {
    const url = `https://api.github.com/repos/${source.repo}/contents/${repoPath}`;
    const md = await fetchText(url, { headers: { Accept: 'application/vnd.github.raw' } });
    // 镜像页开头带「Documentation Index」引用块(指向官方 llms.txt,
    // 本机不可达,且会诱导 LLM 尝试联网读被 policy 拦——浪费一次工具
    // 调用):剥掉(review 2026-08-20 M-3)。
    const cleanedMd = md.replace(/^> ## Documentation Index[\s\S]*?\n\n/, '');
    out.push({
      file: `${page}.md`,
      // 快照头部记录面向用户的官方文档页 URL 不方便(官方站不可达未逐一核名),
      // 记录实际抓取来源,LLM 可据此说明出处与时效
      sourceUrl: `https://github.com/${source.repo}/blob/${branch}/${repoPath}`,
      body: cleanedMd,
    });
  }
  return out;
}

// ---------------------------------------------------------------------------
// 源 3:kimi-code —— VitePress HTML 页面 + 简单 HTML→markdown 转换
// ---------------------------------------------------------------------------

function decodeEntities(s) {
  return s
    .replace(/&#(x?[0-9a-fA-F]+);/g, (_, n) =>
      String.fromCodePoint(n[0] === 'x' || n[0] === 'X' ? parseInt(n.slice(1), 16) : parseInt(n, 10)),
    )
    .replace(/&quot;/g, '"')
    .replace(/&#39;|&apos;/g, "'")
    .replace(/&lt;/g, '<')
    .replace(/&gt;/g, '>')
    .replace(/&nbsp;/g, ' ')
    .replace(/&hellip;/g, '…')
    .replace(/&amp;/g, '&');
}

function stripTags(s) {
  return s.replace(/<[^>]+>/g, '');
}

function formatInlineCode(rawHtml) {
  return '`' + decodeEntities(stripTags(rawHtml)).replace(/`/g, '\\`') + '`';
}

// 行内元素转换(供表格单元格等复用)
// 先保护行内 <code> 跨度、剥除全部残余标签后再统一解码 HTML 实体,避免把
// &lt;placeholder&gt; 提前解码成 <placeholder> 后被后续 stripTags() 误吞。
export function inlineMd(s) {
  const codeSpans = [];
  s = s.replace(/<code[^>]*>([\s\S]*?)<\/code>/gi, (_, c) => {
    codeSpans.push(formatInlineCode(c));
    return `\uE000INLINECODE${codeSpans.length - 1}\uE001`;
  });
  s = s.replace(/<(strong|b)[^>]*>([\s\S]*?)<\/\1>/gi, '**$2**');
  s = s.replace(/<(em|i)[^>]*>([\s\S]*?)<\/\1>/gi, '*$2*');
  s = s.replace(/<a\b[^>]*>([\s\S]*?)<\/a>/gi, (_, t) => stripTags(t));
  s = s.replace(/<br\s*\/?>/gi, ' ');
  s = decodeEntities(stripTags(s));
  s = s.replace(/\uE000INLINECODE(\d+)\uE001/g, (_, i) => codeSpans[Number(i)]);
  return s.trim();
}

export function htmlToMd(html) {
  // 1) 提取正文主区:VitePress 正文在 <main class="main">…</main>
  let m = /<main\b[^>]*>([\s\S]*?)<\/main>/i.exec(html);
  let s = m ? m[1] : html;
  // 2) 去导航/页脚/脚本/样式/锚点
  s = s.replace(/<(script|style|nav|header|footer|aside|button)\b[\s\S]*?<\/\1>/gi, '');
  s = s.replace(/<a\b[^>]*class="header-anchor"[^>]*>[\s\S]*?<\/a>/gi, '');

  // 3) 代码块:VitePress 结构为 <div class="language-xxx">…<span class="lang">xxx</span><pre …><code>…</code></pre>
  const blocks = [];
  s = s.replace(
    /<span class="lang">([^<]*)<\/span>\s*<pre\b[^>]*>([\s\S]*?)<\/pre>/gi,
    (_, lang, inner) => {
      blocks.push({ lang: lang.trim(), code: decodeEntities(stripTags(inner)).replace(/\s+$/, '') });
      return `\n\n\uE000CODEBLOCK${blocks.length - 1}\uE001\n\n`;
    },
  );
  s = s.replace(/<pre\b[^>]*>([\s\S]*?)<\/pre>/gi, (_, inner) => {
    blocks.push({ lang: '', code: decodeEntities(stripTags(inner)).replace(/\s+$/, '') });
    return `\n\n\uE000CODEBLOCK${blocks.length - 1}\uE001\n\n`;
  });

  // 已转为 Markdown 的段落在第 6 步剥残余容器标签与解码实体前先隔离保护,
  // 防止 inlineMd 已解码出的 <placeholder> 被最后的 stripTags() 再次删掉。
  const segments = [];
  const protect = (md) => {
    segments.push(md);
    return `\uE000SEG${segments.length - 1}\uE001`;
  };

  // 4) 表格
  s = s.replace(/<table[^>]*>([\s\S]*?)<\/table>/gi, (_, t) => {
    const rows = [...t.matchAll(/<tr[^>]*>([\s\S]*?)<\/tr>/gi)].map((r) =>
      [...r[1].matchAll(/<t[hd][^>]*>([\s\S]*?)<\/t[hd]>/gi)].map((c) =>
        inlineMd(c[1]).replace(/\|/g, '\\|'),
      ),
    );
    if (rows.length === 0) return '';
    const [header, ...rest] = rows;
    const lines = [header, header.map(() => '---'), ...rest].map((r) => `| ${r.join(' | ')} |`);
    return '\n\n' + protect(lines.join('\n')) + '\n\n';
  });

  // 5) 标题 / 列表 / 段落
  s = s.replace(/<h([1-6])\b[^>]*>([\s\S]*?)<\/h\1>/gi, (_, n, t) => `\n\n${protect(`${'#'.repeat(Number(n))} ${inlineMd(t)}`)}\n\n`);
  // <li> 整块转换:内部的 <p> 一并按行内处理,避免列表项只剩孤零零的 "-"
  s = s.replace(/<li\b[^>]*>([\s\S]*?)<\/li>/gi, (_, t) => '\n' + protect('- ' + inlineMd(t)));
  s = s.replace(/<\/(ul|ol)>/gi, '\n');
  s = s.replace(/<p\b[^>]*>([\s\S]*?)<\/p>/gi, (_, t) => `\n\n${protect(inlineMd(t))}\n\n`);
  s = s.replace(/<br\s*\/?>/gi, '\n');

  // 6) 剩余容器标签全部剥掉(div/span/section/blockquote 等),链接只留文字;
  //    先保护块外裸露的行内 <code> 跨度,再做剥标签与实体解码。
  s = s.replace(/<code[^>]*>([\s\S]*?)<\/code>/gi, (_, c) => protect(formatInlineCode(c)));
  s = s.replace(/<a\b[^>]*>([\s\S]*?)<\/a>/gi, (_, t) => stripTags(t));
  s = decodeEntities(stripTags(s));

  // 7) 还原已保护片段与代码块
  s = s.replace(/\uE000SEG(\d+)\uE001/g, (_, i) => segments[Number(i)]);
  s = s.replace(/\uE000CODEBLOCK(\d+)\uE001/g, (_, i) => {
    const b = blocks[Number(i)];
    return '```' + (b.lang || '') + '\n' + b.code + '\n```';
  });

  // 8) 收敛空行、去行尾空格
  return s
    .split('\n')
    .map((l) => l.replace(/[ \t]+$/, ''))
    .join('\n')
    .replace(/\n{3,}/g, '\n\n')
    .trim();
}

async function fetchVitepressHtml(source) {
  const seed = await fetchText(source.seedUrl);
  const m = /window\.__VP_HASH_MAP__=JSON\.parse\("(.*?)"\)/.exec(seed);
  if (!m) throw new Error('未能在种子页解析 __VP_HASH_MAP__,站点结构可能已变化');
  const hashMap = JSON.parse(JSON.parse(`"${m[1]}"`));
  // key 形如 en_kimi-code-cli_<section>_<page>.md(page 名里含 -,分隔符是 _)
  const available = new Set(
    Object.keys(hashMap)
      .map((k) => /^en_kimi-code-cli_([a-z-]+)_([a-z-]+)\.md$/.exec(k))
      .filter(Boolean)
      .map(([, section, page]) => `${section}/${page}`),
  );
  const out = [];
  for (const [sectionPage, file] of Object.entries(source.pages)) {
    if (!available.has(sectionPage)) {
      console.warn(`  [kimi-code] 页面清单中没有 ${sectionPage},仍尝试抓取`);
    }
    const [section, page] = sectionPage.split('/');
    const url = source.pageUrl(section, page);
    // 上游下线单个页面时(如 2026-09 kimi-code 撤下 guides/goals)按页
    // 跳过,不拖死整个 agent 的抓取(url-list 源同款口径:404 跳过)。
    let html;
    try {
      html = await fetchText(url);
    } catch (err) {
      if (err.status === 404) {
        console.warn(`  [kimi-code] ${sectionPage} 已下线(404),跳过`);
        continue;
      }
      throw err;
    }
    if (/^<title>404/.test(html) || html.includes('<title>404 |')) {
      console.warn(`  [kimi-code] ${sectionPage} 返回 404 页,跳过`);
      continue;
    }
    out.push({ file, sourceUrl: url, body: htmlToMd(html) });
  }
  return out;
}

// ---------------------------------------------------------------------------
// 源 4:url-list —— 显式 URL 列表直接抓 markdown(官方站提供 .md 直链,
// 如 learn.chatgpt.com/docs/config-file/config-reference.md 返回纯 markdown)
// ---------------------------------------------------------------------------

async function fetchUrlList(source) {
  const out = [];
  for (const [url, file] of Object.entries(source.pages)) {
    try {
      const body = await fetchText(url);
      out.push({ file, sourceUrl: url, body });
    } catch (err) {
      if (err.status === 404) {
        console.warn(`  [url-list] ${url} 不存在(404),跳过`);
      } else {
        throw err;
      }
    }
  }
  return out;
}

const SOURCE_FETCHERS = {
  'opencode-md': fetchOpencodeMd,
  'github-mirror': fetchGithubMirror,
  'vitepress-html': fetchVitepressHtml,
  'url-list': fetchUrlList,
};

// ---------------------------------------------------------------------------
// 主流程
// ---------------------------------------------------------------------------

async function fetchAgent(agentId, config) {
  let lastErr = null;
  for (const source of config.sources) {
    // url-list 源无 repo/sitemap/seedUrl,取首个 URL 作标签
    const label =
      source.repo || source.sitemap || source.seedUrl || Object.keys(source.pages || {})[0];
    try {
      console.log(`[${agentId}] 尝试源: ${label}`);
      const pages = await SOURCE_FETCHERS[source.kind](source);
      if (pages.length === 0) throw new Error('源返回 0 个页面');
      return pages;
    } catch (err) {
      console.warn(`[${agentId}] 源 ${label} 失败: ${err.message}`);
      lastErr = err;
    }
  }
  throw lastErr || new Error(`[${agentId}] 所有源都失败`);
}

// 比较时忽略抓取日期行(每次运行都会变)
function normalizeForCompare(text) {
  return text.replace(/^<!-- fetched: .* -->$/m, '<!-- fetched: -->');
}

async function main() {
  const args = process.argv.slice(2);
  const checkMode = args.includes('--check');
  const agentIdx = args.indexOf('--agent');
  const onlyAgent = agentIdx >= 0 ? args[agentIdx + 1] : null;
  // --agent 后没跟值(或跟的是另一个 flag)时显式报错,不静默抓全部
  // (review 2026-08-20 M-5)。
  if (agentIdx >= 0 && (!onlyAgent || onlyAgent.startsWith('--'))) {
    console.error(`--agent 需要一个 agent id(可选: ${Object.keys(AGENTS).join(', ')})`);
    process.exit(2);
  }

  const agentIds = Object.keys(AGENTS).filter((id) => !onlyAgent || id === onlyAgent);
  if (agentIds.length === 0) {
    console.error(`未知 agent: ${onlyAgent}(可选: ${Object.keys(AGENTS).join(', ')})`);
    process.exit(2);
  }

  let totalBytes = 0;
  let drift = false;

  for (const agentId of agentIds) {
    const pages = await fetchAgent(agentId, AGENTS[agentId]);
    const outDir = path.join(OUT_BASE, agentId);
    let agentBytes = 0;

    const rendered = new Map();
    for (const p of pages) {
      const text = withHeader(p.sourceUrl, p.body);
      rendered.set(p.file, text);
      agentBytes += Buffer.byteLength(text, 'utf8');
    }
    totalBytes += agentBytes;

    if (checkMode) {
      for (const [file, text] of rendered) {
        const fp = path.join(outDir, file);
        let existing = null;
        try {
          existing = await readFile(fp, 'utf8');
        } catch {
          /* 文件不存在 */
        }
        if (existing === null) {
          console.log(`  新增 ${agentId}/${file}`);
          drift = true;
        } else if (normalizeForCompare(existing) !== normalizeForCompare(text)) {
          console.log(`  变更 ${agentId}/${file}`);
          drift = true;
        }
      }
      // 本地有、线上快照没有的 .md(INDEX.md 除外)算漂移。INDEX.md 是
      // 手工维护、不随线上走的意图索引,刻意不参与 --check(设计使然)。
      let onDisk = [];
      try {
        onDisk = (await readdir(outDir)).filter((f) => f.endsWith('.md') && f !== 'INDEX.md');
      } catch {
        /* 目录不存在 */
      }
      for (const f of onDisk) {
        if (!rendered.has(f)) {
          console.log(`  缺失 ${agentId}/${f}(线上已不收,应删除)`);
          drift = true;
        }
      }
      console.log(`[${agentId}] ${rendered.size} 页, ${(agentBytes / 1024).toFixed(1)} KB`);
    } else {
      await mkdir(outDir, { recursive: true });
      for (const [file, text] of rendered) {
        await writeFile(path.join(outDir, file), text, 'utf8');
      }
      // 清掉不再收录的旧快照(INDEX.md 手工维护,绝不动)
      const onDisk = (await readdir(outDir)).filter((f) => f.endsWith('.md') && f !== 'INDEX.md');
      for (const f of onDisk) {
        if (!rendered.has(f)) {
          await rm(path.join(outDir, f));
          console.log(`  清理 ${agentId}/${f}(线上不再收录)`);
        }
      }
      console.log(`[${agentId}] 写入 ${rendered.size} 页, ${(agentBytes / 1024).toFixed(1)} KB`);
    }

    if (agentBytes > PER_AGENT_BUDGET) {
      console.warn(`  ⚠️ ${agentId} 超出每 agent 预算 300 KB,请裁低价值页面`);
    }
  }

  console.log(`总计 ${(totalBytes / 1024).toFixed(1)} KB(预算 ${TOTAL_BUDGET / 1024} KB)`);
  if (totalBytes > TOTAL_BUDGET) {
    console.warn(`⚠️ 总量超出 ${TOTAL_BUDGET / 1024 / 1024} MB 预算,请裁低价值页面`);
  }

  if (checkMode && drift) {
    console.log('--check: 线上文档与本地快照有漂移');
    process.exit(1);
  }
}

const isMain = (() => {
  const entry = process.argv[1];
  if (!entry) return false;
  try {
    return (
      import.meta.url === pathToFileURL(path.resolve(entry)).href ||
      realpathSync(fileURLToPath(import.meta.url)) === realpathSync(path.resolve(entry))
    );
  } catch {
    return false;
  }
})();

if (isMain) {
  main().catch((err) => {
    console.error(`抓取失败: ${err.message}`);
    process.exit(1);
  });
}
