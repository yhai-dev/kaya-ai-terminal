// Locale Tauri commands: 系统 locale 检测。
//
// Frontend 在 LocaleProvider 启动时调 `detect_system_locale` 拿 OS 的 BCP-47
// locale 字符串,然后用 `src/lib/locale.ts::mapSystemLocale` 映射到我们
// 支持的 `"zh-CN" | "en"`。
//
// 单一命令:不做对称的 `get_locale`(frontend store.locale 是真相源,
// Rust 不持有 locale state —— 通过 ChatOptions.locale wire 上行消费)。
// 设计参考 app_info.rs 的同样 pattern:Tauri command 模块只负责把
// Rust-side 状态暴露给 frontend,不持有 frontend 的状态。

use sys_locale::get_locale as sys_get_locale;

/// 返回 OS 当前 locale(BCP-47, e.g. "zh-CN", "en-US", "ja-JP")。
/// 失败时返回空字符串 —— frontend mapSystemLocale("") → "zh-CN" fallback。
///
/// 不返回 Result:失败 = 没装 system locale,前端合理 default,不需要 error toast。
/// 这条契约由 LocaleProvider.tsx 的 init flow 消费 —— 见 spec §6.2。
#[tauri::command]
pub fn detect_system_locale() -> String {
    sys_get_locale().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_system_locale_returns_string() {
        // 不断言具体值(测试机 locale 不确定);只验证返回 String 而不是 panic。
        // CI 上这个会拿到一个真实的 BCP-47,本地 macOS 也是。
        let result: String = detect_system_locale();
        // 锁定契约:返回值是 String(编译时已校验),语义上是 BCP-47 或 ""。
        // 把类型断言写下来 —— 防止未来悄悄改成 Option<String>。
        let _: String = result;
    }
}
