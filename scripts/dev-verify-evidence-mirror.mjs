// Task 4 集成(设计 §7):后端 app_log 镜像 —— 把本 run HOME 的
// $HOME/.kaya/logs/app-YYYY-MM-DD.jsonl(可能跨日期)安全合并进证据根
// <run_root>/<run_id>/app_log.jsonl,供 evidence MCP 的 read_backend_log
// 与 trace 的 action_seq 关联。
//
// 硬边界:只认 logs/ 直下严格 `app-YYYY-MM-DD.jsonl` 形态的常规文件
// (无任意路径、无通配逃逸);symlink 一律拒绝(fail-closed,不跟随);
// 总字节超预算拒绝(不截断半截);tmp+rename 原子写,0600;坏行原样保留
// (投影/降级是读取侧 readEvidence 的职责)。
import { lstatSync, mkdirSync, readdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

const LOG_NAME_RE = /^app-(\d{4})-(\d{2})-(\d{2})\.jsonl$/;
const DEFAULT_MAX_BYTES = 8 * 1024 * 1024; // 单日 JSONL 远小于此;合并上限有界

function fail(why) {
  const e = new Error(`verify_evidence_rejected: ${why}`);
  e.code = "verify_evidence_rejected";
  return e;
}

/**
 * @param {{home: string, destPath: string, maxBytes?: number}} opts
 *   home: 本 run 的 HOME(runHome);destPath: 证据根内的 app_log.jsonl。
 */
export function mirrorAppLog({ home, destPath, maxBytes = DEFAULT_MAX_BYTES } = {}) {
  if (typeof home !== "string" || home.length === 0) throw new TypeError("home must be a non-empty string");
  if (typeof destPath !== "string" || destPath.length === 0) throw new TypeError("destPath must be a non-empty string");
  const logsDir = join(home, ".kaya", "logs");
  let names = [];
  try {
    names = readdirSync(logsDir);
  } catch {
    names = []; // 日志目录不存在:合法空态(如实产出一个空文件)
  }
  const days = [];
  for (const name of names) {
    const m = LOG_NAME_RE.exec(name);
    if (!m) continue; // 其它文件(含临时/锁文件)不混入
    const path = join(logsDir, name);
    const st = lstatSync(path);
    if (st.isSymbolicLink() || !st.isFile()) throw fail(`app log ${name} is not a regular file`);
    days.push({ key: `${m[1]}${m[2]}${m[3]}`, path, size: st.size });
  }
  days.sort((a, b) => (a.key < b.key ? -1 : a.key > b.key ? 1 : 0));
  const total = days.reduce((n, d) => n + d.size, 0);
  if (total > maxBytes) throw fail(`app logs over budget (${total} > ${maxBytes})`);
  const parts = [];
  for (const d of days) parts.push(readFileSync(d.path));
  mkdirSync(dirname(destPath), { recursive: true, mode: 0o700 });
  const tmp = `${destPath}.tmp-${process.pid}`;
  // 末尾无换行的文件之间补换行,保证 JSONL 行边界;已有换行则不重复。
  const chunks = [];
  for (let i = 0; i < parts.length; i++) {
    if (i > 0 && parts[i - 1].length > 0 && parts[i - 1][parts[i - 1].length - 1] !== 0x0a) chunks.push(Buffer.from("\n"));
    chunks.push(parts[i]);
  }
  writeFileSync(tmp, Buffer.concat(chunks), { mode: 0o600 });
  renameSync(tmp, destPath);
  return { days: days.length, bytes: total };
}
