#!/usr/bin/env node
// macOS 本地自签 DEV 证书（"Kaya Local Dev"）安装、检测与 Cargo runner 注入工具。
// 目的：避免 debug/kaya 每次重编产生新 ad-hoc CDHash 导致 macOS Keychain ACL
// 重复弹窗；严禁用于签名正式发行证书（Developer ID / Apple Distribution）。
import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { chmodSync, existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

export const DEFAULT_LOCAL_DEV_IDENTITY = "Kaya Local Dev";
export const DEFAULT_LOCAL_DEV_IDENTIFIER = "com.kaya.dev.local";

export function cargoRunnerEnvVar(arch = process.arch) {
  if (arch === "arm64") return "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER";
  if (arch === "x64") return "CARGO_TARGET_X86_64_APPLE_DARWIN_RUNNER";
  return null;
}

export function isForbiddenReleaseIdentity(name) {
  const trimmed = typeof name === "string" ? name.trim() : "";
  return (
    trimmed.startsWith("Developer ID ") ||
    trimmed.startsWith("Apple Distribution") ||
    trimmed.startsWith("3rd Party Mac Developer")
  );
}

export function findMatchingDevIdentity(stdout, targetName) {
  if (typeof stdout !== "string" || typeof targetName !== "string" || !targetName.trim()) {
    return null;
  }
  if (isForbiddenReleaseIdentity(targetName)) {
    throw new Error("dev_codesign_release_identity_forbidden");
  }
  const lineRe = /^\s*\d+\)\s+([0-9A-Fa-f]{40})\s+"([^"]+)"/;
  for (const line of stdout.split(/\r?\n/)) {
    const match = lineRe.exec(line);
    if (!match) continue;
    const [, sha1, name] = match;
    if (name !== targetName) continue;
    if (isForbiddenReleaseIdentity(name)) {
      throw new Error("dev_codesign_release_identity_forbidden");
    }
    return sha1;
  }
  return null;
}

export function resolveLocalDevCodesignEnv({
  platform = process.platform,
  arch = process.arch,
  realHome = homedir(),
  env = process.env,
  run = spawnSync,
  runnerPath = fileURLToPath(new URL("./macos-dev-codesign-runner.sh", import.meta.url)),
} = {}) {
  if (platform !== "darwin" || env.KAYA_DEV_CODESIGN_DISABLE === "1") {
    return {};
  }
  const runnerVar = cargoRunnerEnvVar(arch);
  if (!runnerVar) {
    return {};
  }
  const explicit = env.KAYA_DEV_CODESIGN_IDENTITY?.trim() || "";
  const targetName = explicit || DEFAULT_LOCAL_DEV_IDENTITY;
  if (isForbiddenReleaseIdentity(targetName)) {
    throw new Error("dev_codesign_release_identity_forbidden");
  }
  const keychainPath = join(realHome, "Library", "Keychains", "login.keychain-db");
  if (run === spawnSync && !existsSync(keychainPath)) {
    if (explicit) {
      throw new Error(`dev_codesign_keychain_missing: ${keychainPath}`);
    }
    return {};
  }
  const found = run("security", ["find-identity", "-v", "-p", "codesigning", keychainPath], {
    encoding: "utf8",
  });
  if (found?.error || found?.status !== 0) {
    if (explicit) {
      throw new Error(`dev_codesign_identity_not_found: ${targetName}`);
    }
    return {};
  }
  const sha1 = findMatchingDevIdentity(`${found.stdout || ""}\n${found.stderr || ""}`, targetName);
  if (!sha1) {
    if (explicit) {
      throw new Error(`dev_codesign_identity_not_found: ${targetName}`);
    }
    return {};
  }
  return {
    [runnerVar]: runnerPath,
    KAYA_DEV_CODESIGN_IDENTITY: sha1,
    KAYA_DEV_CODESIGN_IDENTIFIER: DEFAULT_LOCAL_DEV_IDENTIFIER,
    KAYA_DEV_CODESIGN_KEYCHAIN: keychainPath,
  };
}

function runStatus({ realHome = homedir(), env = process.env } = {}) {
  const runnerVar = cargoRunnerEnvVar(process.arch);
  const resolved = resolveLocalDevCodesignEnv({ realHome, env });
  const installed = Boolean(resolved.KAYA_DEV_CODESIGN_IDENTITY);
  const explicit = env.KAYA_DEV_CODESIGN_IDENTITY?.trim() || "";
  console.log(
    JSON.stringify(
      {
        installed,
        identity_name: explicit || DEFAULT_LOCAL_DEV_IDENTITY,
        sha1: resolved.KAYA_DEV_CODESIGN_IDENTITY || null,
        keychain: resolved.KAYA_DEV_CODESIGN_KEYCHAIN || join(realHome, "Library", "Keychains", "login.keychain-db"),
        runner_var: runnerVar,
      },
      null,
      2,
    ),
  );
  return 0;
}

function runChecked(cmd, args, opts = {}) {
  const res = spawnSync(cmd, args, { encoding: "utf8", ...opts });
  if (res.error || res.status !== 0) {
    const detail = `${res.stderr || ""}\n${res.stdout || ""}`.trim();
    throw new Error(`${cmd}_failed:${res.status ?? "err"}:${detail}`);
  }
  return res;
}

function runSetup({ realHome = homedir(), env = process.env } = {}) {
  if (process.platform !== "darwin") {
    throw new Error("dev_codesign_macos_only");
  }
  const existing = resolveLocalDevCodesignEnv({
    realHome,
    env: { ...env, KAYA_DEV_CODESIGN_DISABLE: undefined },
  });
  if (existing.KAYA_DEV_CODESIGN_IDENTITY) {
    console.log(
      JSON.stringify(
        {
          ok: true,
          already_installed: true,
          identity_name: DEFAULT_LOCAL_DEV_IDENTITY,
          sha1: existing.KAYA_DEV_CODESIGN_IDENTITY,
          keychain: existing.KAYA_DEV_CODESIGN_KEYCHAIN,
        },
        null,
        2,
      ),
    );
    return 0;
  }

  const keychainPath = join(realHome, "Library", "Keychains", "login.keychain-db");
  if (!existsSync(keychainPath)) {
    throw new Error(`dev_codesign_keychain_missing: ${keychainPath}`);
  }

  const tmpDir = mkdtempSync(join(tmpdir(), "kaya-dev-cert-"));
  chmodSync(tmpDir, 0o700);
  try {
    const confPath = join(tmpDir, "openssl.cnf");
    const keyPath = join(tmpDir, "key.pem");
    const certPath = join(tmpDir, "cert.pem");
    const p12Path = join(tmpDir, "dev.p12");

    const opensslConf = [
      "[req]",
      "distinguished_name = dn",
      "x509_extensions = v3_codesign",
      "prompt = no",
      "",
      "[dn]",
      `CN = ${DEFAULT_LOCAL_DEV_IDENTITY}`,
      "",
      "[v3_codesign]",
      "basicConstraints = critical,CA:FALSE",
      "keyUsage = critical,digitalSignature",
      "extendedKeyUsage = critical,codeSigning",
      "subjectKeyIdentifier = hash",
      "",
    ].join("\n");
    writeFileSync(confPath, opensslConf, { mode: 0o600 });

    runChecked("/usr/bin/openssl", [
      "req",
      "-x509",
      "-newkey",
      "rsa:2048",
      "-nodes",
      "-keyout",
      keyPath,
      "-out",
      certPath,
      "-days",
      "3650",
      "-config",
      confPath,
    ]);

    const pass = randomBytes(24).toString("hex");
    runChecked("/usr/bin/openssl", [
      "pkcs12",
      "-export",
      "-inkey",
      keyPath,
      "-in",
      certPath,
      "-out",
      p12Path,
      "-passout",
      `pass:${pass}`,
      "-name",
      DEFAULT_LOCAL_DEV_IDENTITY,
    ]);

    runChecked("security", [
      "import",
      p12Path,
      "-k",
      keychainPath,
      "-P",
      pass,
      "-T",
      "/usr/bin/codesign",
    ]);

    runChecked("security", [
      "add-trusted-cert",
      "-r",
      "trustRoot",
      "-p",
      "codeSign",
      "-k",
      keychainPath,
      certPath,
    ]);

    const verify = runChecked("security", [
      "find-identity",
      "-v",
      "-p",
      "codesigning",
      keychainPath,
    ]);
    const sha1 = findMatchingDevIdentity(
      `${verify.stdout || ""}\n${verify.stderr || ""}`,
      DEFAULT_LOCAL_DEV_IDENTITY,
    );
    if (!sha1) {
      throw new Error("dev_codesign_setup_verification_failed");
    }
    console.log(
      JSON.stringify(
        {
          ok: true,
          created: true,
          identity_name: DEFAULT_LOCAL_DEV_IDENTITY,
          sha1,
          keychain: keychainPath,
        },
        null,
        2,
      ),
    );
    return 0;
  } finally {
    rmSync(tmpDir, { recursive: true, force: true });
  }
}

const invokedDirectly = (() => {
  const entry = process.argv[1];
  if (typeof entry !== "string") return false;
  try {
    return import.meta.url === pathToFileURL(resolve(entry)).href;
  } catch {
    return false;
  }
})();

if (invokedDirectly) {
  const cmd = process.argv[2] || "status";
  try {
    if (cmd === "status") process.exitCode = runStatus({});
    else if (cmd === "setup") process.exitCode = runSetup({});
    else {
      console.error("Usage: node scripts/macos-dev-codesign.mjs <status|setup>");
      process.exitCode = 1;
    }
  } catch (err) {
    console.error(`[macos-dev-codesign] ${err?.message || String(err)}`);
    process.exitCode = 1;
  }
}
