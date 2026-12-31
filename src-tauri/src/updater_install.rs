// 一键更新(2026-10-01):tauri-plugin-updater 下载 + 原地替换 .app,不经 dmg 挂载。
//
// 设计边界:
// - 「检查」仍走 update_check.rs 的官网清单(region 分发 / 隐私口径不变);
//   本模块只在用户显式点「下载并安装」后接管:插件验签(minisign,pubkey 在
//   tauri.*.conf.json)→ 下载 universal .app.tar.gz → 原地替换 .app。
// - 只用插件 Rust API,不加 npm 包 / capabilities 权限 —— 前端经这里的自有
//   命令调用,capabilities 仍锁 5 条 tripwire。
// - 更新产物形态 = 发布管线 stage 出的 kaya-<ver>-macos-universal
//   .app.tar.gz(tar 解压替换,天然无 hdiutil);latest.json 由 Deploy 侧
//   发布管线对**签名公证后**重打包的 tarball 做 minisign 签名生成,
//   darwin-aarch64 / darwin-x86_64 同指 universal 包(2026-10-04 前曾由
//   release CI 对未签名 tarball 签名 —— 通道已关闭,见下条)。
// - 更新源(2026-10-04 起只走官网):conf 的 endpoints 只有官网 latest.json
//   (cn → www.yunhouai.com,intl → yhai.dev 的 `/downloads/kaya/`)——
//   **刻意不留 GitHub Releases 兜底**:Release 上的 .app.tar.gz 是未签名产物
//   (签名/公证在 publish-kaya.sh 下载后本地做,asset 本身永不更新),装它
//   等于给用户装未签名包。官网源由官方签名发布流水线发布:
//   签名公证后的 .app 重新打包 + minisign 签名 + 生成 latest.json 上 VPS。
//   官网 latest.json 缺席(发布管线未跑)时 check 报错,前端回落「前往下载」
//   浏览器路径 —— 失败也要 fail 在签名包之外,绝不装未签名包。
// - 插件默认 HTTP client 会读进程代理环境变量;经 configure_client 接入
//   kaya 的应用代理(disabled 显式 Direct,enabled 注入 bypass/Basic auth)。
//   运行态不可用时 fail closed,绝不在代理失效时绕过用户设置直连。
// - 已知上游风险(tauri-plugin-updater 2.12.0,仓库内无法修):macOS 替换
//   非原子 —— 插件先把旧 app rename 进 TempDir 备份再 move 新版本,第二步
//   失败时备份随 TempDir 自动清理,已安装 app 丢失(极罕见,同卷 rename
//   基本不会失败;回落路径 = 浏览器重装)。**提权(AppleScript)分支更脆:
//   备份 rename 因 PermissionDenied 失败才进该分支,它直接 rm -rf 旧 app
//   再 mv,没有任何备份**;且该分支不对路径做单引号转义(攻击面要求用户
//   把 app 装到带引号的路径,实际不可利用)。

use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tauri_plugin_updater::UpdaterExt;

use crate::update_channels::{compare_versions, parse_version, updater_url, UpdateChannel};

/// 下载进度事件名(前端 src/lib/updaterInstall.ts 对齐)。
pub const UPDATE_DOWNLOAD_PROGRESS_EVENT: &str = "update:download-progress";

/// 进度事件节流间隔:chunk 回调每 ~16-64KB 一次,全量转发会把 IPC 打满
/// (~60MB 包 ≈ 上千事件);150ms 一帧足够 UI 进度条流畅。
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(150);

/// 安装结果 —— wire snake_case;tagged enum(`{"status":"installed","version":…}`
/// / `{"status":"no_update"}` / `{"status":"update_changed","latest_version":…}`),
/// 前端按 status 判别。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum InstallUpdateResult {
    /// 下载 + 替换完成,重启后生效。
    Installed { version: String },
    /// 更新源(latest.json)有清单但无本平台的自动安装包条目(如发布
    /// 清单尚未上传完成)—— 前端回落「前往下载」浏览器路径。
    /// 注:Windows 前端不暴露入口(isMacPlatform 门禁);若被直接调用,
    /// 清单缺 windows-x86_64 条目时插件实际在 check 阶段就返回
    /// Err(TargetsNotFound),不会走本变体(2026-10-01 review A-#1)。
    NoUpdate,
    /// 安装前复检发现通道最新候选已不同于检查弹窗展示的版本 —— 绝不静默
    /// 下载/安装未确认的新候选,交回前端清除安装态并重新检查。
    UpdateChanged { latest_version: String },
}

/// 下载进度事件 payload —— wire snake_case。total 为 None 表示服务端
/// 未给 Content-Length,前端退化为只显示已下载量。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct UpdateDownloadProgress {
    pub downloaded: u64,
    pub total: Option<u64>,
}

/// 距上次 emit 超过节流间隔才放行。纯函数便于单测(时序三反模式 §1:
/// 不断言绝对调用次数,只断言节流判定本身)。
fn should_emit_progress(last_emit: Instant, now: Instant) -> bool {
    now.duration_since(last_emit) >= PROGRESS_EMIT_INTERVAL
}

/// 解析当前应用代理并转换成 updater 用的 reqwest 0.13 proxy。
///
/// - disabled → 空列表，调用方据此显式 `.no_proxy()`(Direct)。
/// - enabled → 当前 proxy 列表（回环/用户 bypass + 各端点 Basic auth），语义与
///   `kaya_core::net::proxy_reqwest` 的 0.13 适配器逐字一致。
/// - 运行态不可用(Loading/Unavailable)→ 固定用户文案 fail closed。
///   绝不回显原始错误:它可能带本机配置路径 / keychain 文案;密码也
///   只存在于 `Proxy` 内部,不进入任何字符串。
fn resolve_updater_proxy() -> Result<Vec<reqwest_13::Proxy>, String> {
    let resolved = kaya_core::net::proxy::current_resolved_for_scope(
        kaya_core::net::proxy::ProxyScope::Updates,
    )
    .map_err(|_| kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())?;
    kaya_core::net::proxy_reqwest::reqwest13_proxies(&resolved)
        .map_err(|_| kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())
}

/// 插件 `configure_client` 钩子的唯一入口:恒先清掉 reqwest 的
/// 环境/系统 proxy,再按当前应用配置选择 direct 或显式 proxy。
fn apply_updater_proxy(
    builder: reqwest_13::ClientBuilder,
    proxies: Vec<reqwest_13::Proxy>,
) -> reqwest_13::ClientBuilder {
    // 只加连接阶段超时:代理接受 TCP 但不应答 CONNECT / TLS 握手时
    // 尽快失败,避免 UI 永久挂起。**不设总 timeout** —— 它会中断合法的
    // 大安装包下载。
    let builder = builder.connect_timeout(Duration::from_secs(10));
    kaya_core::net::proxy_reqwest::apply_reqwest13_proxies(builder, proxies)
}

/// 插件分别在check与download前调用此钩子,不能捕获check之前的快照。
/// 插件钩子不能返回Result;Unavailable用非法固定HeaderValue使builder
/// 在build时失败(零网络),外层返回统一代理错误。绝不使用旧proxy兜底。
fn apply_current_updater_proxy(builder: reqwest_13::ClientBuilder) -> reqwest_13::ClientBuilder {
    match resolve_updater_proxy() {
        Ok(proxy) => apply_updater_proxy(builder, proxy),
        Err(_) => builder.user_agent("\n"),
    }
}

fn updater_error(stage: &str, error: &impl std::fmt::Display) -> String {
    if kaya_core::net::proxy::current_resolved_for_scope(kaya_core::net::proxy::ProxyScope::Updates)
        .is_err()
    {
        kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.into()
    } else {
        format!("{stage}: {error}")
    }
}

/// 安装前候选校验(纯函数):
/// - 规范化 `actual_version` 等于 `expected_version` 时返回 `Ok(None)`(放行下载);
/// - 不等时返回 `Ok(Some(actual_normalized))`(通道已推进,返回 `update_changed`);
/// - 任一版本不合法或阶段不被 `channel` 允许时返回 `Err`(fail-closed,零下载)。
fn validate_update_candidate(
    channel: UpdateChannel,
    expected_version: &str,
    actual_version: &str,
) -> Result<Option<String>, String> {
    let expected = parse_version(expected_version)?;
    if !channel.allows(expected.stage) {
        return Err(format!(
            "expected update stage {} is not allowed for channel {}",
            expected.stage.as_str(),
            channel.as_str()
        ));
    }
    let actual = parse_version(actual_version)?;
    if !channel.allows(actual.stage) {
        return Err(format!(
            "update stage {} is not allowed for channel {}",
            actual.stage.as_str(),
            channel.as_str()
        ));
    }
    if actual.version == expected.version {
        Ok(None)
    } else {
        Ok(Some(actual.version.to_string()))
    }
}

/// 安装前预检(纯函数):发起任何网络调用前校验当前版本与期望版本闭集、
/// 通道准入及严格升级关系(禁止降级或同版本重装在网络层之后才报错,
/// 也不得对非法 expected 返回 UpdateChanged)。返回规范化后的期望版本。
fn validate_install_request(
    current: &str,
    channel: UpdateChannel,
    expected_version: &str,
) -> Result<String, String> {
    let parsed_current = parse_version(current)?;
    let parsed_expected = parse_version(expected_version)?;
    if !channel.allows(parsed_expected.stage) {
        return Err(format!(
            "expected update stage {} is not allowed for channel {}",
            parsed_expected.stage.as_str(),
            channel.as_str()
        ));
    }
    if parsed_expected.version <= parsed_current.version {
        return Err("update candidate must be newer than current version".to_string());
    }
    Ok(parsed_expected.version.to_string())
}

/// 驱动已配置单端点的 `Updater`:check → 候选阶段/期望版本/严格升级复核 → 验签下载替换。
async fn run_updater_install<R: Runtime>(
    app: AppHandle<R>,
    updater: tauri_plugin_updater::Updater,
    current: &str,
    channel: UpdateChannel,
    expected_version: &str,
    normalized_expected: String,
) -> Result<InstallUpdateResult, String> {
    let update = updater
        .check()
        .await
        .map_err(|e| updater_error("check", &e))?;
    let Some(update) = update else {
        return Ok(InstallUpdateResult::NoUpdate);
    };
    if let Some(latest_version) =
        validate_update_candidate(channel, expected_version, &update.version)?
    {
        if compare_versions(current, &latest_version)? != std::cmp::Ordering::Less {
            return Ok(InstallUpdateResult::NoUpdate);
        }
        return Ok(InstallUpdateResult::UpdateChanged { latest_version });
    }
    if compare_versions(current, &update.version)? != std::cmp::Ordering::Less {
        return Err("update candidate must be newer than current version".to_string());
    }
    // tauri-plugin-updater 校验 endpoints 的 HTTPS，但不会校验 latest.json 中
    // platforms[target].url 的 scheme；下载前显式拒绝非 HTTPS，避免明文拉包。
    if update.download_url.scheme() != "https" {
        eprintln!(
            "[updater_install] reject non-https update download_url: {:?}",
            update.download_url.as_str()
        );
        return Err("update download_url must use https scheme".to_string());
    }
    let downloaded = Arc::new(AtomicU64::new(0));
    // 初始值回拨一个节流间隔,保证首个 chunk 立即发一帧(进度条从 0 起步)。
    let last_emit = Arc::new(Mutex::new(Instant::now() - PROGRESS_EMIT_INTERVAL));
    let app_for_cb = app.clone();
    update
        .download_and_install(
            move |chunk_len, content_len| {
                let n =
                    downloaded.fetch_add(chunk_len as u64, Ordering::Relaxed) + chunk_len as u64;
                let mut last = last_emit.lock().unwrap();
                let now = Instant::now();
                if should_emit_progress(*last, now) {
                    *last = now;
                    let _ = app_for_cb.emit(
                        UPDATE_DOWNLOAD_PROGRESS_EVENT,
                        UpdateDownloadProgress {
                            downloaded: n,
                            total: content_len,
                        },
                    );
                }
            },
            // 下载完成回调:终态由命令返回值承载(installed/version),
            // 不补发 100% 帧 —— 安装(解压替换)也在这之后才执行。
            || {},
        )
        .await
        .map_err(|e| updater_error("download/install", &e))?;
    Ok(InstallUpdateResult::Installed {
        version: normalized_expected,
    })
}

/// 「下载并安装」主命令:check → 候选阶段与期望版本复核 → 验签 → 下载(节流进度事件)
/// → 原地替换 .app。成功后新版本在下次启动生效(restart_app 显式重启)。
#[tauri::command]
pub async fn install_app_update<R: Runtime>(
    app: AppHandle<R>,
    channel: UpdateChannel,
    expected_version: String,
) -> Result<InstallUpdateResult, String> {
    let current = app.package_info().version.to_string();
    let normalized_expected = validate_install_request(&current, channel, &expected_version)?;
    // 代理统一策略:插件默认 client 会读 HTTP(S)_PROXY 环境变量,与
    // kaya 自建 client 的代理口径冲突。这里在构建 updater **之前**解析
    // 当前应用代理:disabled 时钩子内显式 `.no_proxy()`;enabled 时用
    // 同一个 adapter 生成的 proxy(含 bypass / Basic auth)。代理运行态
    // 不可用时在 check 之前就 fail closed,不会静默报告「无更新」。
    resolve_updater_proxy()?;
    let region = app.state::<crate::auth_tauri::AuthState>().region();
    // 只配置当前通道对应的唯一官网 endpoint,绝不把 Stable 塞作预发布回退。
    let endpoint = url::Url::parse(&updater_url(region, channel))
        .map_err(|_| "updater endpoint invalid".to_string())?;
    let updater = app
        .updater_builder()
        .endpoints(vec![endpoint])
        .map_err(|e| format!("updater endpoint: {e}"))?
        .configure_client(apply_current_updater_proxy)
        .build()
        .map_err(|e| format!("updater init: {e}"))?;
    run_updater_install(
        app,
        updater,
        &current,
        channel,
        &expected_version,
        normalized_expected,
    )
    .await
}

/// 重启进新版本。
///
/// 前端必须先 `drainBeforeClose()`(合并 per-tab HISTFILE + flush persist)再调。
///
/// **macOS(2026-10-30 修复「更新后应用起来了却不弹到前台」)**:
/// Tauri 的 `app.restart()` 在 macOS 上是**直接 spawn 二进制**
/// (`<bundle>/Contents/MacOS/<exe>`),**不经 LaunchServices** ⇒ 新进程
/// 不会向 WindowServer 请求激活 ⇒ 应用起来了却留在后台(用户看不到,
/// 只在 Dock 里看到图标)。
///
/// 本实现改为:先安排一个**脱离父进程**的 helper —— 等本进程退出后用
/// `/usr/bin/open -a <bundle>` 重新拉起(LaunchServices 负责激活 ⇒ 正常
/// 弹到前台)—— 再让本进程退出。
///
/// ⚠ **必须等本进程退出后再 `open`**:本进程还活着时 `open -a` 只会
/// **激活旧实例**(LaunchServices 不会起第二个实例)⇒ 旧实例随即退出 ⇒
/// 什么都没发生。helper 轮询本 pid 消失后才拉起 ⇒ 新实例是干净的
/// 第一个实例(single-instance 插件也不会撞)。
///
/// ⚠ 本实现用 `app.exit(0)`(而非 `app.restart()`)退进程:`app.restart()`
/// 会**顺手 spawn 一次**直连二进制 ⇒ 与 helper 的 LaunchServices 拉起
/// 撞成两个实例。`app.exit(0)` 带 `code = Some(0)` ⇒ 退出钩子
/// (round-119 的合并拦截)按「程序化退出」放行,不重复合并(前端已经
/// drain 过了)。
///
/// dev 构建(不在 `.app` bundle 里)⇒ 推导不出 bundle 路径 ⇒ 回落
/// `app.restart()`(dev 场景前台与否无感)。
#[tauri::command]
pub fn restart_app<R: Runtime>(app: AppHandle<R>) {
    #[cfg(target_os = "macos")]
    {
        if schedule_launch_services_relaunch() {
            // 本进程退出后由 LaunchServices 拉起新实例(并激活到前台)。
            app.exit(0);
            return;
        }
    }
    app.restart();
}

/// macOS:从当前可执行文件推导 `.app` bundle 路径。
#[cfg(target_os = "macos")]
fn macos_bundle_path() -> Option<std::path::PathBuf> {
    bundle_path_from_exe(&std::env::current_exe().ok()?)
}

/// 从可执行文件路径推导 `.app` bundle 路径(**纯函数**,可测)。
///
/// 形态 = `<bundle>/Contents/MacOS/<exe>`;任一层对不上(例如 dev 构建
/// 直接跑 `target/debug/kaya`)⇒ `None`(回落 `app.restart()`)。
#[cfg(any(target_os = "macos", test))]
fn bundle_path_from_exe(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let macos_dir = exe.parent()?;
    let contents_dir = macos_dir.parent()?;
    let bundle = contents_dir.parent()?;
    if macos_dir.file_name()? != "MacOS" || contents_dir.file_name()? != "Contents" {
        return None;
    }
    if bundle.extension()? != "app" {
        return None;
    }
    Some(bundle.to_path_buf())
}

/// macOS:安排「本进程退出后由 LaunchServices 重新拉起」。
///
/// 返回 `true` = 已安排(调用方应走 `app.exit(0)` 让本进程退出);
/// `false` = 无法安排(调用方回落 `app.restart()`)。
///
/// helper 是**独立进程**(`/bin/sh -c ...`):本进程退出后它被 init 收养
/// 并继续跑 ⇒ 能在本进程死亡后完成拉起(线程做不到 —— 线程随进程一起
/// 消失)。脚本有**上限**(约 30s):本进程若没退出,helper 放弃拉起,
/// 不留一个永远空转的进程。
#[cfg(target_os = "macos")]
fn schedule_launch_services_relaunch() -> bool {
    let Some(bundle) = macos_bundle_path() else {
        return false;
    };
    let Some(bundle_str) = bundle.to_str() else {
        return false;
    };
    let script = relaunch_script(std::process::id(), bundle_str);
    std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&script)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
}

/// 生成「等本进程退出后用 LaunchServices 重新拉起」的 helper 脚本
/// (**纯函数**,可测 —— Windows leg 也能覆盖这段逻辑)。
///
/// 形态:
/// ```text
/// i=0; while kill -0 <pid> 2>/dev/null && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; exec /usr/bin/open -a '<bundle>'
/// ```
///
/// - **`kill -0`**:只探测存活,不发信号(等的是本进程**被回收**,不是
///   仅退出 —— 单实例插件的 socket 随进程退出释放,晚一步起会撞上)。
/// - **单引号转义**:bundle 路径里的 `'` 转成 `'\''`(POSIX 唯一安全
///   写法)。单引号内 `$` / `` ` `` / `"` / `\` 都是字面量 ⇒ 不必再转义。
/// - **有界**:最多 600 次 × 0.05s ≈ 30s;本进程一直没退出的话 helper
///   放弃拉起(不留一个永远空转的进程)。
#[cfg(any(target_os = "macos", test))]
fn relaunch_script(pid: u32, bundle: &str) -> String {
    let quoted = shell_single_quote(bundle);
    format!(
        "i=0; while kill -0 {pid} 2>/dev/null && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; \
         if kill -0 {pid} 2>/dev/null; then exit 0; fi; exec /usr/bin/open -a {quoted}"
    )
}

/// 把任意字符串安全地嵌进 shell **单引号**里(POSIX 唯一安全写法)。
///
/// `'` → `'\''`(关闭单引号 → 转义的引号 → 重开单引号);单引号内 `$` /
/// `` ` `` / `"` / `\` 都是字面量 ⇒ 不必再转义。
///
/// 抽成独立纯函数是为了能**用真的 shell 往返验证**(见测试)—— 只断言
/// 「字符串长得像转义过」并不能证明 shell 解析出来的结果正确。
#[cfg(any(target_os = "macos", test))]
fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// wire format tripwire:tagged enum snake_case,前端按 status 判别。
    #[test]
    fn install_update_result_serializes_tagged_snake_case() {
        let installed = serde_json::to_string(&InstallUpdateResult::Installed {
            version: "2.5.1".into(),
        })
        .expect("serialize");
        assert_eq!(installed, r#"{"status":"installed","version":"2.5.1"}"#);

        let no_update = serde_json::to_string(&InstallUpdateResult::NoUpdate).expect("serialize");
        assert_eq!(no_update, r#"{"status":"no_update"}"#);
        assert!(
            !no_update.contains("noUpdate"),
            "camelCase leak: {no_update}"
        );

        let changed = serde_json::to_string(&InstallUpdateResult::UpdateChanged {
            latest_version: "3.4.0-rc.2".into(),
        })
        .expect("serialize");
        assert_eq!(
            changed,
            r#"{"status":"update_changed","latest_version":"3.4.0-rc.2"}"#
        );
        assert!(
            !changed.contains("updateChanged") && !changed.contains("latestVersion"),
            "camelCase leak: {changed}"
        );
    }

    #[test]
    fn validate_update_candidate_enforces_channel_and_expected_version() {
        // 规范化后与期望版本一致 → 放行(None)
        assert_eq!(
            validate_update_candidate(UpdateChannel::Stable, "3.4.0", "v3.4.0"),
            Ok(None)
        );
        assert_eq!(
            validate_update_candidate(UpdateChannel::Beta, "3.4.0-rc.1", "3.4.0-rc.1"),
            Ok(None)
        );
        assert_eq!(
            validate_update_candidate(UpdateChannel::Alpha, "3.4.0-alpha.2", "v3.4.0-alpha.2"),
            Ok(None)
        );

        // Beta 通道在检查后推进到下一个 RC 或正式版 → 返回 UpdateChanged(Some(latest))
        assert_eq!(
            validate_update_candidate(UpdateChannel::Beta, "3.4.0-rc.1", "3.4.0-rc.2"),
            Ok(Some("3.4.0-rc.2".to_string()))
        );
        assert_eq!(
            validate_update_candidate(UpdateChannel::Beta, "3.4.0-rc.1", "v3.4.0"),
            Ok(Some("3.4.0".to_string()))
        );

        // Stable 伪装 RC / Beta 伪装 Alpha → Err
        assert!(validate_update_candidate(UpdateChannel::Stable, "3.4.0", "3.4.0-rc.1").is_err());
        assert!(
            validate_update_candidate(UpdateChannel::Beta, "3.4.0-beta.1", "3.4.0-alpha.2")
                .is_err()
        );
        assert!(
            validate_update_candidate(UpdateChannel::Stable, "3.4.0-rc.1", "3.4.0-rc.1").is_err()
        );

        // 非法 expected 或 actual → Err
        assert!(validate_update_candidate(UpdateChannel::Alpha, "3.4.0-alpha.0", "3.4.0").is_err());
        assert!(
            validate_update_candidate(UpdateChannel::Alpha, "3.4.0", "3.4.0-preview.1").is_err()
        );
        assert!(
            validate_update_candidate(UpdateChannel::Stable, "3.4.0", "3.4.0+build.1").is_err()
        );
    }

    /// 兼容锁:四份 tauri.*.conf.json 的静态 endpoint 必须与 Stable 通道动态 endpoint 逐字一致。
    #[test]
    fn stable_dynamic_updater_url_matches_tauri_confs() {
        use crate::auth_region::Region;
        for (name, region) in [
            ("tauri.conf.json", Region::Cn),
            ("tauri.dev.conf.json", Region::Cn),
            ("tauri.intl.conf.json", Region::Intl),
            ("tauri.intl.dev.conf.json", Region::Intl),
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
            let v: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display())),
            )
            .unwrap_or_else(|e| panic!("parse {name}: {e}"));
            let endpoints: Vec<&str> = v["plugins"]["updater"]["endpoints"]
                .as_array()
                .expect("endpoints array")
                .iter()
                .filter_map(|u| u.as_str())
                .collect();
            assert_eq!(
                endpoints,
                vec![updater_url(region, UpdateChannel::Stable).as_str()],
                "{name} must keep legacy Stable updater endpoint"
            );
        }
    }

    /// wire format tripwire:进度事件 snake_case + total 可空。
    #[test]
    fn download_progress_serializes_snake_case() {
        let p = UpdateDownloadProgress {
            downloaded: 1024,
            total: Some(4096),
        };
        let json = serde_json::to_string(&p).expect("serialize");
        assert!(json.contains("\"downloaded\":1024"), "got: {json}");
        assert!(json.contains("\"total\":4096"), "got: {json}");

        let p_none = UpdateDownloadProgress {
            downloaded: 1,
            total: None,
        };
        let json_none = serde_json::to_string(&p_none).expect("serialize");
        assert!(json_none.contains("\"total\":null"), "got: {json_none}");
    }

    /// 节流判定:间隔内不发、到点即发、恰好在边界发。
    #[test]
    fn progress_throttle_table() {
        let t0 = Instant::now();
        assert!(!should_emit_progress(t0, t0 + Duration::from_millis(149)));
        assert!(should_emit_progress(t0, t0 + PROGRESS_EMIT_INTERVAL));
        assert!(should_emit_progress(t0, t0 + Duration::from_secs(1)));
    }

    /// conf tripwire:四份 tauri.*.conf.json 都必须带 plugins.updater 且
    /// pubkey / endpoints 非空 —— 插件 init **缺**配置会让 app 启动即失败
    /// (pubkey 无 serde default;内容非法则推迟到首次 check() 才报错,
    /// lib.rs 注册点注释),漏配 dev/intl conf 是易踩的坑。
    /// 另断言四份 pubkey **逐字节同值**(2026-10-01 发版 review A-#4):
    /// cn/intl pubkey 漂移会静默导致其中一线验签全败,错误只在用户端暴露。
    #[test]
    fn all_tauri_confs_carry_updater_config() {
        let mut pubkeys: Vec<String> = Vec::new();
        for name in [
            "tauri.conf.json",
            "tauri.dev.conf.json",
            "tauri.intl.conf.json",
            "tauri.intl.dev.conf.json",
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
            let json = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            let v: serde_json::Value =
                serde_json::from_str(&json).unwrap_or_else(|e| panic!("parse {name}: {e}"));
            let updater = &v["plugins"]["updater"];
            let pubkey = updater["pubkey"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}: plugins.updater.pubkey missing"));
            assert!(!pubkey.trim().is_empty(), "{name}: empty updater pubkey");
            pubkeys.push(pubkey.to_string());
            let endpoints = updater["endpoints"]
                .as_array()
                .unwrap_or_else(|| panic!("{name}: plugins.updater.endpoints missing"));
            assert!(
                !endpoints.is_empty()
                    && endpoints
                        .iter()
                        .all(|u| u.as_str().is_some_and(|s| s.starts_with("https://"))),
                "{name}: updater endpoints must be non-empty https URLs, got {endpoints:?}"
            );
        }
        assert!(
            pubkeys.windows(2).all(|w| w[0] == w[1]),
            "four tauri confs must carry the SAME updater pubkey (cn/intl drift breaks one line's signature verification): {pubkeys:?}"
        );
    }

    /// 更新源 region tripwire(2026-10-04):endpoints **只许指官网** ——
    /// cn 两份 conf 必须是 yunhouai.com,intl 两份必须是 yhai.dev,任何
    /// conf 不得出现 github.com(Release 上的 .app.tar.gz 是未签名产物,
    /// GitHub 兜底 = 给用户装未签名包;此次修复正是从 GitHub 单源改成
    /// 官网单源,防后续编辑静默加回 GitHub 或穿线)。
    #[test]
    fn updater_endpoints_are_official_site_per_region() {
        for (name, expected_host) in [
            ("tauri.conf.json", "yunhouai.com"),
            ("tauri.dev.conf.json", "yunhouai.com"),
            ("tauri.intl.conf.json", "yhai.dev"),
            ("tauri.intl.dev.conf.json", "yhai.dev"),
        ] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
            let v: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display())),
            )
            .unwrap_or_else(|e| panic!("parse {name}: {e}"));
            let endpoints = v["plugins"]["updater"]["endpoints"]
                .as_array()
                .unwrap_or_else(|| panic!("{name}: plugins.updater.endpoints missing"));
            for u in endpoints {
                let u = u.as_str().unwrap_or_default();
                assert!(
                    u.contains(expected_host),
                    "{name}: endpoint {u} must hit official host {expected_host}"
                );
                assert!(
                    !u.contains("yunhou.ai"),
                    "{name}: endpoint {u} must NOT point to legacy yunhou.ai"
                );
                assert!(
                    !u.contains("github.com"),
                    "{name}: endpoint {u} must NOT fall back to GitHub (unsigned tarball)"
                );
            }
        }
    }

    /// macOS 重启的 bundle 路径推导(2026-10-30 修复「更新后应用起来了
    /// 却不弹到前台」的前置)。
    ///
    /// 只有 `<bundle>.app/Contents/MacOS/<exe>` 这一形态能推出 bundle ——
    /// 推不出来(dev 构建直接跑 `target/debug/kaya`)⇒ 回落
    /// `app.restart()`,不安排 LaunchServices 重启。
    #[test]
    fn bundle_path_is_derived_only_from_a_real_app_bundle() {
        let bundle = bundle_path_from_exe(std::path::Path::new(
            "/Applications/kaya.app/Contents/MacOS/kaya",
        ))
        .expect("标准 .app 形态必须能推出 bundle");
        assert_eq!(bundle, std::path::Path::new("/Applications/kaya.app"));

        // dev 构建(不在 bundle 里)⇒ 推不出 ⇒ 回落。
        assert!(
            bundle_path_from_exe(std::path::Path::new("/repo/target/debug/kaya")).is_none(),
            "dev 构建不得被当成 .app bundle"
        );
        // 层级不对(缺 Contents / MacOS)⇒ 推不出。
        assert!(
            bundle_path_from_exe(std::path::Path::new("/Applications/kaya.app/kaya")).is_none()
        );
        assert!(
            bundle_path_from_exe(std::path::Path::new("/Applications/kaya.app/Contents/kaya"))
                .is_none()
        );
        // 目录名不是 .app ⇒ 推不出。
        assert!(bundle_path_from_exe(std::path::Path::new(
            "/Applications/kaya.dir/Contents/MacOS/kaya"
        ))
        .is_none());
    }

    /// 重启 helper 脚本的形状(**纯函数**;Windows leg 也跑这段断言 ——
    /// 脚本本身只在 macOS 上执行,但**生成**逻辑不该只在一个平台上被
    /// 验证)。
    #[test]
    fn relaunch_script_waits_for_the_pid_and_is_bounded() {
        let script = relaunch_script(4242, "/Applications/kaya.app");
        // 等本进程退出(`kill -0` 只探活)+ 有界(600 × 0.05s ≈ 30s)。
        assert!(
            script.contains("kill -0 4242"),
            "脚本必须先等本进程消失:{script}"
        );
        assert!(
            script.contains("[ $i -lt 600 ]"),
            "等待循环必须有上限(不得永远空转):{script}"
        );
        // 最后用 LaunchServices 拉起(不经 LaunchServices 就没有前台激活)。
        assert!(
            script.contains("exec /usr/bin/open -a '/Applications/kaya.app'"),
            "必须经 /usr/bin/open(LaunchServices)拉起:{script}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn relaunch_script_only_opens_after_parent_exits() {
        for (pid, should_open) in [(std::process::id(), false), (u32::MAX, true)] {
            let script = relaunch_script(pid, "/Applications/kaya.app")
                .replace("sleep 0.05", ":")
                .replace("exec /usr/bin/open -a", "printf 'OPEN %s' ");
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap();
            assert_eq!(output.stdout.starts_with(b"OPEN"), should_open);
        }
    }

    /// bundle 路径里的单引号必须被 POSIX 正确转义(否则脚本会被引号截断,
    /// 拉起的是错误的路径 —— 甚至执行了意外内容)。
    #[test]
    fn relaunch_script_escapes_single_quotes_in_the_bundle_path() {
        let script = relaunch_script(7, "/Applications/kaya's app.app");
        assert!(
            script.contains("open -a '/Applications/kaya'\\''s app.app'"),
            "单引号必须转义成 '\\'':{script}"
        );
    }

    /// 转义后的字符串必须**经真 shell 往返**得到原值(只断言「长得像转义
    /// 过」证明不了 shell 解析出的结果正确)。
    #[cfg(unix)]
    #[test]
    fn shell_single_quote_round_trips_through_a_real_shell() {
        for raw in [
            "/Applications/kaya.app",
            "/Applications/kaya's app.app",
            "/Applications/it's a 'test' $HOME `x` \"y\" \\z.app",
        ] {
            let quoted = shell_single_quote(raw);
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("printf '%s' {quoted}"))
                .output()
                .expect("shell 必须可执行");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                raw,
                "shell 解析出的值必须与原值逐字相同(quoted={quoted})"
            );
        }
    }
    #[tokio::test]
    async fn updater_download_hook_reads_current_proxy_and_fails_closed() {
        let guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        // 同一钩子先check,等待后download;不能捕获check时的代理。
        let check_client = apply_current_updater_proxy(reqwest_13::Client::builder())
            .build()
            .unwrap();
        drop(check_client);
        let proxy = crate::test_support::spawn_recording_http_proxy("download".into()).await;
        guard.install(updater_proxy_resolved(proxy.addr.port()));
        let download_client = apply_current_updater_proxy(reqwest_13::Client::builder())
            .build()
            .unwrap();
        download_client
            .get("http://update.invalid/package")
            .send()
            .await
            .unwrap();
        assert_eq!(proxy.hits(), 1);
        kaya_core::net::proxy::install_unavailable("test".into());
        assert!(
            apply_current_updater_proxy(reqwest_13::Client::builder())
                .build()
                .is_err(),
            "Unavailable必须在build阶段零请求失败"
        );
        assert_eq!(proxy.hits(), 1);
    }

    // ── Task 8:updater 出口接入应用代理 ──────────────────────────────

    const UPDATER_PROXY_USER: &str = "updater-user";
    const UPDATER_PROXY_PASSWORD: &str = "updater-secret";

    fn updater_proxy_resolved(port: u16) -> kaya_core::net::proxy::ResolvedProxyConfig {
        kaya_core::net::proxy::ResolvedProxyConfig::new(
            kaya_core::net::proxy::AppProxyConfig {
                enabled: true,
                protocol: kaya_core::net::proxy::ProxyProtocol::Http,
                host: "127.0.0.1".into(),
                port,
                auth_enabled: true,
                username: UPDATER_PROXY_USER.into(),
                bypass: Vec::new(),
                direct_scopes: Vec::new(),
                ..kaya_core::net::proxy::AppProxyConfig::default()
            },
            Some(UPDATER_PROXY_PASSWORD.into()),
        )
        .unwrap()
    }

    /// 极简直连目标:证明回环绕过代理后仍能真的到达目标。
    async fn spawn_loopback_target() -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut head = [0_u8; 4096];
                    if stream.read(&mut head).await.unwrap_or(0) > 0 {
                        let _ = stream
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                            )
                            .await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    /// disabled:解析为 Direct,且钩子必须清掉调用方/环境已安装的 proxy,
    /// 不能继续沿用它直连。
    #[tokio::test]
    async fn updater_disabled_proxy_clears_existing_proxy_and_connects_direct() {
        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let old_proxy = crate::test_support::spawn_recording_http_proxy("old".into()).await;
        let target = spawn_loopback_target().await;

        let proxy = resolve_updater_proxy().expect("direct proxy resolves");
        assert!(proxy.is_empty(), "disabled proxy must resolve to Direct");

        // 模拟插件 builder 已带上调用方 proxy:Direct 必须清掉。
        let old = reqwest_13::Proxy::all(format!("http://{}", old_proxy.addr)).unwrap();
        let client = apply_updater_proxy(reqwest_13::Client::builder().proxy(old), proxy)
            .build()
            .unwrap();
        let response = client
            .get(format!("http://127.0.0.1:{}/latest.json", target.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        assert_eq!(
            old_proxy.hits(),
            0,
            "Direct must clear an already-installed proxy"
        );
    }

    /// enabled:钩子注入当前 proxy(absolute-form + Basic auth),回环
    /// 恒 bypass。
    #[tokio::test]
    async fn updater_enabled_proxy_injects_auth_and_loopback_bypass() {
        use base64::Engine;

        let guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let proxy = crate::test_support::spawn_recording_http_proxy("proxied".into()).await;
        let target = spawn_loopback_target().await;
        guard.install(updater_proxy_resolved(proxy.addr.port()));

        let current = resolve_updater_proxy().expect("enabled proxy resolves");
        assert_eq!(current.len(), 1, "single mode must produce one Proxy");
        let client = apply_updater_proxy(reqwest_13::Client::builder(), current)
            .build()
            .unwrap();

        // target.test 在本机不可解析:请求能到录制代理就证明走了代理。
        let response = client
            .get(format!("http://target.test:{}/latest.json", target.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        let requests = proxy.requests();
        assert_eq!(requests.len(), 1, "exactly one proxied request");
        assert!(
            requests[0].starts_with("GET http://target.test:"),
            "proxy must receive absolute-form request, got: {}",
            requests[0]
        );
        let expected_auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD
                .encode(format!("{UPDATER_PROXY_USER}:{UPDATER_PROXY_PASSWORD}"))
        );
        assert!(
            requests[0].contains(&expected_auth),
            "proxy auth missing: {}",
            requests[0]
        );

        // 回环恒 bypass:直连目标,代理命中数不变。
        let response = client
            .get(format!("http://127.0.0.1:{}/direct", target.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest_13::StatusCode::OK);
        assert_eq!(proxy.hits(), 1, "loopback must bypass the proxy");
    }

    /// 运行态不可用:check 之前就 fail closed,返回固定文案;原始错误
    /// (可能带本机路径)与密码都不得出现在错误里。
    #[test]
    fn updater_proxy_unavailable_fails_closed_with_sanitized_message() {
        let _guard = crate::test_support::ProxyRuntimeTestGuard::unavailable();
        let error = match resolve_updater_proxy() {
            Ok(_) => panic!("proxy unavailable must fail closed"),
            Err(error) => error,
        };
        assert_eq!(error, kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE);
        assert!(
            !error.contains(UPDATER_PROXY_PASSWORD),
            "password leaked: {error}"
        );
        assert!(
            !error.contains("proxy unavailable in test"),
            "raw runtime error leaked: {error}"
        );
    }

    // ── 真实 tauri-plugin-updater 集成测试 ──────────────────────────
    // 验证 UpdaterBuilder::endpoints(vec![endpoint]) 替换(而非追加)静态
    // Stable 配置,且在网络前后严格守住闭集准入、禁止降级与 UpdateChanged
    // 零下载契约。

    const TEST_UPDATER_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDFBOUVFQzdBMDNBQjY1MUQKUldRZFphc0RldXllR2tSd0FUTThscXdaNWw0YWpXZERqYTArSFlSQ3ZXMTZOa0pkbnVJRUQxRUYK";

    async fn install_app_update_with_endpoint<R: Runtime>(
        app: AppHandle<R>,
        channel: UpdateChannel,
        expected_version: String,
        endpoint_url: &str,
    ) -> Result<InstallUpdateResult, String> {
        let current = app.package_info().version.to_string();
        let normalized_expected = validate_install_request(&current, channel, &expected_version)?;
        resolve_updater_proxy()?;
        let endpoint =
            url::Url::parse(endpoint_url).map_err(|_| "updater endpoint invalid".to_string())?;
        let updater = app
            .updater_builder()
            .endpoints(vec![endpoint])
            .map_err(|e| format!("updater endpoint: {e}"))?
            .configure_client(apply_current_updater_proxy)
            .build()
            .map_err(|e| format!("updater init: {e}"))?;
        run_updater_install(
            app,
            updater,
            &current,
            channel,
            &expected_version,
            normalized_expected,
        )
        .await
    }

    fn mock_updater_app(
        current_version: &str,
        configured_stable_endpoint: &str,
    ) -> tauri::App<tauri::test::MockRuntime> {
        let mut ctx = tauri::test::mock_context(tauri::test::noop_assets());
        ctx.package_info_mut().version = current_version.parse().expect("valid semver");
        ctx.config_mut().plugins.0.insert(
            "updater".to_string(),
            serde_json::json!({
                "pubkey": TEST_UPDATER_PUBKEY,
                "endpoints": [configured_stable_endpoint],
            }),
        );
        tauri::test::mock_builder()
            .plugin(tauri_plugin_updater::Builder::new().build())
            .build(ctx)
            .expect("build mock updater app")
    }

    fn updater_manifest_json(version: &str, download_url: &str) -> serde_json::Value {
        let entry = serde_json::json!({
            "url": download_url,
            "signature": "dW50cnVzdGVkIGNvbW1lbnQ6IGR1bW15Cg==",
        });
        serde_json::json!({
            "version": version,
            "pub_date": "2026-11-26T00:00:00Z",
            "platforms": {
                "darwin-aarch64": entry,
                "darwin-x86_64": entry,
                "windows-x86_64": entry,
                "windows-x86_64-nsis": entry,
                "windows-x86_64-msi": entry,
                "linux-x86_64": entry,
            }
        })
    }

    /// 单端点覆盖:Beta 端点 500 失败时绝不回退到 tauri.conf.json 静态 Stable 端点。
    #[tokio::test(flavor = "current_thread")]
    async fn install_app_update_uses_only_channel_endpoint_without_stable_fallback() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let stable_trap = MockServer::start().await;
        let beta_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/downloads/kaya/latest.json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(updater_manifest_json(
                    "3.4.0",
                    &format!("{}/pkg.tar.gz", stable_trap.uri()),
                )),
            )
            .expect(0)
            .mount(&stable_trap)
            .await;

        Mock::given(method("GET"))
            .and(path("/downloads/kaya/beta/latest.json"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&beta_server)
            .await;

        let app = mock_updater_app(
            "3.3.6",
            &format!("{}/downloads/kaya/latest.json", stable_trap.uri()),
        );
        let beta_endpoint = format!("{}/downloads/kaya/beta/latest.json", beta_server.uri());
        let err = install_app_update_with_endpoint(
            app.handle().clone(),
            UpdateChannel::Beta,
            "3.4.0-rc.1".to_string(),
            &beta_endpoint,
        )
        .await
        .expect_err("beta 500 must fail instead of falling back to stable");
        assert!(err.contains("check:"), "got: {err}");
    }

    /// 通道前进竞态:检查后 Beta 推进到 3.4.0-rc.2 时返回 UpdateChanged 且零下载。
    #[tokio::test(flavor = "current_thread")]
    async fn install_app_update_returns_update_changed_without_downloading() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let stable_trap = MockServer::start().await;
        let beta_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/downloads/kaya/latest.json"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&stable_trap)
            .await;

        Mock::given(method("GET"))
            .and(path("/pkg/rc2.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"tarball"))
            .expect(0)
            .mount(&beta_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/downloads/kaya/beta/latest.json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(updater_manifest_json(
                    "3.4.0-rc.2",
                    &format!("{}/pkg/rc2.tar.gz", beta_server.uri()),
                )),
            )
            .expect(1)
            .mount(&beta_server)
            .await;

        let app = mock_updater_app(
            "3.3.6",
            &format!("{}/downloads/kaya/latest.json", stable_trap.uri()),
        );
        let beta_endpoint = format!("{}/downloads/kaya/beta/latest.json", beta_server.uri());
        let res = install_app_update_with_endpoint(
            app.handle().clone(),
            UpdateChannel::Beta,
            "3.4.0-rc.1".to_string(),
            &beta_endpoint,
        )
        .await
        .expect("update_changed should be Ok");
        assert!(
            matches!(
                res,
                InstallUpdateResult::UpdateChanged { ref latest_version }
                    if latest_version == "3.4.0-rc.2"
            ),
            "expected UpdateChanged(3.4.0-rc.2), got {res:?}"
        );
    }

    /// 通道阶段准入:Beta 端点若返回 Alpha 候选,下载前直接 fail-closed,零下载。
    #[tokio::test(flavor = "current_thread")]
    async fn install_app_update_rejects_disallowed_stage_without_downloading() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let beta_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pkg/alpha.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"tarball"))
            .expect(0)
            .mount(&beta_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/downloads/kaya/beta/latest.json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(updater_manifest_json(
                    "3.4.0-alpha.1",
                    &format!("{}/pkg/alpha.tar.gz", beta_server.uri()),
                )),
            )
            .expect(1)
            .mount(&beta_server)
            .await;

        let beta_endpoint = format!("{}/downloads/kaya/beta/latest.json", beta_server.uri());
        let app = mock_updater_app("3.3.6", &beta_endpoint);
        let err = install_app_update_with_endpoint(
            app.handle().clone(),
            UpdateChannel::Beta,
            "3.4.0-rc.1".to_string(),
            &beta_endpoint,
        )
        .await
        .expect_err("beta must reject alpha candidate from updater endpoint");
        assert!(err.contains("not allowed"), "got: {err}");
    }

    /// 非法 / 通道不允许 / 非严格升级(降级或同版本)的 expected_version 必须在网络前拒绝(零请求)。
    #[tokio::test(flavor = "current_thread")]
    async fn install_app_update_rejects_invalid_or_non_upgrade_expected_before_network() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(updater_manifest_json(
                    "3.5.0",
                    &format!("{}/pkg.tar.gz", server.uri()),
                )),
            )
            .expect(0)
            .mount(&server)
            .await;

        let endpoint = format!("{}/downloads/kaya/latest.json", server.uri());
        let app = mock_updater_app("3.4.0", &endpoint);
        for (channel, bad_expected) in [
            (UpdateChannel::Stable, "3.3.6"),        // 降级
            (UpdateChannel::Stable, "3.4.0"),        // 同版本
            (UpdateChannel::Stable, "3.5.0-rc.1"),   // Stable 不允许 RC
            (UpdateChannel::Beta, "3.5.0-alpha.1"),  // Beta 不允许 Alpha
            (UpdateChannel::Alpha, "3.5.0-alpha.0"), // 非法序号 0
            (UpdateChannel::Alpha, "3.5.0+build.1"), // 禁止 build metadata
        ] {
            let err = install_app_update_with_endpoint(
                app.handle().clone(),
                channel,
                bad_expected.to_string(),
                &endpoint,
            )
            .await
            .expect_err(&format!(
                "must reject ({channel:?}, {bad_expected}) before network"
            ));
            assert!(!err.is_empty());
        }
    }

    /// 撤回或通道未高于当前版本:updater.check 返回 None → InstallUpdateResult::NoUpdate,零下载。
    #[tokio::test(flavor = "current_thread")]
    async fn install_app_update_returns_no_update_when_channel_is_not_newer() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let beta_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pkg/stable.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"tarball"))
            .expect(0)
            .mount(&beta_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/downloads/kaya/beta/latest.json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(updater_manifest_json(
                    "3.3.6",
                    &format!("{}/pkg/stable.tar.gz", beta_server.uri()),
                )),
            )
            .expect(1)
            .mount(&beta_server)
            .await;

        let beta_endpoint = format!("{}/downloads/kaya/beta/latest.json", beta_server.uri());
        let app = mock_updater_app("3.3.6", &beta_endpoint);
        let res = install_app_update_with_endpoint(
            app.handle().clone(),
            UpdateChannel::Beta,
            "3.4.0-rc.1".to_string(),
            &beta_endpoint,
        )
        .await
        .expect("recalled/equal channel returns NoUpdate");
        assert!(matches!(res, InstallUpdateResult::NoUpdate), "got {res:?}");
    }

    /// 资产 URL 必须是 HTTPS:latest.json 中 platforms[target].url 为 http:// 时
    /// 必须在 download_and_install 前 fail-closed,零下载请求。
    #[tokio::test(flavor = "current_thread")]
    async fn install_app_update_rejects_non_https_asset_url_without_downloading() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let beta_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/pkg/rc1.tar.gz"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"tarball"))
            .expect(0)
            .mount(&beta_server)
            .await;

        Mock::given(method("GET"))
            .and(path("/downloads/kaya/beta/latest.json"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(updater_manifest_json(
                    "3.4.0-rc.1",
                    &format!("{}/pkg/rc1.tar.gz", beta_server.uri()),
                )),
            )
            .expect(1)
            .mount(&beta_server)
            .await;

        let beta_endpoint = format!("{}/downloads/kaya/beta/latest.json", beta_server.uri());
        let app = mock_updater_app("3.3.6", &beta_endpoint);
        let err = install_app_update_with_endpoint(
            app.handle().clone(),
            UpdateChannel::Beta,
            "3.4.0-rc.1".to_string(),
            &beta_endpoint,
        )
        .await
        .expect_err("non-https asset download_url must be rejected before download");
        assert!(err.contains("https"), "got: {err}");
    }
}
