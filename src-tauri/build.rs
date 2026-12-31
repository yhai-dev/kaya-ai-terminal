// build.rs — 编译期把 git commit hash + 构建时间嵌入 env,
// 让运行时 `get_app_info` 命令读到真实构建信息。
//
// 三件事:
// (1) tauri_build::build()/try_build() —— Tauri 2 必跑,生成 context + schema
// (2) 嵌入 GIT_COMMIT / BUILD_TIME env —— About 面板要显示
// (3) Windows:把 comctl32 v6 manifest 链进**所有**产物(含 test 二进制)
//
// 失败兜底:git 任何一步失败都返回 "unknown" 字符串,
// 不让 build.rs panic 阻断 cargo build。从 tarball 安装或 git
// 不可用的场景下照样能编过、装上、跑起来 —— About 面板会显示
// "Git commit: unknown" 而非崩。
//
// rerun-if-changed 触发重编的条件:build.rs 自身改了,或 .git/HEAD
// 指针换了(切分支、git pull)。不会因为源码编辑触发 —— 防止每次
// `cargo build` 都重新跑 git 命令拖慢增量编译。

use std::process::Command;

fn git_short_sha() -> String {
    let output = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output();
    match output {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                "unknown".to_string()
            } else {
                s
            }
        }
        _ => "unknown".to_string(),
    }
}

fn build_time_utc() -> String {
    // 形如 "2026-06-28 14:32:01 UTC"。
    // Windows 移植 Phase 0(2026-08-24):原先调外部 `date -u` 命令,
    // Windows 无此命令;改为纯 Rust(SystemTime + 手写 civil-from-days),
    // 不加新 build-dependency —— build script 编译链路越简单越好。
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // civil-from-days(Howard Hinnant 算法):UNIX epoch 天数 → 公历
    // 年/月/日。以 1970-01-01 为 day 0,先平移到 0000-03-01 起的
    // 400 年 era 循环(146097 天),再在 era 内定位年/月/日。
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64; // day of era, [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // year of era, [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year (3 月起算), [0, 365]
    let mp = (5 * doy + 2) / 153; // 3 月起算的月份, [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // 公历月, [1, 12]
    let y = if m <= 2 { y + 1 } else { y }; // 1/2 月属于下一公历年
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC")
}

/// Windows 目标的 app manifest —— 与 tauri-build 默认的
/// `windows-app-manifest.xml` 内容逐字节一致(仅声明 comctl32 v6 依赖,
/// TaskDialogIndirect 等 v6-only 导出由它激活)。main() 里 Windows 分支
/// 跳过了 tauri-build 的默认嵌入、改由 embed_windows_app_manifest()
/// 统一链接,两边内容必须保持同步。
// build.rs 跑在 host 上,Windows 分支按 CARGO_CFG_TARGET_OS 运行时判断,
// 无法 #[cfg] 掉这两个 item —— macOS host 上它们 unused,allow 掉。
#[allow(dead_code)]
const WINDOWS_APP_MANIFEST: &str = r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
</assembly>
"#;

/// 把 WINDOWS_APP_MANIFEST 编译成 .res 并以 `cargo:rustc-link-arg`
/// 链进本 crate 的所有可链接产物(仅 Windows 目标调用;机制与动机见
/// main() 顶部注释)。RC 里用文件引用而非内联 XML:manifest 写到
/// OUT_DIR,路径里的反斜杠统一转正斜杠,避开 RC 字符串转义问题。
#[allow(dead_code)] // 见 WINDOWS_APP_MANIFEST 上的说明
fn embed_windows_app_manifest() {
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR not set by cargo");
    let out = std::path::Path::new(&out_dir);
    let manifest_path = out.join("kaya-app.manifest");
    std::fs::write(&manifest_path, WINDOWS_APP_MANIFEST).expect("write kaya-app.manifest");
    let rc_path = out.join("kaya-manifest.rc");
    let manifest_ref = manifest_path.display().to_string().replace('\\', "/");
    std::fs::write(&rc_path, format!("1 24 \"{manifest_ref}\"\n")).expect("write kaya-manifest.rc");
    // 1 = CREATEPROCESS_MANIFEST_RESOURCE_ID,24 = RT_MANIFEST。
    // compile_for_everything 打印 `cargo:rustc-link-arg=<res>`(msvc 下
    // out_file 是 rc.exe 编出的 .res 绝对路径,link.exe 直接吃)。
    // manifest_required():找不到 rc.exe / 编译失败时直接 fail build ——
    // manifest 缺失正是本次要修的 CI 故障,静默跳过等于把故障放回去。
    embed_resource::compile_for_everything(&rc_path, embed_resource::NONE)
        .manifest_required()
        .expect("compile comctl32 v6 manifest resource for windows targets");
}

fn emit_helper_manifest_env(manifest_path: &str, sha_env: &str, ver_env: &str) {
    println!("cargo:rerun-if-changed={manifest_path}");
    if let Ok(bytes) = std::fs::read(manifest_path) {
        if let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if let (Some(hash), Some(version)) =
                (manifest["sha256"].as_str(), manifest["version"].as_str())
            {
                if hash.len() == 64
                    && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                {
                    println!("cargo:rustc-env={sha_env}={hash}");
                    println!("cargo:rustc-env={ver_env}={version}");
                }
            }
        }
    }
}

fn main() {
    // 发布前生成；直接 cargo dev 缺少 artifact 时对应外部 helper 入口保持不可用。
    emit_helper_manifest_env(
        "resources/agent-observation/manifest.json",
        "KAYA_OBSERVER_SHA256",
        "KAYA_OBSERVER_VERSION",
    );
    emit_helper_manifest_env(
        "resources/pty-host/manifest.json",
        "KAYA_PTY_HOST_SHA256",
        "KAYA_PTY_HOST_VERSION",
    );
    // Tauri 2 required: generates context + schema for the bundle.
    //
    // Windows 目标(2026-08-25 CI 修复,0xc0000139):
    // tauri-build 默认把 comctl32 v6 manifest 经 tauri-winres →
    // embed-resource 编进 .res,再打印 `cargo:rustc-link-arg-bins=<res>`
    // —— **只作用于 bin target**。`cargo test` 的 lib test 二进制
    // (kaya_lib-*.exe)吃不到 bins 指令(cargo 源码:
    // `LinkArgTarget::Test => target.is_test()` 仅匹配 tests/ 目录
    // target,lib 的 --test 编译单元 kind 仍是 Lib),结果测试二进制无
    // manifest → 进程加载时 comctl32 绑到 System32 的 v5.82(无
    // TaskDialogIndirect 导出,muda 的对话框要用)→
    // STATUS_ENTRYPOINT_NOT_FOUND(0xc0000139),整个 test binary
    // 进程都起不来。
    //
    // 修法:让 tauri-build 跳过 manifest(WindowsAttributes::
    // new_without_app_manifest,icon/version 资源仍由它嵌给 bins),
    // 我们自己用 embed-resource 编译**同一份** manifest,改打印
    // `cargo:rustc-link-arg=<res>`(LinkArgTarget::All)—— bin / cdylib /
    // lib test / integration test 每个产物恰好一份 manifest,既不漏
    // test 二进制,也不会在 app exe 里链两份 manifest 造成资源冲突。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let attrs = tauri_build::Attributes::new()
            .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest());
        tauri_build::try_build(attrs).expect("tauri_build::try_build failed");
        embed_windows_app_manifest();
    } else {
        tauri_build::build();
    }
    println!("cargo:rerun-if-changed=build.rs");
    // 切分支 / git pull 时重编;源码改不动 git HEAD 指针,不重编。
    // 路径相对 Cargo.toml 所在目录(src-tauri/)—— .. = repo 根。
    // 如果重构把 src-tauri/ 挪更深,要相应调整;cargo 对不存在的文件
    // 路径是 silent ignore(只是失去 rerun 信号,不阻断 build)。
    println!("cargo:rerun-if-changed=../.git/HEAD");
    println!("cargo:rustc-env=GIT_COMMIT={}", git_short_sha());
    println!("cargo:rustc-env=BUILD_TIME={}", build_time_utc());
}
