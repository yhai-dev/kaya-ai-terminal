import assert from "node:assert/strict";
import { test } from "node:test";
import {
  DEFAULT_LOCAL_DEV_IDENTIFIER,
  DEFAULT_LOCAL_DEV_IDENTITY,
  cargoRunnerEnvVar,
  findMatchingDevIdentity,
  isForbiddenReleaseIdentity,
  resolveLocalDevCodesignEnv,
} from "./macos-dev-codesign.mjs";

test("cargoRunnerEnvVar 按 macOS 架构映射 runner 变量", () => {
  assert.equal(cargoRunnerEnvVar("arm64"), "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER");
  assert.equal(cargoRunnerEnvVar("x64"), "CARGO_TARGET_X86_64_APPLE_DARWIN_RUNNER");
  assert.equal(cargoRunnerEnvVar("ia32"), null);
});

test("isForbiddenReleaseIdentity 与 findMatchingDevIdentity 严禁误用正式发行证书", () => {
  for (const forbidden of [
    "Developer ID Application: Example Corp (TESTTEAM01)",
    "Developer ID Installer: Example Corp (TESTTEAM01)",
    "Apple Distribution: Example Corp (TESTTEAM01)",
    "3rd Party Mac Developer Application: Example Corp",
  ]) {
    assert.equal(isForbiddenReleaseIdentity(forbidden), true);
    assert.throws(
      () => findMatchingDevIdentity(`  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "${forbidden}"`, forbidden),
      /dev_codesign_release_identity_forbidden/,
    );
  }
  assert.equal(isForbiddenReleaseIdentity(DEFAULT_LOCAL_DEV_IDENTITY), false);
});

test("resolveLocalDevCodesignEnv 在非 macOS 或禁用开关时返回空对象", () => {
  assert.deepEqual(resolveLocalDevCodesignEnv({ platform: "linux", arch: "arm64" }), {});
  assert.deepEqual(
    resolveLocalDevCodesignEnv({
      platform: "darwin",
      arch: "arm64",
      env: { KAYA_DEV_CODESIGN_DISABLE: "1" },
    }),
    {},
  );
});

test("resolveLocalDevCodesignEnv 解析 Kaya Local Dev 并拒绝显式指定正式证书", () => {
  const sha1 = "0123456789ABCDEF0123456789ABCDEF01234567";
  const mockRun = () => ({
    status: 0,
    stdout: [
      `  1) BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB "Developer ID Application: Fake"`,
      `  2) ${sha1} "Kaya Local Dev"`,
      `     2 valid identities found`,
    ].join("\n"),
    stderr: "",
  });
  const env = resolveLocalDevCodesignEnv({
    platform: "darwin",
    arch: "arm64",
    realHome: "/Users/tester",
    env: {},
    run: mockRun,
    runnerPath: "/repo/scripts/macos-dev-codesign-runner.sh",
  });
  assert.deepEqual(env, {
    CARGO_TARGET_AARCH64_APPLE_DARWIN_RUNNER: "/repo/scripts/macos-dev-codesign-runner.sh",
    KAYA_DEV_CODESIGN_IDENTITY: sha1,
    KAYA_DEV_CODESIGN_IDENTIFIER: DEFAULT_LOCAL_DEV_IDENTIFIER,
    KAYA_DEV_CODESIGN_KEYCHAIN: "/Users/tester/Library/Keychains/login.keychain-db",
  });

  // 未安装默认证书时静默回退（adhoc），显式指定不存在证书或发行证书则抛错
  const missingDefault = resolveLocalDevCodesignEnv({
    platform: "darwin",
    arch: "arm64",
    realHome: "/Users/tester",
    env: {},
    run: () => ({ status: 0, stdout: "0 valid identities found\n", stderr: "" }),
  });
  assert.deepEqual(missingDefault, {});

  assert.throws(
    () =>
      resolveLocalDevCodesignEnv({
        platform: "darwin",
        arch: "arm64",
        realHome: "/Users/tester",
        env: { KAYA_DEV_CODESIGN_IDENTITY: "Missing Cert" },
        run: () => ({ status: 0, stdout: "0 valid identities found\n", stderr: "" }),
      }),
    /dev_codesign_identity_not_found/,
  );

  assert.throws(
    () =>
      resolveLocalDevCodesignEnv({
        platform: "darwin",
        arch: "arm64",
        realHome: "/Users/tester",
        env: { KAYA_DEV_CODESIGN_IDENTITY: "Developer ID Application: Test" },
        run: mockRun,
      }),
    /dev_codesign_release_identity_forbidden/,
  );
});
