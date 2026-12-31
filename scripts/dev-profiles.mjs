// 统一 dev / verify profile 身份:交互 profile(长驻 WorkTree 开发)与 run
// profile(一次性验收运行)共用同一套 checkout 身份、固定 deep-link scheme
// 与 CLI 同源的 Agent 配置根 env。Task 2/3/4 的 supervisor 直接 import
// 本模块,不经 CLI。
import { createHash, randomBytes } from "node:crypto";
import {
  existsSync, lstatSync, mkdirSync, readFileSync, realpathSync, statSync, symlinkSync,
  writeFileSync,
} from "node:fs";
import { homedir } from "node:os";
import { dirname, isAbsolute, join, relative, resolve, sep } from "node:path";

export function checkoutIdForPath(projectRoot) {
  return createHash("sha256").update(resolve(projectRoot)).digest("hex").slice(0, 12);
}
export function randomRunId() { return randomBytes(6).toString("hex"); }

function agentConfigEnv(home, { tmpdir = null } = {}) {
  // 与 CLI 真实语义一致的单一生成源(生产 config.rs 修正后同源):
  // KIMI_CODE_HOME 指向配置目录本体,配置文件是 $KIMI_CODE_HOME/config.toml
  //
  // TMPDIR **只**给验收 run profile:隔离 run 的沙箱只允许写 run root 之内,
  // 临时目录必须落在里面(否则 PTY 里的一切临时写都被拒)。
  // 交互 profile 不注入 —— 那个目录没人创建,注入会让 `tauri:dev:isolated`
  // 的进程起不来(独立审查 I5)。
  const env = {
    KIMI_CODE_HOME: join(home, ".kimi-code"),
    CLAUDE_CONFIG_DIR: join(home, ".claude"),
    CODEX_HOME: join(home, ".codex"),
    XDG_CONFIG_HOME: join(home, ".config"),
    XDG_DATA_HOME: join(home, ".local", "share"),
    XDG_CACHE_HOME: join(home, ".cache"),
  };
  if (tmpdir) env.TMPDIR = tmpdir;
  return env;
}

export function interactiveProfile(home, projectRoot) {
  const id = checkoutIdForPath(projectRoot);
  // HOME 就是 profile 根(兼容现有 ~/.kaya-dev-home/profiles/<id> 布局)
  const root = join(home, ".kaya-dev-home", "profiles", id);
  return {
    id, mode: "interactive", checkoutId: id, projectRoot: resolve(projectRoot),
    root, home: root,
    targetDir: join(home, ".kaya-dev-home", "targets", id),
    identifier: `com.kaya.dev.${id}`,
    scheme: "kaya-dev", // 固定 scheme(见接口说明),不做 per-profile 派生
    env: {
      HOME: root, USERPROFILE: root, KAYA_DEV_PROFILE_ID: id,
      CARGO_HOME: join(home, ".cargo"), CARGO_TARGET_DIR: join(home, ".kaya-dev-home", "targets", id),
      ...agentConfigEnv(root),
    },
  };
}

// macOS 隔离 HOME 的默认 login keychain:系统只认
// `$HOME/Library/Keychains/login.keychain-db`,全新 profile 缺这个文件时
// `security default-keychain -d user` 直接报 "A default keychain could not be
// found",统一 vault 的读写随之失败(模型库保存 API Key 即走这里)。交互
// provisioning 只补一个指向真实用户 login keychain 的 symlink;已有的普通
// 文件、目录或任意链接(含坏链接)一律原样保留,不迁移、不覆盖。
// run / verify profile 不走这里,其凭据后端另行隔离。

// 最小文件系统 seam:生产默认就是 node:fs 的同步实现本身(逐字同一行为),
// 测试用它把「lstat 与 symlink 之间另一个进程建成目标」这类窄窗口做成
// 确定性用例。
const defaultKeychainFs = Object.freeze({
  lstat: (path) => lstatSync(path),
  stat: (path) => statSync(path),
  mkdir: (path, options) => mkdirSync(path, options),
  symlink: (target, path) => symlinkSync(target, path),
});

// 固定自解释前缀:失败信息必须说清是「哪一步的 keychain provisioning」,
// 否则启动器只回一个裸 `EACCES` 无法定位。
const KEYCHAIN_ERROR_PREFIX = "isolated dev HOME login keychain provisioning failed";

// 目标已是**悬空** symlink 时的固定 warning。链接本身按不覆盖约定保留,
// 但必须让用户知道 vault 读写仍可能失败(启动器在前台打印它)。
export const KEYCHAIN_DANGLING_WARNING =
  "isolated dev HOME login keychain is a dangling symlink: macOS may still report " +
  "\"A default keychain could not be found\"; repoint it at the real user login " +
  "keychain (kaya never overwrites or migrates it)";

// 把底层 fs 错误包成固定语境 + 原始错误码(保留 `code` 供上层分类),
// 不拼底层 message —— 它可能带路径或其它本不该回显的内容。
function keychainProvisioningError(stage, error) {
  const code = typeof error?.code === "string" && error.code.length > 0 ? error.code : "unknown";
  const wrapped = new Error(`${KEYCHAIN_ERROR_PREFIX}: ${stage} (${code})`);
  if (typeof error?.code === "string") wrapped.code = error.code;
  return wrapped;
}

// 目标已存在时区分「悬空链接」与其它形态:lstat 命中后跟随目标读 stat,
// 只有 ENOENT(= 链接指向的东西不存在)才算悬空。普通文件 / 目录 / 有效
// 链接都不告警,stat 的其它失败带语境抛出(不静默吞)。
function danglingLinkState(target, fs) {
  try {
    fs.stat(target);
  } catch (error) {
    if (error?.code !== "ENOENT") throw keychainProvisioningError("stat target", error);
    return { dangling: true, warning: KEYCHAIN_DANGLING_WARNING };
  }
  return {};
}

export function ensureInteractiveLoginKeychain(profile, {
  platform = process.platform,
  realHome = homedir(),
  fs = defaultKeychainFs,
} = {}) {
  // 只服务交互 profile。run / verify 的凭据后端另行隔离,把真实 login
  // keychain 误接进它们的 HOME 会桥接到真实用户凭据;在任何 fs 访问之前
  // 拒绝,避免未来误调用留下目标目录或链接。
  if (profile?.mode !== "interactive") {
    throw new Error(
      "ensureInteractiveLoginKeychain only accepts interactive profiles " +
        `(mode "interactive"), got "${profile?.mode ?? "unknown"}"`,
    );
  }
  if (platform !== "darwin") return { created: false, target: null, source: null };
  const target = join(profile.home, "Library", "Keychains", "login.keychain-db");
  const source = join(realHome, "Library", "Keychains", "login.keychain-db");
  // try **只**覆盖 lstat 本身:`danglingLinkState` 在 try 外调用 —— 它自己
  // 的 stage(`stat target`)不能被这里的 catch 再包一次,否则跟随链接读
  // stat 的 EACCES/EIO 会被误记成 `lstat target`(指向错的系统调用),错误
  // 还会套上两层前缀。
  let exists = false;
  try {
    fs.lstat(target); // lstat 不跟随链接:坏链接也算已存在
    exists = true;
  } catch (error) {
    if (error.code !== "ENOENT") throw keychainProvisioningError("lstat target", error);
  }
  if (exists) {
    // 已存在 → 原样保留。悬空链接额外给固定 warning(不覆盖、不迁移):
    // 静默保留会让「保存凭据仍报通用错误」这个原始症状继续模糊。
    return { created: false, target, source, ...danglingLinkState(target, fs) };
  }
  // 不链接到不存在或非普通文件的源:那只是把同一个 "A default keychain
  // could not be found" 挪到启动之后,故障依旧模糊。stat 跟随源
  // symlink,所以真实系统 login keychain 是"指向普通文件的 symlink"时仍
  // 允许;目录 / FIFO / 悬空源统一在这里提前给出同一个明确错误。
  let sourceStat = null;
  try {
    sourceStat = fs.stat(source);
  } catch (error) {
    if (error.code !== "ENOENT") throw keychainProvisioningError("stat source", error);
  }
  if (!sourceStat?.isFile()) {
    throw new Error(
      `macOS default login keychain not found as a regular file at ${source}; ` +
      "isolated dev HOME can only symlink to the real user login keychain",
    );
  }
  try {
    fs.mkdir(dirname(target), { recursive: true, mode: 0o700 });
  } catch (error) {
    throw keychainProvisioningError("mkdir parent", error);
  }
  try {
    fs.symlink(source, target);
    return { created: true, target, source };
  } catch (error) {
    // 并发初始化:另一个进程已先建立同路径,保持其原样(不读回、不猜它
    // 是否悬空 —— 对方刚建的链接由它自己负责)。
    if (error.code === "EEXIST") return { created: false, target, source };
    throw keychainProvisioningError("symlink", error);
  }
}

export function runProfile(home, projectRoot, runId = randomRunId()) {
  const checkoutId = checkoutIdForPath(projectRoot);
  const root = join(home, ".kaya-dev-home", "runs", checkoutId, runId);
  const targetDir = join(home, ".kaya-dev-home", "targets", checkoutId); // per-checkout 共享
  return {
    id: runId, mode: "run", checkoutId, projectRoot: resolve(projectRoot),
    root, home: join(root, "home"), targetDir,
    identifier: `com.kaya.dev.${runId}`,
    scheme: "kaya-dev",
    env: {
      HOME: join(root, "home"), USERPROFILE: join(root, "home"), KAYA_DEV_PROFILE_ID: runId,
      CARGO_HOME: process.env.CARGO_HOME || join(home, ".cargo"), CARGO_TARGET_DIR: targetDir,
      KAYA_VERIFY_MANIFEST: join(root, "runtime.json"),
      KIMI_CODE_TRUST_WORKSPACE: "1",
      ...agentConfigEnv(join(root, "home"), { tmpdir: join(root, "home", "tmp") }),
    },
  };
}

// 逐层检查 trustedRoot(realpath 后的可信根)之下到 target 的每个组件:
// 已存在的必须是真实目录(lstat 非 symlink);任何一级 symlink —— 无论
// 指向哪,包括指向同名目录 —— 都拒绝。不存在的层跳过(将由 mkdir 创建,
// 创建后由调用方再跑一遍本检查)。trustedRoot 自身已 realpath,其上允许
// 系统级 symlink(如 macOS /var -> /private/var),不参与检查、不会误伤。
function assertNoSymlinkComponents(trustedRoot, target) {
  const rel = relative(trustedRoot, target);
  if (rel === "" || rel === ".") return;
  if (rel.startsWith("..") || isAbsolute(rel)) {
    throw new Error("isolation_invalid: outside trusted home");
  }
  let cur = trustedRoot;
  for (const part of rel.split(sep)) {
    if (part === "" || part === ".") continue;
    cur = join(cur, part);
    let st;
    try { st = lstatSync(cur); } catch { return; } // 余下组件尚不存在
    if (st.isSymbolicLink() || !st.isDirectory()) {
      throw new Error(`isolation_invalid: symlink or non-directory component ${cur}`);
    }
  }
}

export function assertRunRootIsolated(profile, realHome) {
  // 先创建后校验:调用时 root 可能尚不存在。创建前先把 realHome 归一到
  // 规范路径,其下每一级已存在组件都不得是 symlink(创建只对干净路径放行),
  // 创建后再复检全部组件 + 规范路径归属。
  const homeRp = realpathSync(resolve(realHome));
  const expectedParent = resolve(join(homeRp, ".kaya-dev-home", "runs", profile.checkoutId));
  assertNoSymlinkComponents(homeRp, expectedParent);
  mkdirSync(profile.root, { recursive: true, mode: 0o700 });
  // root 已创建:realpath 归一(去掉 /var -> /private/var 这类上级系统
  // symlink 的表示差异),组件复检与归属判定全在规范路径空间做。
  const rp = realpathSync(resolve(profile.root));
  assertNoSymlinkComponents(homeRp, rp);
  // 规范路径必须真实落在 runs/<checkoutId>/ 内(中间级 symlink 指向
  // 同名目录会在上面的组件复检被拒,到不了这里)。
  if (!rp.startsWith(realpathSync(expectedParent) + sep)) {
    throw new Error("isolation_invalid: root outside runs/<checkoutId>");
  }
  // 正式版 HOME:~/.kaya 存在时 realpath 比较,不存在时规范化字符串比较
  // (root 已存在,若在 prod 内则 prod 必然存在 -> 两侧同取 realpath 可比)。
  const prodPath = resolve(join(realHome, ".kaya"));
  const prod = existsSync(prodPath) ? realpathSync(prodPath) : prodPath;
  if (rp === prod || rp.startsWith(prod + sep)) {
    throw new Error("isolation_invalid: inside prod HOME");
  }
}

export function writeRuntimeManifest(profile, extras = {}) {
  mkdirSync(profile.root, { recursive: true, mode: 0o700 });
  const manifest = {
    format_version: 1, mode: profile.mode,
    checkout_id: profile.checkoutId, run_id: profile.id,
    project_root: profile.projectRoot,
    identifier: profile.identifier, scheme: "kaya-dev",
    dirs: { root: profile.root, home: profile.home, target: profile.targetDir },
    ports: { vite: 0, fixture: 0, gateway: 0, webdriver: 0, proxy: 0 },
    pids: { supervisor: 0, app: 0 },
    start_evidence: {
      argv0: process.argv0 || process.argv[1] || "dev-verify",
      started_at_ms: Date.now(),
    },
    features: ["isolated-test", "mock-auth"],
    scenarios: [],
    sandbox: { install_roots: [] }, // supervisor 在 Task 4 用 installed_commands 只读解析填充
    ...extras,
  };
  const path = join(profile.root, "runtime.json");
  writeFileSync(path, JSON.stringify(manifest, null, 2) + "\n", { mode: 0o600 });
  return path;
}

export function readRuntimeManifest(manifestPath) {
  let m;
  try { m = JSON.parse(readFileSync(manifestPath, "utf8")); }
  catch { throw new Error("isolation_invalid: unreadable manifest"); }
  const fail = (why) => { throw new Error(`isolation_invalid: ${why}`); };
  if (m?.format_version !== 1) fail("format_version");
  if (m.mode !== "run") fail("mode must be run");
  // checkout_id / run_id 形态钉死(小写 hex 12 位):checkout_id 进 target
  // 正则,不校验形态等于把注入面留给清单文件。
  if (typeof m.run_id !== "string" || !/^[a-z0-9]{12}$/.test(m.run_id)) fail("run_id");
  if (typeof m.checkout_id !== "string" || !/^[a-z0-9]{12}$/.test(m.checkout_id)) fail("checkout_id");
  if (m.identifier !== `com.kaya.dev.${m.run_id}`) fail("identifier ownership");
  if (m.scheme !== "kaya-dev") fail("scheme");
  const dirs = m.dirs ?? {};
  const runRoot = resolve(join(manifestPath, ".."));
  if (resolve(dirs.root ?? "") !== runRoot) fail("dirs.root ownership");
  if (typeof dirs.home !== "string" || !resolve(dirs.home).startsWith(runRoot + "/")) fail("dirs.home");
  // target 是 per-checkout 共享目录,不在 runRoot 内:必须是绝对路径且
  // 尾部形态固定(checkout_id 已校验为小写 hex,无正则转义问题)
  const targetRe = new RegExp(`\\.kaya-dev-home/targets/${m.checkout_id}$`);
  if (typeof dirs.target !== "string" || !isAbsolute(dirs.target)) fail("dirs.target");
  if (!targetRe.test(dirs.target.replace(/\\/g, "/"))) fail("dirs.target");
  const se = m.start_evidence ?? {};
  if (typeof se.argv0 !== "string" || se.argv0 === "") fail("start_evidence.argv0");
  if (typeof se.started_at_ms !== "number" || !(se.started_at_ms > 0)) fail("start_evidence.started_at_ms");
  // ports 白名单:只允许受控五键(vite/fixture/gateway/webdriver/proxy),
  // 值必须为 0..65535 整数(0 = 未分配占位);清单端口面不随写盘漂移扩面。
  const ports = m.ports;
  if (ports === null || typeof ports !== "object" || Array.isArray(ports)) fail("ports");
  const PORT_KEYS = new Set(["vite", "fixture", "gateway", "webdriver", "proxy"]);
  for (const [k, v] of Object.entries(ports)) {
    if (!PORT_KEYS.has(k)) fail("ports key");
    if (!Number.isInteger(v) || v < 0 || v > 65535) fail("ports value");
  }
  // install_roots:允许空数组(supervisor 在 Task 4 才填充);非空时每个
  // 条目必须是非空绝对路径字符串。
  const roots = m.sandbox?.install_roots;
  if (!Array.isArray(roots)) fail("sandbox.install_roots");
  for (const r of roots) {
    if (typeof r !== "string" || r.length === 0 || !isAbsolute(r)) {
      fail("sandbox.install_roots entry");
    }
  }
  if (
    m.secrets_backend !== undefined
    && m.secrets_backend !== "in_memory"
    && m.secrets_backend !== "profile_keyring"
  ) {
    fail("secrets_backend");
  }
  return m;
}

export function tauriOverride(profile, origin) {
  // deep-link scheme 固定 kaya-dev,不覆写 plugins;identifier 仍 per-profile
  return {
    identifier: profile.identifier,
    build: { beforeDevCommand: "", devUrl: origin },
  };
}
