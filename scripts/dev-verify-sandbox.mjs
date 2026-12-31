// Task 4: sandbox 启动阶段支持 —— installed_commands 只读解析 → 运行清单
// sandbox.install_roots。
//
// 硬边界:启动阶段**绝不执行任何 Agent CLI**,也不生成首版 Seatbelt 策略/
// 探针(真实策略与探针由 Task 3 在每次 PTY 创建前按实际网关+fixture 端口
// 生成/复验)。这里只调用 seatbelt_policy.py 的 installed_commands() 纯解析
// (shutil.which + package.json 版本读取),把绝对路径安装根写进运行清单。
import { execFile } from "node:child_process";
import { fileURLToPath } from "node:url";
import { isAbsolute } from "node:path";

const POLICY_SCRIPT = fileURLToPath(
  new URL("../src-tauri/src/agent_runtime/seatbelt_policy.py", import.meta.url),
);

// python 侧 installed_commands() 输出 → 只保留绝对路径 roots。
// 解析失败/畸形输出一律抛错(fail-closed,不允许把解析失败当成「无安装」
// 静默放行 —— 那样 PTY 沙箱会拿到空安装根,放行面错误)。
export function parseInstalledCommandsJson(stdout) {
  let parsed;
  try {
    parsed = JSON.parse(stdout);
  } catch {
    throw new Error("installed_commands_parse_failed: invalid JSON");
  }
  const roots = parsed?.roots;
  if (!Array.isArray(roots)) throw new Error("installed_commands_parse_failed: roots missing");
  const clean = [];
  for (const r of roots) {
    if (typeof r !== "string" || r.length === 0) continue; // 跳过非字符串项
    if (!isAbsolute(r)) continue; // 相对路径不是安装根,忽略
    if (!clean.includes(r)) clean.push(r);
  }
  return { commands: parsed.commands ?? {}, roots: clean, metadata: parsed.metadata ?? {} };
}

// 调 seatbelt_policy.installed_commands() 的只读解析(不经 CLI 子命令,
// 内联 -c 直取函数),返回绝对路径安装根(去重)。
export async function resolveInstallRoots({ python3 = "/usr/bin/python3", scriptPath = POLICY_SCRIPT } = {}) {
  const code = [
    "import sys, json",
    `sys.path.insert(0, ${JSON.stringify(scriptPath.replace(/\/[^/]*$/, ""))})`,
    "from seatbelt_policy import installed_commands",
    "commands, roots, metadata = installed_commands()",
    "print(json.dumps({'commands': commands, 'roots': [str(r) for r in roots], 'metadata': metadata}))",
  ].join("\n");
  const stdout = await new Promise((resolve, reject) => {
    // 该子进程只做 shutil.which 与只读包元数据解析，不需要继承任何凭据。
    execFile(python3, ["-c", code], { timeout: 30_000, env: { PATH: process.env.PATH ?? "/usr/bin:/bin" } }, (error, out, err) => {
      if (error) {
        reject(new Error(`installed_commands_parse_failed: ${err || error.message}`.slice(0, 300)));
        return;
      }
      resolve(out);
    });
  });
  return parseInstalledCommandsJson(stdout).roots;
}
