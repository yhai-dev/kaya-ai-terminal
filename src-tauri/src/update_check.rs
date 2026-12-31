// 版本更新检查 —— 系统菜单「检查更新…」/ UpdateDialog + App 启动自动检查(24h 节流)。
//
// 匿名 GET 官网分通道版本清单(yunhouai.com / yhai.dev),不携带任何用户数据
// (Privacy First: egress 目的地固定、可审计)。本模块只负责「检测」;「安装」
// 自 2026-10-01 起由 updater_install.rs 接管(tauri-plugin-updater:验签 →
// 下载 universal .app.tar.gz → 原地替换 .app,不经 dmg 挂载),浏览器下载路径
// 保留作兜底。
// 契约:docs/superpowers/specs/2026-11-26-prerelease-channels-design.md。

use serde::Serialize;
use tauri::Manager;

use crate::update_channels::{check_url, parse_version, ReleaseStage, UpdateChannel};

/// 更新检查结果 —— wire format snake_case(前端 `src/lib/updateCheck.ts` 对齐)。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct UpdateCheckResult {
    /// 当前运行版本(tauri.conf.json::version,经 package_info,规范化为 SemVer)
    pub current_version: String,
    /// 官网清单返回的最新版本(规范化为 SemVer,无 v 前缀)
    pub latest_version: String,
    /// 官网 download_url(前端 openExternalUrl 跳转下载)。经平台分发:
    /// Windows 优先 .exe(nsis,fallback .msi;手动下载场景以消费者为主,
    /// 避免 nsis 首装用户被引导混装 msi),macOS 优先 .dmg,
    /// 清单只有通用下载页时原样下传。
    pub release_url: String,
    /// latest 严格大于 current
    pub has_update: bool,
    /// 本次检查所选通道(stable | beta | alpha)
    pub channel: UpdateChannel,
    /// 当前安装版本所属发布阶段(stable | alpha | beta | rc)
    pub current_stage: ReleaseStage,
    /// 通道最新候选所属发布阶段(stable | alpha | beta | rc)
    pub latest_stage: ReleaseStage,
    /// 当前安装版本严格高于通道最新候选(如预发布用户切回 Stable):不自动降级
    pub waiting_for_channel: bool,
}

/// 官网清单 download_url 的 scheme 校验 —— 只放行 `https://` 前缀。
/// 用前缀匹配而不引 url crate 解析:相对 URL、空串、大小写变体
/// (`HTTPS://`)、`//host` 等一律保守拒绝 —— 官网清单由我们控制,
/// 正常响应一定是小写 https 绝对 URL,错放比误拒代价大。
fn is_https_download_url(url: &str) -> bool {
    url.starts_with("https://")
}

/// 平台分发:从候选下载地址里挑出当前平台应跳转的那条。
///
/// Windows 移植 Phase 4(2026-08-24):官网清单新增可选 `download_urls`
/// 数组(多平台资产直链并列),客户端按平台后缀挑:
/// - Windows:优先 `.exe`(nsis,`kaya-<ver>-windows-x64.exe`),
///   fallback `.msi`(`kaya-<ver>-windows-x64.msi`);
/// - macOS / 其他:优先 `.dmg`(`kaya-<ver>-macos-universal.dmg`)。
///
/// Windows 优先 nsis 的取舍(2026-08-24 review 修复):update_check
/// 引导的是「下载→手动安装」场景,以消费者为主;nsis 首装用户若被
/// 引导去下 .msi,WiX 与 NSIS 互不检测 → 两个 kaya 并存(混装)。
/// 企业 msi 部署走 IT 渠道,不依赖 update_check 引导,故手动下载
/// 场景优先 nsis。follow-up:可记录首装安装包类型(msi 首装用户
/// 只推 .msi),需要新增本地状态,暂未实现。
///
/// 匹配前先把 URL 的 query string(`?sig=…` 等签名参数)剥掉再做
/// 后缀匹配 —— CDN 签名直链的 path 仍以 .msi/.exe/.dmg 结尾,但
/// ends_with 整串匹配会被 query 顶掉(review M1)。
///
/// 都不命中时取首条(通用下载页 / 旧契约单平台直链,向后兼容)。
/// `os` 显式传参(而非直接读 `std::env::consts::OS`)以便单测覆盖两形态。
fn pick_download_url<'a>(urls: &[&'a str], os: &str) -> Option<&'a str> {
    if urls.is_empty() {
        return None;
    }
    let preferred: &[&str] = if os == "windows" {
        &[".exe", ".msi"]
    } else {
        &[".dmg"]
    };
    for ext in preferred {
        if let Some(hit) = urls
            .iter()
            .copied()
            .find(|u| u.split('?').next().unwrap_or(u).ends_with(ext))
        {
            return Some(hit);
        }
    }
    urls.first().copied()
}

/// 从官网清单 JSON 提取下载地址候选:
/// 优先 `download_urls` 数组(多平台),空/缺失时回退旧契约
/// `download_url` 单字符串(文档契约必填,见 §2)。元素非字符串的跳过。
fn manifest_download_urls(body: &serde_json::Value) -> Vec<&str> {
    let mut urls: Vec<&str> = body
        .get("download_urls")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    if urls.is_empty() {
        if let Some(single) = body.get("download_url").and_then(|v| v.as_str()) {
            urls.push(single);
        }
    }
    urls
}

/// 纯清单判定:校验当前/候选版本闭集、通道准入、下载地址 HTTPS 校验与平台分发,
/// 产出严格规范化的 `UpdateCheckResult`。任何异常均 fail-closed,不下传下载地址。
fn evaluate_manifest(
    current: &str,
    channel: UpdateChannel,
    body: &serde_json::Value,
    os: &str,
) -> Result<UpdateCheckResult, String> {
    let parsed_current = parse_version(current)?;
    let version = body
        .get("version")
        .and_then(|v| v.as_str())
        .ok_or("missing version")?;
    let parsed_latest = parse_version(version)?;
    if !channel.allows(parsed_latest.stage) {
        return Err(format!(
            "update stage {} is not allowed for channel {}",
            parsed_latest.stage.as_str(),
            channel.as_str()
        ));
    }
    // 平台分发(Windows 移植 Phase 4):清单带 `download_urls` 数组时按平台
    // 后缀挑选(Windows 优先 .exe nsis、fallback .msi;macOS 优先 .dmg);
    // 否则沿用旧契约 `download_url` 单值。picked 结果仍走下一条 https 校验。
    let candidates = manifest_download_urls(body);
    let download_url = pick_download_url(&candidates, os).ok_or("missing download_url")?;
    // review 修复(security):download_url 会被前端 openExternalUrl 直接
    // 打开。清单响应被污染(CDN 劫持 / 中间人替换 JSON)时,http / file /
    // javascript 等 scheme 不能原样下传 —— 只放行 https,其余视为无效
    // 更新信息:报错 + 写日志(前端按"检查失败"提示,不打开任何 URL)。
    if !is_https_download_url(download_url) {
        eprintln!("[update_check] reject non-https download_url: {download_url:?}");
        return Err("download_url must use https scheme".to_string());
    }
    let has_update = parsed_latest.version > parsed_current.version;
    let waiting_for_channel = parsed_current.version > parsed_latest.version;
    Ok(UpdateCheckResult {
        current_version: parsed_current.version.to_string(),
        latest_version: parsed_latest.version.to_string(),
        release_url: download_url.to_string(),
        has_update,
        channel,
        current_stage: parsed_current.stage,
        latest_stage: parsed_latest.stage,
        waiting_for_channel,
    })
}

async fn fetch_update_manifest(
    client: &reqwest::Client,
    latest_url: &str,
    current: &str,
    channel: UpdateChannel,
    os: &str,
) -> Result<UpdateCheckResult, String> {
    let resp = client
        .get(latest_url)
        .header(reqwest::header::USER_AGENT, "kaya-update-check")
        .header(reqwest::header::ACCEPT, "application/json")
        // reqwest 默认【无】超时 —— 显式 10s,避免 endpoint 慢响应/挂起时
        // 手动检查 UI 永远转圈、重试堆积僵尸 task(契约:官网响应 < 10s)。
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("update endpoint status {}", resp.status()));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("invalid JSON: {e}"))?;
    evaluate_manifest(current, channel, &body, os)
}

/// 分通道更新检查命令 —— 只接受闭集 `UpdateChannel`,URL 由 Rust 按 Region + 通道生成。
/// 网络 / 清单 / 通道校验失败以 Err 透传(自动检查静默,手动弹窗展示错误)。
#[tauri::command]
pub async fn check_app_update<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    channel: UpdateChannel,
) -> Result<UpdateCheckResult, String> {
    let current = app.package_info().version.to_string();
    let region = app.state::<crate::auth_tauri::AuthState>().region();
    let latest_url = check_url(region, channel);
    // 应用级代理(2026-10-30):走代理感知构造器;运行态不可用 → 既有
    // Err 路径(固定文案,不回显本地配置 / 凭据细节)。
    let client = kaya_core::net::proxy_reqwest::build_reqwest12_for(
        kaya_core::net::proxy::ProxyScope::Updates,
        reqwest::Client::builder(),
    )
    .map_err(|_| kaya_core::net::proxy::PROXY_UNAVAILABLE_USER_MESSAGE.to_string())?;
    fetch_update_manifest(
        &client,
        &latest_url,
        &current,
        channel,
        std::env::consts::OS,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_channels::is_newer_version;

    /// semver 比较表驱动:latest 严格大于 current 才 true。
    /// 保守原则:非数字段 / 段数不足 / 空串一律 false(不误报更新)。
    #[test]
    fn is_newer_version_table() {
        let cases: &[(&str, &str, bool)] = &[
            ("1.2.3", "1.2.3", false),
            ("1.2.3", "v1.2.3", false),
            ("1.2.3", "v1.2.4", true),
            ("1.2.3", "1.3.0", true),
            ("1.2.3", "2.0.0", true),
            ("1.2.3", "1.2.2", false),
            ("1.2.3", "1.1.9", false),
            ("1.2.3", "0.9.9", false),
            ("1.2.3", "v1.2.3-beta", false), // pre-release 后缀 → 非数字段 → false
            ("1.2.3", "1.2", false),         // 段数不足 → false
            ("1.2.3", "not-a-version", false),
            ("1.2.3", "", false),
            ("1.10.0", "1.9.9", false), // 数值比较,不是字符串比较
        ];
        for (cur, latest, expected) in cases {
            assert_eq!(
                is_newer_version(cur, latest),
                *expected,
                "current={cur} latest={latest}"
            );
        }
    }

    /// review 修复(security)回归锁:download_url 只放行 https scheme ——
    /// http / file / javascript 等必须被拒(该 URL 会被前端
    /// openExternalUrl 直接打开,清单污染时不能原样下传)。
    #[test]
    fn download_url_scheme_must_be_https() {
        assert!(is_https_download_url(
            "https://www.yunhouai.com/download/kaya-1.2.4-universal.dmg"
        ));
        for bad in [
            "http://www.yunhouai.com/kaya.dmg",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "HTTPS://www.yunhouai.com/kaya.dmg", // 大小写变体保守拒绝
            "//evil.com/kaya.dmg",
            "",
        ] {
            assert!(
                !is_https_download_url(bad),
                "must reject non-https download_url: {bad:?}"
            );
        }
    }

    /// 平台分发(Windows 移植 Phase 4):与 desktop-release.yml 的产物命名
    /// 契约对齐 —— Windows 优先 `.exe`(nsis,kaya-<ver>-windows-x64.exe;
    /// 手动下载场景以消费者为主,避免 nsis 首装用户被引导混装 msi),
    /// fallback `.msi`;macOS 优先 `.dmg`;都不命中取首条
    /// (通用下载页,向后兼容旧契约)。
    #[test]
    fn pick_download_url_dispatch_by_platform() {
        let mixed = [
            "https://www.yunhouai.com/download/kaya-v2.2.0-macos-universal.dmg",
            "https://www.yunhouai.com/download/kaya-v2.2.0-windows-x64.msi",
            "https://www.yunhouai.com/download/kaya-v2.2.0-windows-x64.exe",
        ];
        assert_eq!(
            pick_download_url(&mixed, "macos"),
            Some(mixed[0]),
            "macOS picks .dmg"
        );
        assert_eq!(
            pick_download_url(&mixed, "windows"),
            Some(mixed[2]),
            "Windows prefers nsis .exe"
        );

        // Windows 清单缺 .exe 时 fallback .msi
        let no_exe = [mixed[0], mixed[1]];
        assert_eq!(
            pick_download_url(&no_exe, "windows"),
            Some(mixed[1]),
            "Windows falls back to .msi"
        );

        // 只有下载页(无平台后缀)时两平台都原样取首条
        let page = ["https://www.yunhouai.com/download"];
        assert_eq!(pick_download_url(&page, "windows"), Some(page[0]));
        assert_eq!(pick_download_url(&page, "macos"), Some(page[0]));

        // 空候选 → None(调用侧报 missing download_url)
        assert_eq!(pick_download_url(&[], "windows"), None);
    }

    /// review M1 回归锁:带 query string 的 CDN 签名直链(path 以平台
    /// 后缀结尾、整串不是)也要命中平台分发 —— 匹配前剥掉 `?...`。
    #[test]
    fn pick_download_url_strips_query_string() {
        let signed = [
            "https://www.yunhouai.com/download/kaya-v2.2.0-macos-universal.dmg?sig=aaa",
            "https://www.yunhouai.com/download/kaya-v2.2.0-windows-x64.exe?sig=bbb&exp=1",
            "https://www.yunhouai.com/download/kaya-v2.2.0-windows-x64.msi?sig=ccc",
        ];
        assert_eq!(
            pick_download_url(&signed, "windows"),
            Some(signed[1]),
            "Windows picks .exe even with query string"
        );
        assert_eq!(
            pick_download_url(&signed, "macos"),
            Some(signed[0]),
            "macOS picks .dmg even with query string"
        );
        // 剥 query 后仍无平台后缀命中 → 取首条(向后兼容)
        let page_with_query = ["https://www.yunhouai.com/download?utm=app"];
        assert_eq!(
            pick_download_url(&page_with_query, "windows"),
            Some(page_with_query[0])
        );
    }

    /// 清单解析:`download_urls` 数组优先,缺失/为空时回退 `download_url`
    /// 单值(旧契约,§2 必填)。非字符串元素跳过。
    #[test]
    fn manifest_download_urls_prefers_array_then_falls_back() {
        let with_array = serde_json::json!({
            "version": "2.2.0",
            "download_url": "https://www.yunhouai.com/download/kaya-v2.2.0-macos-universal.dmg",
            "download_urls": [
                "https://www.yunhouai.com/download/kaya-v2.2.0-macos-universal.dmg",
                "https://www.yunhouai.com/download/kaya-v2.2.0-windows-x64.msi"
            ]
        });
        assert_eq!(manifest_download_urls(&with_array).len(), 2);

        let legacy = serde_json::json!({
            "version": "2.2.0",
            "download_url": "https://www.yunhouai.com/download/kaya-v2.2.0-macos-universal.dmg"
        });
        assert_eq!(
            manifest_download_urls(&legacy),
            vec!["https://www.yunhouai.com/download/kaya-v2.2.0-macos-universal.dmg"]
        );

        let empty = serde_json::json!({ "version": "2.2.0" });
        assert!(manifest_download_urls(&empty).is_empty());
    }

    /// wire format tripwire:snake_case 序列化(同 app_info.rs 模式)。
    #[test]
    fn update_check_result_serializes_snake_case() {
        let r = UpdateCheckResult {
            current_version: "3.4.0-rc.1".into(),
            latest_version: "3.4.0".into(),
            release_url: "https://www.yunhouai.com/download/kaya-3.4.0-universal.dmg".into(),
            has_update: true,
            channel: UpdateChannel::Beta,
            current_stage: ReleaseStage::Rc,
            latest_stage: ReleaseStage::Stable,
            waiting_for_channel: false,
        };
        let json = serde_json::to_string(&r).expect("serialize");
        assert!(
            json.contains("\"current_version\":\"3.4.0-rc.1\""),
            "got: {json}"
        );
        assert!(json.contains("\"latest_version\":\"3.4.0\""), "got: {json}");
        assert!(json.contains("\"release_url\":"), "got: {json}");
        assert!(json.contains("\"has_update\":true"), "got: {json}");
        assert!(json.contains("\"channel\":\"beta\""), "got: {json}");
        assert!(json.contains("\"current_stage\":\"rc\""), "got: {json}");
        assert!(json.contains("\"latest_stage\":\"stable\""), "got: {json}");
        assert!(
            json.contains("\"waiting_for_channel\":false"),
            "got: {json}"
        );
        assert!(!json.contains("currentVersion"), "camelCase leak: {json}");
        assert!(!json.contains("latestVersion"), "camelCase leak: {json}");
        assert!(!json.contains("releaseUrl"), "camelCase leak: {json}");
        assert!(!json.contains("hasUpdate"), "camelCase leak: {json}");
        assert!(!json.contains("currentStage"), "camelCase leak: {json}");
        assert!(!json.contains("latestStage"), "camelCase leak: {json}");
        assert!(
            !json.contains("waitingForChannel"),
            "camelCase leak: {json}"
        );
    }

    #[test]
    fn evaluate_manifest_enforces_channel_admission_and_waiting_for_channel() {
        let manifest = |version: &str| {
            serde_json::json!({
                "version": version,
                "download_urls": [
                    format!("https://www.yunhouai.com/downloads/kaya/v{version}/kaya-v{version}-macos-universal.dmg"),
                    format!("https://www.yunhouai.com/downloads/kaya/v{version}/kaya-v{version}-windows-x64.exe")
                ]
            })
        };

        // stable 当前 3.3.6 + stable 清单 3.4.0 → has_update=true
        let stable_ok =
            evaluate_manifest("3.3.6", UpdateChannel::Stable, &manifest("3.4.0"), "macos")
                .expect("stable accepts stable");
        assert!(stable_ok.has_update);
        assert!(!stable_ok.waiting_for_channel);
        assert_eq!(stable_ok.channel, UpdateChannel::Stable);
        assert_eq!(stable_ok.current_stage, ReleaseStage::Stable);
        assert_eq!(stable_ok.latest_stage, ReleaseStage::Stable);
        assert_eq!(stable_ok.latest_version, "3.4.0");

        // stable 当前 3.3.6 + rc / beta / alpha 清单 → Err
        for bad in ["3.4.0-rc.1", "3.4.0-beta.1", "3.4.0-alpha.1"] {
            assert!(
                evaluate_manifest("3.3.6", UpdateChannel::Stable, &manifest(bad), "macos").is_err(),
                "stable must reject {bad}"
            );
        }

        // beta + rc 清单 → has_update=true, latest_stage=rc
        let beta_rc = evaluate_manifest(
            "3.3.6",
            UpdateChannel::Beta,
            &manifest("3.4.0-rc.1"),
            "windows",
        )
        .expect("beta accepts rc");
        assert!(beta_rc.has_update);
        assert!(!beta_rc.waiting_for_channel);
        assert_eq!(beta_rc.channel, UpdateChannel::Beta);
        assert_eq!(beta_rc.latest_stage, ReleaseStage::Rc);
        assert!(beta_rc.release_url.ends_with(".exe"));

        // beta + alpha 清单 → Err
        assert!(
            evaluate_manifest(
                "3.3.6",
                UpdateChannel::Beta,
                &manifest("3.4.0-alpha.1"),
                "macos"
            )
            .is_err(),
            "beta must reject alpha"
        );

        // alpha 当前 3.5.0-alpha.1 + stable 清单 3.4.0 → waiting_for_channel=true, 不降级
        let alpha_wait = evaluate_manifest(
            "3.5.0-alpha.1",
            UpdateChannel::Alpha,
            &manifest("3.4.0"),
            "macos",
        )
        .expect("alpha accepts stable");
        assert!(!alpha_wait.has_update);
        assert!(alpha_wait.waiting_for_channel);
        assert_eq!(alpha_wait.current_stage, ReleaseStage::Alpha);
        assert_eq!(alpha_wait.latest_stage, ReleaseStage::Stable);

        // 高版本预发布切回 stable 通道 → waiting_for_channel=true, 不降级
        let switch_to_stable = evaluate_manifest(
            "3.4.0-rc.1",
            UpdateChannel::Stable,
            &manifest("3.3.6"),
            "macos",
        )
        .expect("stable accepts lower stable candidate as waiting");
        assert!(!switch_to_stable.has_update);
        assert!(switch_to_stable.waiting_for_channel);
        assert_eq!(switch_to_stable.channel, UpdateChannel::Stable);
        assert_eq!(switch_to_stable.current_stage, ReleaseStage::Rc);
        assert_eq!(switch_to_stable.latest_stage, ReleaseStage::Stable);

        // 非法版本 / 非 HTTPS 下载地址必须报错
        assert!(evaluate_manifest(
            "3.3.6",
            UpdateChannel::Alpha,
            &manifest("3.4.0-alpha.0"),
            "macos"
        )
        .is_err());
        let http_manifest = serde_json::json!({
            "version": "3.4.0",
            "download_url": "http://www.yunhouai.com/downloads/kaya/v3.4.0/kaya.dmg"
        });
        assert!(
            evaluate_manifest("3.3.6", UpdateChannel::Stable, &http_manifest, "macos").is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetch_update_manifest_uses_http_and_enforces_channel_rules() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let _guard = crate::test_support::ProxyRuntimeTestGuard::direct();
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/api/kaya/desktop/beta/latest"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "version": "v3.4.0-rc.1",
                "download_urls": [
                    "https://www.yunhouai.com/downloads/kaya/v3.4.0-rc.1/kaya-v3.4.0-rc.1-macos-universal.dmg",
                    "https://www.yunhouai.com/downloads/kaya/v3.4.0-rc.1/kaya-v3.4.0-rc.1-windows-x64.exe"
                ],
                "notes_url": "https://www.yunhouai.com/docs/changelog"
            })))
            .mount(&server)
            .await;

        let client = kaya_core::net::proxy_reqwest::build_reqwest12_for(
            kaya_core::net::proxy::ProxyScope::Updates,
            reqwest::Client::builder(),
        )
        .expect("direct proxy client");
        let url = format!("{}/api/kaya/desktop/beta/latest", server.uri());
        let res = fetch_update_manifest(&client, &url, "3.3.6", UpdateChannel::Beta, "macos")
            .await
            .expect("beta manifest should succeed");
        assert!(res.has_update);
        assert!(!res.waiting_for_channel);
        assert_eq!(res.latest_version, "3.4.0-rc.1");
        assert_eq!(res.channel, UpdateChannel::Beta);
        assert_eq!(res.current_stage, ReleaseStage::Stable);
        assert_eq!(res.latest_stage, ReleaseStage::Rc);
        assert!(res.release_url.ends_with(".dmg"));

        // 同一份 RC 响应若在 Stable 通道下检查必须拒绝。
        let err = fetch_update_manifest(&client, &url, "3.3.6", UpdateChannel::Stable, "macos")
            .await
            .expect_err("stable channel must reject rc manifest");
        assert!(err.contains("not allowed"), "got: {err}");
    }
}
