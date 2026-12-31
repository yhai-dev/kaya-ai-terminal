// 发布版本与 tag 的唯一分类器：workflow、文档覆盖与测试都只从这里取阶段 /
// 通道，避免各自写宽松正则。闭集见 docs/superpowers/specs/2026-11-26-prerelease-channels-design.md §2.1。
import { appendFile, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

const CORE = String.raw`(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)`;
const VERSION = new RegExp(String.raw`^${CORE}(?:-(alpha|beta|rc)\.([1-9]\d*))?$`);
const CLOSED_SET = "X.Y.Z[-alpha.N|-beta.N|-rc.N]";

const CHANNEL_BY_STAGE = {
  stable: "stable",
  alpha: "alpha",
  beta: "beta",
  // RC 只走 Beta 通道（设计 §2.2）：RC 用户已经接受 Beta 级不稳定度。
  rc: "beta",
};

const WIX_STAGE_OFFSET = {
  alpha: 0,
  beta: 10_000,
  rc: 20_000,
};

// macOS CFBundleVersion 只允许 1–3 段点分整数（不能复用 4 段 wix_version），
// 而相邻 patch 的 X.Y.Z 之间不存在可用整数区间，因此同一 patch 的全部预发布
// 与正式版必须共享一个编码块：third = patch * 10000 + 阶段码，正式版固定占据
// 块顶 9999，保证同一 X.Y.Z 的 alpha < beta < rc < stable 且跨版本单调。
const MACOS_PATCH_BLOCK = 10_000;
const MACOS_STAGE_BASE = {
  alpha: 1_000,
  beta: 4_000,
  rc: 7_000,
};
const MACOS_STABLE_CODE = 9_999;
const MACOS_PRERELEASE_NUMBER_MAX = 999;

export function parseReleaseVersion(value) {
  const text = typeof value === "string" ? value : "";
  const match = VERSION.exec(text);
  if (!match) throw new Error(`非法发布版本：${JSON.stringify(text)}（仅允许 ${CLOSED_SET}）`);
  const stage = match[4] ?? "stable";
  return {
    version: text,
    stage,
    channel: CHANNEL_BY_STAGE[stage],
    prerelease: stage !== "stable",
  };
}

/**
 * 为预发布版本生成 Windows MSI (WiX) 接受的纯数字 4 段版本号 `major.minor.patch.build`。
 * 正式版返回 null（继续直接沿用 tauri.conf.json 中的 X.Y.Z）。
 * WiX 约束：major/minor <= 255，patch/build <= 65535；预发布 build 按阶段单调偏移
 * （alpha: 1..9999，beta: 10001..19999，rc: 20001..29999）。
 */
export function wixVersionForRelease(value) {
  const parsed = parseReleaseVersion(value);
  if (!parsed.prerelease) return null;
  const match = VERSION.exec(parsed.version);
  const major = Number(match[1]);
  const minor = Number(match[2]);
  const patch = Number(match[3]);
  const preNumber = Number(match[5]);
  if (major > 255 || minor > 255 || patch > 65_535) {
    throw new Error(`发布版本 ${parsed.version} 超出 Windows MSI ProductVersion 数值上限 (255.255.65535)`);
  }
  if (!Number.isSafeInteger(preNumber) || preNumber < 1 || preNumber > 9_999) {
    throw new Error(`预发布序号 ${parsed.version} 超出 Windows MSI build 段支持上限 (1..9999)`);
  }
  const build = WIX_STAGE_OFFSET[parsed.stage] + preNumber;
  return `${major}.${minor}.${patch}.${build}`;
}

export function parseReleaseTag(value) {
  const text = typeof value === "string" ? value : "";
  if (!text.startsWith("v")) throw new Error(`非法发布版本 tag：${JSON.stringify(text)}（必须以 v 开头）`);
  return { tag: text, ...parseReleaseVersion(text.slice(1)) };
}

/**
 * 为 macOS Info.plist 派生合法的 CFBundleShortVersionString 与 CFBundleVersion。
 * ShortVersion 恒为 X.Y.Z（用户可见版本不携带预发布后缀）；CFBundleVersion 是
 * 3 段点分整数 `major.minor.(patch*10000 + 阶段码)`：alpha.N → 1000+N、
 * beta.N → 4000+N、rc.N → 7000+N、正式版 → 9999（N 限 1..999），对同一 X.Y.Z
 * 保持 alpha < beta < rc < stable，且与相邻 patch / minor / major 全序单调唯一。
 * package.json 与 tauri*.conf.json 的 version 始终保留完整 SemVer，本函数只服务
 * 构建期 Info.plist 覆盖，不影响 updater 比较语义。
 */
export function macosVersionsForRelease(value) {
  const parsed = parseReleaseVersion(value);
  const match = VERSION.exec(parsed.version);
  const major = Number(match[1]);
  const minor = Number(match[2]);
  const patch = Number(match[3]);
  let code = MACOS_STABLE_CODE;
  if (parsed.prerelease) {
    const preNumber = Number(match[5]);
    if (!Number.isSafeInteger(preNumber) || preNumber < 1 || preNumber > MACOS_PRERELEASE_NUMBER_MAX) {
      throw new Error(`预发布序号 ${parsed.version} 超出 macOS CFBundleVersion 支持上限 (1..${MACOS_PRERELEASE_NUMBER_MAX})`);
    }
    code = MACOS_STAGE_BASE[parsed.stage] + preNumber;
  }
  const build = patch * MACOS_PATCH_BLOCK + code;
  if (!Number.isSafeInteger(build)) {
    throw new Error(`发布版本 ${parsed.version} 超出 macOS CFBundleVersion 数值上限`);
  }
  return {
    bundleShortVersion: `${major}.${minor}.${patch}`,
    bundleVersion: `${major}.${minor}.${build}`,
  };
}

function macosVersionPlistXml({ bundleShortVersion, bundleVersion }) {
  // 两个值都由上面的分类器派生（纯数字与点），不含任何自由文本。
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
\t<key>CFBundleShortVersionString</key>
\t<string>${bundleShortVersion}</string>
\t<key>CFBundleVersion</key>
\t<string>${bundleVersion}</string>
</dict>
</plist>
`;
}

/**
 * 在 outDir 生成 macOS 版本覆盖产物：`Info.macos-version.plist`（经
 * bundle.macOS.infoPlist 合并进最终 Info.plist，tauri-bundler 最后应用、
 * 覆盖生成的默认值）与 `tauri.macos-version.config.json`（作为额外
 * `--config` 传入，携带 bundleVersion 与 plist 绝对路径）。返回两个文件的
 * 绝对路径。outDir 必须已存在。
 */
export async function writeMacosVersionConfig(outDir, versions) {
  const dir = resolve(outDir);
  const plistPath = join(dir, "Info.macos-version.plist");
  const configPath = join(dir, "tauri.macos-version.config.json");
  await writeFile(plistPath, macosVersionPlistXml(versions));
  const config = {
    bundle: {
      macOS: {
        bundleVersion: versions.bundleVersion,
        infoPlist: plistPath,
      },
    },
  };
  await writeFile(configPath, `${JSON.stringify(config, null, 2)}\n`);
  return { plistPath, configPath };
}

function parseArgs(args) {
  const options = { wixVersionOnly: false };
  for (let index = 0; index < args.length; index += 1) {
    const flag = args[index];
    if (flag === "--wix-version-only") {
      options.wixVersionOnly = true;
      continue;
    }
    const value = args[index + 1];
    if (value === undefined) throw new Error(`缺少参数值: ${flag}`);
    if (flag === "--tag") options.tag = value;
    else if (flag === "--package-version") options.packageVersion = value;
    else if (flag === "--output") options.output = value;
    else if (flag === "--macos-config-dir") options.macosConfigDir = value;
    else throw new Error(`未知参数: ${flag}`);
    index += 1;
  }
  if (!options.packageVersion) throw new Error("必须提供 --package-version");
  const hasMacosConfigDir = options.macosConfigDir !== undefined;
  const hasTag = options.tag !== undefined;
  const hasOutput = options.output !== undefined;
  if (options.wixVersionOnly && hasMacosConfigDir) {
    throw new Error("--wix-version-only 与 --macos-config-dir 不能同时使用");
  }
  if (options.wixVersionOnly && (hasTag || hasOutput)) {
    throw new Error("--wix-version-only 不能与 --tag 或 --output 同时使用");
  }
  if (hasMacosConfigDir && (hasTag || hasOutput)) {
    throw new Error("--macos-config-dir 不能与 --tag 或 --output 同时使用");
  }
  if (!options.wixVersionOnly && !options.macosConfigDir && !options.tag) throw new Error("必须提供 --tag");
  return options;
}

export async function runReleaseChannelsCli(args) {
  const options = parseArgs(args);
  const pkg = parseReleaseVersion(options.packageVersion);
  if (options.macosConfigDir) {
    const macosVersions = macosVersionsForRelease(pkg.version);
    const written = await writeMacosVersionConfig(options.macosConfigDir, macosVersions);
    return { ...pkg, ...macosVersions, ...written };
  }
  const wixVersion = wixVersionForRelease(pkg.version);
  if (options.wixVersionOnly) {
    return { ...pkg, wixVersion };
  }
  const tag = parseReleaseTag(options.tag);
  if (tag.version !== pkg.version) {
    throw new Error(`tag 版本 ${tag.version} 与 package 版本 ${pkg.version} 不一致`);
  }
  const lines = [
    `stage=${tag.stage}`,
    `channel=${tag.channel}`,
    `prerelease=${tag.prerelease}`,
    `wix_version=${wixVersion ?? ""}`,
  ];
  if (options.output) {
    await appendFile(options.output, `${lines.join("\n")}\n`);
    return tag;
  }
  return tag;
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const wantsOutput = process.argv.includes("--output");
  const wixOnly = process.argv.includes("--wix-version-only");
  const macosConfig = process.argv.includes("--macos-config-dir");
  runReleaseChannelsCli(process.argv.slice(2)).then((result) => {
    if (wixOnly) {
      if (result.wixVersion) process.stdout.write(`${result.wixVersion}\n`);
    } else if (macosConfig) {
      process.stdout.write(`${result.configPath}\n`);
    } else if (!wantsOutput) {
      process.stdout.write(`${JSON.stringify(result)}\n`);
    }
  }).catch((error) => {
    console.error(error instanceof Error ? error.message : error);
    process.exitCode = 1;
  });
}
