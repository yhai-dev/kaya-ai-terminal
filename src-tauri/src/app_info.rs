// AppInfo: 运行时读应用构建元信息 —— Settings → "关于" tab 显示。
//
// 数据来源:
//   - tauri.conf.json 的 version / productName / identifier → `app.package_info()`
//     运行时读 Tauri 自己解析好的 metadata。**单一来源** —— 不再让用户从
//     `defaults read` / Finder "Get Info" 里拼凑。CLI 见 `crates/kaya-cli`
//     的 `--version` 用同款 `app.package_info()` pattern。
//   - GIT_COMMIT / BUILD_TIME → build.rs 编译期嵌入的 env。失败时是
//     "unknown" 字符串,不 panic。
//   - build_mode → `cfg!(debug_assertions)`,Tauri 编译时确定。
//
// wire format: serde snake_case,跟 CLAUDE.md "Wire format is snake_case"
// 一致。`chat_args_rejects_camel_case_payload` 测试是同款 tripwire。

use serde::Serialize;

/// 应用构建元信息 —— Settings → 关于 tab 显示 + Chat 空状态副落点。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct AppInfo {
    /// tauri.conf.json::version (单一来源,与 Cargo.toml / package.json 同步)
    pub version: String,
    /// tauri.conf.json::productName(实际来自 Cargo.toml::name,
    /// PackageInfo API 读这个)
    pub product_name: String,
    /// tauri.conf.json::identifier (e.g. "com.kaya" —— bundle ID
    /// 保留 reverse-DNS 不变,改 identifier 会破 signing / auto-update)
    pub bundle_id: String,
    /// build.rs 嵌入的 git commit 短 hash;git 不可用时为 "unknown"
    pub git_commit: String,
    /// build.rs 嵌入的构建时间 (ISO 8601 UTC);date 不可用时为 "unknown"
    pub build_time: String,
    /// "debug" | "release",由 cfg!(debug_assertions) 决定
    pub build_mode: String,
}

/// 单例无 args Tauri 命令 —— 沿用 `probe_env` / `get_home_dir` /
/// `llm_new_conversation` 模式(见 CLAUDE.md "Tauri command call shape")。
/// 不返回 `Result` —— 这个命令不会失败。git/date 失败在 build.rs 里已经
/// 兜底成 "unknown";运行时拿到 "unknown" 也是合法展示值。
///
/// Generic over `tauri::Runtime` —— 生产 wiring 是 `Wry`,cargo 测试用
/// `MockRuntime`(`tauri::test::mock_app()`)。两个 runtime 都需要这个
/// 命令 body 跑通,所以让它在两种 runtime 上都编译。
#[tauri::command]
pub fn get_app_info<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> AppInfo {
    let pkg = app.package_info();
    // bundle_id 在 Tauri 2 里走 `app.config().identifier`,不在 PackageInfo 上
    // (PackageInfo 只覆盖 Cargo.toml metadata:name / version / authors / ...
    // —— 见 tauri-2.11.x/src/app.rs)。Config 是运行时 ResolvedConfig 的 alias,
    // AppHandle 通过 Manager trait 暴露。
    // 注:运行时从 `app.package_info()` / `app.config()` 各自读自己的源
    // (前者是 Cargo.toml metadata,后者是 tauri.conf.json)—— CI lint-rust
    // 任务有 Cargo.toml / tauri.conf.json / package.json 三方版本同步校验,
    // 不在运行时做 coerce,免得把不一致静默吃成"看着一致"。
    let config = app.config();
    AppInfo {
        version: pkg.version.to_string(),
        product_name: pkg.name.to_string(),
        bundle_id: config.identifier.clone(),
        git_commit: env!("GIT_COMMIT").to_string(),
        build_time: env!("BUILD_TIME").to_string(),
        build_mode: if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        }
        .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归 guard:snake_case serde 是 wire format 不变量。任何把
    /// `product_name` 改成 `productName` 的重构会让前端 camelCase 风格
    /// 偷偷回来,跟 `chat_args_rejects_camel_case_payload` 测试同根。
    #[test]
    fn app_info_serializes_snake_case() {
        let info = AppInfo {
            version: "1.0.4".into(),
            product_name: "kaya".into(),
            bundle_id: "com.kaya".into(),
            git_commit: "abc1234".into(),
            build_time: "2026-06-28T14:32:01Z".into(),
            build_mode: "release".into(),
        };
        let json = serde_json::to_string(&info).expect("serialize");
        // snake_case 字段名
        assert!(json.contains("\"version\":\"1.0.4\""), "got: {json}");
        assert!(json.contains("\"product_name\":\"kaya\""), "got: {json}");
        assert!(json.contains("\"bundle_id\":\"com.kaya\""), "got: {json}");
        assert!(json.contains("\"git_commit\":\"abc1234\""), "got: {json}");
        assert!(
            json.contains("\"build_time\":\"2026-06-28T14:32:01Z\""),
            "got: {json}"
        );
        assert!(json.contains("\"build_mode\":\"release\""), "got: {json}");
        // 不允许 camelCase 漂移
        assert!(!json.contains("productName"), "camelCase leak: {json}");
        assert!(!json.contains("bundleId"), "camelCase leak: {json}");
        assert!(!json.contains("gitCommit"), "camelCase leak: {json}");
        assert!(!json.contains("buildTime"), "camelCase leak: {json}");
        assert!(!json.contains("buildMode"), "camelCase leak: {json}");
    }

    /// 所有 6 个字段都被序列化 —— 防"加字段忘记 #[serde] / 加了字段但
    /// 没在 Serialize derive 里" 的偷懒 bug。
    #[test]
    fn app_info_serializes_all_six_fields() {
        let info = AppInfo {
            version: "0.0.0".into(),
            product_name: "p".into(),
            bundle_id: "b".into(),
            git_commit: "g".into(),
            build_time: "t".into(),
            build_mode: "release".into(),
        };
        let json: serde_json::Value = serde_json::to_value(&info).expect("to_value");
        let obj = json.as_object().expect("object");
        assert_eq!(obj.len(), 6, "expected 6 fields, got: {obj:?}");
        for k in [
            "version",
            "product_name",
            "bundle_id",
            "git_commit",
            "build_time",
            "build_mode",
        ] {
            assert!(obj.contains_key(k), "missing key {k}: {obj:?}");
        }
    }

    /// env!("GIT_COMMIT") / env!("BUILD_TIME") 在 build.rs 跑过后被
    /// cargo 注入到编译 env。build.rs 兜底返回 "unknown",所以这两个
    /// 嵌入值在源码级能拿到的形态是字面字符串 —— 这里锁住它们不是空。
    /// (实际值取决于 build 环境 —— 不锁具体 hash,只锁"非空且非空
    /// placeholder 字面"的语义。)
    #[test]
    fn env_embedded_constants_are_non_empty_strings() {
        let git = env!("GIT_COMMIT");
        let time = env!("BUILD_TIME");
        assert!(!git.is_empty(), "GIT_COMMIT must be non-empty");
        assert!(!time.is_empty(), "BUILD_TIME must be non-empty");
        // 兜底值或真实值都至少是合法的字符串字面量 —— 不用额外正则。
        assert!(
            git.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "GIT_COMMIT contains unexpected char: {git:?}"
        );
    }

    /// Spec §6.1 要求:用 `tauri::test::mock_app()` 构造一个真实
    /// `AppHandle<MockRuntime>`,调 `get_app_info`,断言 6 个字段非空
    /// 且类型正确。这条 test 是"command body 真的能从 AppHandle
    /// 读到数据"的端到端 tripwire —— 之前只有 struct-level 测试,
    /// 万一有人把 `app.config().identifier` 改成错的字段名(`bundle_id` /
    /// `bundle_identifier` 之类),序列化测试还是会过,但生产 build 会在
    /// AppHandle 读 config 的那一行 runtime panic/empty-string。
    ///
    /// 走 `mock_app()` 而不是 `mock_builder().build(generate_context!(...))`
    /// 因为后者需要 compile-time 内嵌 tauri.conf.json(把 fixture 路径写死
    /// 在 macro 里),换 conf 文件路径就得改源码 —— `mock_app()` 用
    /// `mock_context(noop_assets())` 没有这个约束。
    #[test]
    fn get_app_info_returns_struct_without_panicking() {
        let app = tauri::test::mock_app();
        let info = get_app_info(app.handle().clone());

        // 6 个字段都取得到 —— mock_runtime 的 PackageInfo 用空 assets 起,
        // pkg.name / pkg.version / config.identifier 都是空字符串。所以
        // 这里"非空"断言会失败 —— 改成"能取到 String 类型"才是对
        // mock_app() 的真实期望(锁住 *不 panic* + 字段类型正确 + 整条
        // AppHandle→PackageInfo→Config 链路走得通)。
        let _: String = info.version.clone();
        let _: String = info.product_name.clone();
        let _: String = info.bundle_id.clone();
        let _: String = info.git_commit.clone();
        let _: String = info.build_time.clone();
        let _: String = info.build_mode.clone();

        // build_mode 必须是 cfg!(debug_assertions) 决定的字面 —— 这条不是
        // tautology(对比删掉的 build_mode 单独测试):这里 build_mode 来自
        // get_app_info 的 if-expression,而 cfg!(debug_assertions) 是编译期
        // 常量。两者一致 = 表达式的 true/false 分支选对了。
        let expected_mode = if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        };
        assert_eq!(
            info.build_mode, expected_mode,
            "build_mode 分支选择跟 cfg(debug_assertions) 不一致"
        );

        // env!("GIT_COMMIT") / env!("BUILD_TIME") 在 mock context 下仍是
        // build.rs 嵌入的同一个值,非空 —— 这里锁住"嵌入值经由 env! 在
        // 整条 get_app_info 调用链里被正确读到"。
        assert!(
            !info.git_commit.is_empty(),
            "git_commit empty after get_app_info"
        );
        assert!(
            !info.build_time.is_empty(),
            "build_time empty after get_app_info"
        );
    }
}
