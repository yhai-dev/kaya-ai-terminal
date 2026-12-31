import { test } from "node:test";
import assert from "node:assert/strict";
import {
  mkdtempSync, mkdirSync, readFileSync, rmSync, symlinkSync, writeFileSync,
  existsSync, lstatSync, readdirSync, readlinkSync, statSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import {
  checkoutIdForPath, interactiveProfile, runProfile, randomRunId,
  assertRunRootIsolated, writeRuntimeManifest, readRuntimeManifest, tauriOverride,
  ensureInteractiveLoginKeychain,
} from "./dev-profiles.mjs";

const tempHome = () => mkdtempSync(join(tmpdir(), "kaya-dev-profiles-"));

test("交互 profile 兼容现有布局:HOME 即 profile 根、target 独立、scheme 固定 kaya-dev", () => {
  const home = tempHome();
  const a = interactiveProfile(home, "/repo/worktree-a");
  const again = interactiveProfile(home, "/repo/worktree-a");
  assert.equal(a.id, again.id);
  assert.equal(a.id, checkoutIdForPath("/repo/worktree-a"));
  assert.match(a.id, /^[a-z0-9]{12}$/);
  assert.equal(a.mode, "interactive");
  // HOME 就是 profiles/<id>,不再有 root/home 分层
  assert.equal(a.root, join(home, ".kaya-dev-home", "profiles", a.id));
  assert.equal(a.home, a.root);
  assert.equal(a.targetDir, join(home, ".kaya-dev-home", "targets", a.id));
  assert.equal(a.identifier, `com.kaya.dev.${a.id}`);
  assert.equal(a.scheme, "kaya-dev"); // 固定 scheme,不做 per-profile 动态派生
  // 统一 Agent 配置根 env
  assert.equal(a.env.HOME, a.home);
  assert.equal(a.env.KIMI_CODE_HOME, join(a.home, ".kimi-code"));
  assert.equal(a.env.CLAUDE_CONFIG_DIR, join(a.home, ".claude"));
  assert.equal(a.env.CODEX_HOME, join(a.home, ".codex"));
  assert.equal(a.env.XDG_CONFIG_HOME, join(a.home, ".config"));
  // TMPDIR **不**进交互 profile(独立审查 I5):那个目录没人创建,注入
  // 会让 `tauri:dev:isolated` 的进程起不来。
  assert.equal(a.env.TMPDIR, undefined);
  assert.equal(a.env.KIMI_CODE_TRUST_WORKSPACE, undefined);
  const other = interactiveProfile(home, "/repo/worktree-b");
  assert.notEqual(a.id, other.id);
});

test("run profile:root/home 分层、target 按 checkout 共享、随机 run id", () => {
  const home = tempHome();
  const p1 = runProfile(home, "/repo/worktree-a");
  const p2 = runProfile(home, "/repo/worktree-a");
  assert.notEqual(p1.id, p2.id, "两次 run id 必须随机不同");
  for (const id of [p1.id, p2.id, randomRunId()]) {
    assert.match(id, /^[a-z0-9]{12}$/);
  }
  assert.equal(p1.checkoutId, checkoutIdForPath("/repo/worktree-a"));
  assert.equal(p1.checkoutId, p2.checkoutId);
  assert.equal(p1.mode, "run");
  assert.equal(p1.root, join(home, ".kaya-dev-home", "runs", p1.checkoutId, p1.id));
  assert.equal(p1.home, join(p1.root, "home"));
  // per-checkout 共享 target,避免每次 run 全量重编译
  assert.equal(p1.targetDir, join(home, ".kaya-dev-home", "targets", p1.checkoutId));
  assert.equal(p2.targetDir, p1.targetDir);
  assert.equal(p1.identifier, `com.kaya.dev.${p1.id}`);
  assert.equal(p1.scheme, "kaya-dev");
  assert.equal(p1.env.KAYA_VERIFY_MANIFEST, join(p1.root, "runtime.json"));
  assert.equal(p1.env.HOME, p1.home);
  assert.equal(p1.env.TMPDIR, join(p1.home, "tmp"));
  assert.equal(p1.env.KIMI_CODE_TRUST_WORKSPACE, "1");
});

test("assertRunRootIsolated 先创建后校验:~/.kaya 不存在不崩溃、拒绝 prod HOME 与 symlink 逃逸", () => {
  const home = tempHome(); // 此临时 home 下不存在 .kaya
  const p = runProfile(home, "/repo/worktree-a");
  assertRunRootIsolated(p, home); // root 尚不存在:应自行 0o700 创建并通过
  assert.equal(statSync(p.root).mode & 0o777, 0o700);
  assert.throws(
    () => assertRunRootIsolated({ ...p, root: join(home, ".kaya") }, home),
    /isolation_invalid/,
  );
  const outside = mkdtempSync(join(tmpdir(), "kaya-outside-"));
  const link = join(home, ".kaya-dev-home", "runs", p.checkoutId, "escape-" + p.id);
  symlinkSync(outside, link);
  assert.throws(() => assertRunRootIsolated({ ...p, root: link }, home), /isolation_invalid/);
});

test("运行清单:默认证据非空、0o600;缺/空证据、id 归属不符都拒绝", () => {
  const home = tempHome();
  const p = runProfile(home, "/repo/worktree-a");
  const path = writeRuntimeManifest(p, { ports: { vite: 41234, fixture: 0, gateway: 0 } });
  assert.equal(statSync(path).mode & 0o777, 0o600);
  const written = JSON.parse(readFileSync(path, "utf8"));
  assert.notEqual(written.start_evidence.argv0, "");
  assert.ok(written.start_evidence.started_at_ms > 0);
  const m = readRuntimeManifest(path);
  assert.equal(m.run_id, p.id);
  assert.equal(m.identifier, `com.kaya.dev.${p.id}`);
  assert.equal(m.scheme, "kaya-dev");
  assert.equal(m.ports.vite, 41234);
  // 缺 start_evidence
  writeFileSync(path, JSON.stringify({ format_version: 1, mode: "run", checkout_id: p.checkoutId,
    run_id: p.id, identifier: p.identifier, scheme: "kaya-dev",
    dirs: { root: p.root, home: p.home, target: p.targetDir } }));
  assert.throws(() => readRuntimeManifest(path), /isolation_invalid/);
  // 空 argv0
  writeFileSync(path, JSON.stringify({ ...m, start_evidence: { argv0: "", started_at_ms: 1 } }));
  assert.throws(() => readRuntimeManifest(path), /isolation_invalid/);
  // identifier 与 run_id 归属不符
  writeFileSync(path, JSON.stringify({ ...m, identifier: "com.kaya.dev.zzz999zzz999" }));
  assert.throws(() => readRuntimeManifest(path), /isolation_invalid/);
});

test("tauriOverride 只覆盖 identifier/build,不带 plugins(deep-link scheme 固定)", () => {
  const home = tempHome();
  const p = interactiveProfile(home, "/repo/worktree-a");
  const override = tauriOverride(p, "http://127.0.0.1:41234");
  assert.equal(override.identifier, p.identifier);
  assert.equal(override.build.beforeDevCommand, "");
  assert.equal(override.build.devUrl, "http://127.0.0.1:41234");
  assert.equal(override.plugins, undefined);
});

test("assertRunRootIsolated 拒绝中间级 symlink(创建前已存在 / 指向同名目录)", () => {
  const home = tempHome();
  const p = runProfile(home, "/repo/worktree-a");
  // 1) `.kaya-dev-home` 级:首次调用前已是 symlink(尚无任何目录创建)。
  const outside1 = mkdtempSync(join(tmpdir(), "kaya-outside1-"));
  symlinkSync(outside1, join(home, ".kaya-dev-home"));
  assert.throws(() => assertRunRootIsolated(p, home), /isolation_invalid/);
  rmSync(join(home, ".kaya-dev-home")); // 摘掉 symlink 本身,继续下一 case
  // 2) runs/<checkoutId> 级:指向**同名**目录 —— 只比最后一级的
  //    实现测不出来,必须逐组件检查。
  mkdirSync(join(home, ".kaya-dev-home", "runs"), { recursive: true });
  const outside2 = mkdtempSync(join(tmpdir(), "kaya-outside2-"));
  const escaped = join(outside2, "runs", p.checkoutId);
  mkdirSync(escaped, { recursive: true });
  symlinkSync(escaped, join(home, ".kaya-dev-home", "runs", p.checkoutId));
  assert.throws(() => assertRunRootIsolated(p, home), /isolation_invalid/);
});

test("readRuntimeManifest 校验 checkout_id 形态、install_roots 条目与 dirs.target 绝对性", () => {
  const home = tempHome();
  const p = runProfile(home, "/repo/worktree-a");
  const path = writeRuntimeManifest(p, {});
  const m = readRuntimeManifest(path);
  // checkout_id 形态(防注入 target 正则):坏 id + 配合同名尾巴此前可通过
  writeFileSync(path, JSON.stringify({ ...m, checkout_id: "zzz",
    dirs: { ...m.dirs, target: "/tmp/.kaya-dev-home/targets/zzz" } }));
  assert.throws(() => readRuntimeManifest(path), /isolation_invalid/);
  writeFileSync(path, JSON.stringify(m));
  // install_roots:允许空数组(Task 4 晚填);条目必须是非空绝对路径字符串
  for (const bad of [[123], [""], ["relative/path"]]) {
    writeFileSync(path, JSON.stringify({ ...m, sandbox: { install_roots: bad } }));
    assert.throws(() => readRuntimeManifest(path), /isolation_invalid/);
  }
  writeFileSync(path, JSON.stringify({ ...m, sandbox: { install_roots: ["/abs/agent-root"] } }));
  assert.equal(readRuntimeManifest(path).sandbox.install_roots[0], "/abs/agent-root");
  // dirs.target 必须绝对(尾部形态之外)
  writeFileSync(path, JSON.stringify({ ...m,
    dirs: { ...m.dirs, target: `.kaya-dev-home/targets/${m.checkout_id}` } }));
  assert.throws(() => readRuntimeManifest(path), /isolation_invalid/);
});

test("运行清单 ports 白名单:webdriver/proxy 受控键,未知键与非法值拒绝", () => {
  const home = tempHome();
  const p = runProfile(home, "/repo/worktree-a");
  // 默认端口面包含 webdriver/proxy(占位 0)。
  const path = writeRuntimeManifest(p);
  const written = JSON.parse(readFileSync(path, "utf8"));
  assert.deepEqual(written.ports, { vite: 0, fixture: 0, gateway: 0, webdriver: 0, proxy: 0 });
  // 合法:受控五键,0..65535。
  writeFileSync(path, JSON.stringify({ ...written, ports: { vite: 1, fixture: 2, gateway: 3, webdriver: 4, proxy: 5 } }));
  assert.equal(readRuntimeManifest(path).ports.proxy, 5);
  // 未知键拒绝(不随清单漂移扩面)。
  writeFileSync(path, JSON.stringify({ ...written, ports: { ...written.ports, other: 6 } }));
  assert.throws(() => readRuntimeManifest(path), /ports/);
  // 非整数 / 越界拒绝。
  writeFileSync(path, JSON.stringify({ ...written, ports: { ...written.ports, webdriver: "x" } }));
  assert.throws(() => readRuntimeManifest(path), /ports/);
  writeFileSync(path, JSON.stringify({ ...written, ports: { ...written.ports, proxy: 70000 } }));
  assert.throws(() => readRuntimeManifest(path), /ports/);
  writeFileSync(path, JSON.stringify({ ...written, ports: { ...written.ports, proxy: -1 } }));
  assert.throws(() => readRuntimeManifest(path), /ports/);
  // ports 非对象拒绝。
  writeFileSync(path, JSON.stringify({ ...written, ports: null }));
  assert.throws(() => readRuntimeManifest(path), /ports/);
});

// 回归(独立审查 I5):TMPDIR 只给验收 run profile —— 交互 profile 注入一个
// 没人创建的目录,会让 `tauri:dev:isolated` 的进程起不来。
test("TMPDIR 只进 run profile:交互 profile 不注入(否则 tauri:dev:isolated 起不来)", () => {
  const interactive = interactiveProfile("/tmp/kaya-profile-home", "/tmp/checkout");
  assert.equal(interactive.env.TMPDIR, undefined);
  const run = runProfile("/tmp/kaya-profile-home", "/tmp/checkout");
  assert.equal(run.env.TMPDIR, join(run.root, "home", "tmp"));
  assert.equal(run.env.TMPDIR.startsWith(run.root), true);
});

// macOS 隔离 HOME 的默认 login keychain:全新 profile 缺少
// `Library/Keychains/login.keychain-db`,系统 `security default-keychain -d user`
// 会报 "A default keychain could not be found",统一 vault 随之读写失败。
// 交互 provisioning 只补这一个 symlink;已有文件 / 目录 / 任意链接(含坏链接)
// 一律原样保留,不迁移、不覆盖。
const KEYCHAIN_REL = join("Library", "Keychains", "login.keychain-db");

function seedLoginKeychain(realHome) {
  const source = join(realHome, KEYCHAIN_REL);
  mkdirSync(join(realHome, "Library", "Keychains"), { recursive: true });
  writeFileSync(source, "real-login-keychain-placeholder");
  return source;
}

test("macOS 交互 profile 缺失 login keychain 时创建指向真实用户钥匙串的 symlink", () => {
  const realHome = tempHome();
  const source = seedLoginKeychain(realHome);
  const profile = interactiveProfile(realHome, "/repo/worktree-a");
  const result = ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome });
  const target = join(profile.home, KEYCHAIN_REL);
  assert.equal(result.created, true);
  assert.equal(result.target, target);
  assert.equal(result.source, source);
  assert.equal(lstatSync(target).isSymbolicLink(), true);
  assert.equal(readlinkSync(target), source);
  // 源钥匙串本身不被改写
  assert.equal(readFileSync(source, "utf8"), "real-login-keychain-placeholder");
});

test("重复初始化幂等:第二次调用保留原 symlink 且不重建", () => {
  const realHome = tempHome();
  const source = seedLoginKeychain(realHome);
  const profile = interactiveProfile(realHome, "/repo/worktree-a");
  const first = ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome });
  assert.equal(first.created, true);
  const target = join(profile.home, KEYCHAIN_REL);
  const second = ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome });
  assert.equal(second.created, false);
  assert.equal(lstatSync(target).isSymbolicLink(), true);
  assert.equal(readlinkSync(target), source);
});

test("已有普通文件 / 目录 / 外部链接 / 坏链接都原样保留,绝不覆盖", () => {
  const realHome = tempHome();
  seedLoginKeychain(realHome);
  const outside = mkdtempSync(join(tmpdir(), "kaya-outside-keychain-"));
  const outsideFile = join(outside, "other.keychain-db");
  writeFileSync(outsideFile, "other");
  const cases = [
    {
      name: "普通文件",
      prepare(target) { writeFileSync(target, "keep-me"); },
      verify(target) {
        assert.equal(lstatSync(target).isSymbolicLink(), false);
        assert.equal(readFileSync(target, "utf8"), "keep-me");
      },
    },
    {
      name: "目录",
      prepare(target) { mkdirSync(target); },
      verify(target) {
        assert.equal(lstatSync(target).isDirectory(), true);
        assert.deepEqual(readdirSync(target), []);
      },
    },
    {
      name: "外部 symlink",
      prepare(target) { symlinkSync(outsideFile, target); },
      verify(target) { assert.equal(readlinkSync(target), outsideFile); },
    },
    {
      name: "坏 symlink",
      prepare(target) { symlinkSync(join(outside, "gone.keychain-db"), target); },
      verify(target) {
        assert.equal(lstatSync(target).isSymbolicLink(), true);
        assert.equal(readlinkSync(target), join(outside, "gone.keychain-db"));
      },
    },
  ];
  for (const [i, c] of cases.entries()) {
    const profile = interactiveProfile(realHome, `/repo/worktree-${i}`);
    const target = join(profile.home, KEYCHAIN_REL);
    mkdirSync(join(profile.home, "Library", "Keychains"), { recursive: true });
    c.prepare(target);
    const result = ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome });
    assert.equal(result.created, false, c.name);
    c.verify(target);
  }
});

test("已有坏 symlink 时即使源钥匙串缺失也保留链接、不报错", () => {
  const realHome = tempHome(); // 无源 keychain
  const profile = interactiveProfile(realHome, "/repo/worktree-a");
  const target = join(profile.home, KEYCHAIN_REL);
  mkdirSync(join(profile.home, "Library", "Keychains"), { recursive: true });
  symlinkSync(join(realHome, "gone.keychain-db"), target);
  const result = ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome });
  assert.equal(result.created, false);
  assert.equal(readlinkSync(target), join(realHome, "gone.keychain-db"));
});

test("非 macOS 零副作用:不建 profile 目录、不建链接,源缺失也不报错", () => {
  const realHome = tempHome(); // 无源 keychain
  const profile = interactiveProfile(realHome, "/repo/worktree-a");
  const result = ensureInteractiveLoginKeychain(profile, { platform: "linux", realHome });
  assert.equal(result.created, false);
  assert.equal(existsSync(profile.home), false);
  assert.equal(existsSync(join(profile.home, "Library")), false);
});

test("macOS 源钥匙串缺失时明确报错,且不创建指向不存在源的链接", () => {
  const realHome = tempHome(); // 无源 keychain
  const profile = interactiveProfile(realHome, "/repo/worktree-a");
  assert.throws(
    () => ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome }),
    /default login keychain not found/,
  );
  assert.equal(existsSync(join(profile.home, KEYCHAIN_REL)), false);
  assert.equal(existsSync(join(profile.home, "Library")), false, "失败路径不应留下父目录");
});

test("非交互 profile 直接误调用时在任何 fs 副作用前明确报错", () => {
  const realHome = tempHome();
  seedLoginKeychain(realHome);
  const profile = runProfile(realHome, "/repo/worktree-a");
  assert.throws(
    () => ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome }),
    /interactive profile/,
  );
  assert.equal(existsSync(profile.root), false, "误调用不得创建 run root");
  assert.equal(existsSync(join(profile.home, "Library")), false, "误调用不得创建任何目录或链接");
});

test("macOS 源 login keychain 不是普通文件(目录)时明确报错且不创建父目录或链接", () => {
  const realHome = tempHome();
  mkdirSync(join(realHome, KEYCHAIN_REL), { recursive: true }); // 源是目录
  const profile = interactiveProfile(realHome, "/repo/worktree-a");
  assert.throws(
    () => ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome }),
    /default login keychain not found/,
  );
  assert.equal(existsSync(join(profile.home, KEYCHAIN_REL)), false);
  assert.equal(existsSync(join(profile.home, "Library")), false, "失败路径不应留下父目录");
});

// —— 并发兜底 / 错误语境 / 悬空链接(2026-11-14 #185 复审)——
//
// EEXIST 兜底在真实文件系统上窗口极窄(另一个进程必须恰好插在 lstat 与
// symlink 之间),没有注入 seam 就没法稳定测到。最小 seam:只替换四个
// 同步调用,生产默认仍是 node:fs 本身(无行为变化)。
function fakeKeychainFs({
  lstat = () => { throw errno("ENOENT"); },
  stat = () => ({ isFile: () => true }),
  mkdir = () => {},
  symlink = () => {},
} = {}) {
  return {
    lstat: (...args) => lstat(...args),
    stat: (...args) => stat(...args),
    mkdir: (...args) => mkdir(...args),
    symlink: (...args) => symlink(...args),
  };
}

function errno(code) {
  const error = new Error(`injected ${code}`);
  error.code = code;
  return error;
}

test("并发 TARGET 竞态:lstat 与 symlink 之间目标出现 → 保留对方结果、不报错", () => {
  const realHome = tempHome();
  const source = seedLoginKeychain(realHome);
  const profile = interactiveProfile(realHome, "/repo/worktree-race");
  let symlinkAttempts = 0;
  const fs = fakeKeychainFs({
    // 目标在 lstat 那一刻还不存在(另一进程也刚走到这里)。
    lstat: () => { throw errno("ENOENT"); },
    // 对方先建成:我们的 symlink 撞 EEXIST。
    symlink: (from, to) => {
      symlinkAttempts += 1;
      assert.equal(from, source);
      assert.equal(to, join(profile.home, KEYCHAIN_REL));
      throw errno("EEXIST");
    },
  });
  const result = ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome, fs });
  assert.equal(symlinkAttempts, 1);
  assert.equal(result.created, false, "EEXIST = 对方已建成,不是我们创建的");
  assert.equal(result.target, join(profile.home, KEYCHAIN_REL));
  assert.equal(result.dangling, undefined, "竞态兜底不猜链接是否有效");
  // 生产默认行为不变:真实 fs 下同一 HOME 的第二次调用仍是幂等 no-op。
  const real = ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome });
  assert.equal(real.created, true);
  assert.equal(ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome }).created, false);
});

test("底层 fs 失败带固定 keychain 语境与原始错误码,不回显额外内容", () => {
  const realHome = tempHome();
  seedLoginKeychain(realHome);
  const profile = interactiveProfile(realHome, "/repo/worktree-err");
  const cases = [
    { stage: "lstat target", fs: fakeKeychainFs({ lstat: () => { throw errno("EACCES"); } }) },
    { stage: "stat source", fs: fakeKeychainFs({ stat: () => { throw errno("EIO"); } }) },
    {
      stage: "mkdir parent",
      fs: fakeKeychainFs({ mkdir: () => { throw errno("ENOTDIR"); } }),
    },
    {
      stage: "symlink",
      fs: fakeKeychainFs({ symlink: () => { throw errno("EACCES"); } }),
    },
  ];
  for (const { stage, fs } of cases) {
    assert.throws(
      () => ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome, fs }),
      (error) => {
        assert.match(error.message, /^isolated dev HOME login keychain provisioning failed: /);
        assert.match(error.message, new RegExp(`${stage.replace(/ /g, "\\s")} \\(E[A-Z]+\\)$`));
        const code = /\((E[A-Z]+)\)$/.exec(error.message)?.[1];
        assert.equal(error.code, code);
        // 不把底层 message(含路径/注入文本)拼进来。
        assert.ok(!error.message.includes("injected E"), error.message);
        return true;
      },
      stage,
    );
  }
  // 非 macOS 仍然零 fs 访问:即使 seam 全是炸弹也不该被调用。
  const boom = fakeKeychainFs({
    lstat: () => { throw errno("EACCES"); },
  });
  assert.deepEqual(
    ensureInteractiveLoginKeychain(profile, { platform: "linux", realHome, fs: boom }),
    { created: false, target: null, source: null },
  );
});

// 目标**已存在**时跟随 links 读 stat 失败(lstat 命中 → stat EACCES/EIO):
// 这一段不能被 lstat 的 try/catch 再包一次,否则 stage 会被误记成
// `lstat target` —— 报告指向错的系统调用,而且错误被套了两层前缀。
// 精确断言:**只包装一次**、stage 逐字是 `stat target`。
test("目标已存在、跟随 stat 失败:只包一次且 stage 精确为 stat target", () => {
  const realHome = tempHome();
  seedLoginKeychain(realHome);
  const profile = interactiveProfile(realHome, "/repo/worktree-stat-target");
  for (const code of ["EACCES", "EIO", "ENOTDIR"]) {
    const fs = fakeKeychainFs({
      // 目标存在(lstat 命中,不跟随链接)。
      lstat: () => ({ isSymbolicLink: () => true, isDirectory: () => false }),
      stat: () => { throw errno(code); },
    });
    assert.throws(
      () => ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome, fs }),
      (error) => {
        const stages = [...error.message.matchAll(/provisioning failed: ([a-z ]+) \(E[A-Z]+\)/g)]
          .map((m) => m[1]);
        assert.deepEqual(stages, ["stat target"], `${code}: stage 必须精确且只出现一次`);
        assert.equal(
          error.message.split("provisioning failed:").length - 1,
          1,
          `${code}: 错误只允许被包装一次(双层前缀 = 外层又包了一次)`,
        );
        assert.ok(
          !error.message.includes("lstat target"),
          `${code}: stat 失败不得被误记成 lstat 阶段:${error.message}`,
        );
        assert.equal(error.code, code);
        return true;
      },
      code,
    );
  }
  // 对照:lstat 自己失败时 stage 才是 `lstat target`(不能被上面的收窄弄丢)。
  assert.throws(
    () =>
      ensureInteractiveLoginKeychain(profile, {
        platform: "darwin",
        realHome,
        fs: fakeKeychainFs({ lstat: () => { throw errno("EACCES"); } }),
      }),
    /provisioning failed: lstat target \(EACCES\)$/,
  );
});

test("目标已是悬空 symlink:原样保留 + 固定 warning(绝不覆盖 / 迁移)", () => {
  const realHome = tempHome();
  const source = seedLoginKeychain(realHome);
  const profile = interactiveProfile(realHome, "/repo/worktree-dangling");
  const target = join(profile.home, KEYCHAIN_REL);
  mkdirSync(join(profile.home, "Library", "Keychains"), { recursive: true });
  symlinkSync(join(realHome, "gone.keychain-db"), target);
  const result = ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome });
  assert.equal(result.created, false);
  assert.equal(result.dangling, true);
  assert.equal(typeof result.warning, "string");
  assert.match(result.warning, /dangling symlink/);
  // 链接本身逐字未变:不覆盖、不迁移到真实源。
  assert.equal(readlinkSync(target), join(realHome, "gone.keychain-db"));
  assert.notEqual(readlinkSync(target), source);
  // 有效链接(不悬空)不报 warning。
  const healthy = interactiveProfile(realHome, "/repo/worktree-healthy");
  assert.equal(
    ensureInteractiveLoginKeychain(healthy, { platform: "darwin", realHome }).warning,
    undefined,
  );
  // 普通文件 / 目录不是链接,同样不报悬空。
  const asFile = interactiveProfile(realHome, "/repo/worktree-file");
  mkdirSync(join(asFile.home, "Library", "Keychains"), { recursive: true });
  writeFileSync(join(asFile.home, KEYCHAIN_REL), "keep-me");
  assert.equal(
    ensureInteractiveLoginKeychain(asFile, { platform: "darwin", realHome }).dangling,
    undefined,
  );
});

test("源 login keychain 为指向普通文件的 symlink 时仍允许建立 profile 链接", () => {
  const realHome = tempHome();
  const actual = join(realHome, "actual-login.keychain-db");
  writeFileSync(actual, "real-login-keychain-placeholder");
  mkdirSync(join(realHome, "Library", "Keychains"), { recursive: true });
  symlinkSync(actual, join(realHome, KEYCHAIN_REL));
  const profile = interactiveProfile(realHome, "/repo/worktree-a");
  const result = ensureInteractiveLoginKeychain(profile, { platform: "darwin", realHome });
  assert.equal(result.created, true);
  assert.equal(
    readFileSync(join(profile.home, KEYCHAIN_REL), "utf8"),
    "real-login-keychain-placeholder",
  );
});

test("readRuntimeManifest 校验可选 secrets_backend 白名单", () => {
  const home = tempHome();
  const p = runProfile(home, "/repo/worktree-a");
  const path = writeRuntimeManifest(p, {});
  assert.equal(readRuntimeManifest(path).secrets_backend, undefined);
  const base = JSON.parse(readFileSync(path, "utf8"));
  for (const valid of ["in_memory", "profile_keyring"]) {
    writeFileSync(path, JSON.stringify({ ...base, secrets_backend: valid }));
    assert.equal(readRuntimeManifest(path).secrets_backend, valid);
  }
  for (const invalid of ["keyring", "host", 123, null]) {
    writeFileSync(path, JSON.stringify({ ...base, secrets_backend: invalid }));
    assert.throws(() => readRuntimeManifest(path), /secrets_backend/);
  }
});
