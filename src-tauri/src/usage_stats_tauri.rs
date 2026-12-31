//! `usage_stats_query` 命令壳(2026-10-21,Token 用量统计 Task 6):
//! 用量统计查询,锁内零 I/O,扫描 JSONL 走 spawn_blocking。返回日粒度
//! 预聚合;周/月分桶在前端做。

use serde::Serialize;

#[derive(Serialize)]
pub struct UsageStatsQueryResult {
    pub days: Vec<kaya_core::usage_stats::UsageDayRow>,
}

fn parse_day(s: &str) -> Option<chrono::NaiveDate> {
    // 严格 YYYY-MM-DD:chrono 的 %m/%d 宽容接受非补零输入("2026-1-1"
    // 也能解析),先钉长度再解析,wire 契约收紧为固定 10 字符。
    if s.len() != 10 {
        return None;
    }
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// 缺省窗口起点:终点减 89 天。
///
/// 用 `checked_sub_days` 而不是 `- Duration::days(89)`:后者在下溢时
/// panic(spawn_blocking 里变成 JoinError —— 虽说不会崩 app,但一条前端
/// 输入就能把查询打成 Err 是没必要的)。下溢时饱和到 `NaiveDate::MIN`
/// (查询结果为空集,语义上正确)。
fn default_window_start(to: chrono::NaiveDate) -> chrono::NaiveDate {
    to.checked_sub_days(chrono::Days::new(89))
        .unwrap_or(chrono::NaiveDate::MIN)
}

/// 默认查询窗口。today 由调用方注入(必须是 UTC 日期,见命令内注释)。
fn default_window(
    from: Option<&str>,
    to: Option<&str>,
    today: chrono::NaiveDate,
) -> (chrono::NaiveDate, chrono::NaiveDate) {
    let to = to.and_then(parse_day).unwrap_or(today);
    let from = from
        .and_then(parse_day)
        .unwrap_or_else(|| default_window_start(to));
    (from, to)
}

/// from / to(YYYY-MM-DD)缺省 = 最近 90 天窗口;数据本体保留 180 天。
/// 解析失败按缺省处理(to = UTC 今天,from = to - 89 天)。
#[tauri::command]
pub async fn usage_stats_query(
    from: Option<String>,
    to: Option<String>,
) -> Result<UsageStatsQueryResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        // 单一路径源:HOME 缺失返回 None,绝不落进程 CWD;禁 unwrap_or_default。
        let dir = kaya_core::usage_stats::usage_dir().ok_or("usage_root_unavailable")?;
        // 锚必须是 UTC 日期:usage_stats::day_file 按事件 ts(RFC3339/UTC)
        // 切日文件。若用本地日期,UTC 负时区用户本地晚间(UTC 已跨日)的事件
        // 落进「明天」的日文件,会被默认窗口排除、直到本地午夜才可见。
        let today = chrono::Utc::now().date_naive();
        let (from, to) = default_window(from.as_deref(), to.as_deref(), today);
        Ok(UsageStatsQueryResult {
            days: kaya_core::usage_stats::query_range(&dir, from, to),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    /// wire tripwire:UsageDayRow 序列化必须是 snake_case(前端直接消费)。
    #[test]
    fn usage_day_row_serializes_snake_case() {
        let row = kaya_core::usage_stats::UsageDayRow {
            date: "2026-10-21".into(),
            source: "gateway".into(),
            agent: "claude-code".into(),
            provider_id: "p_1a2b3c4d".into(),
            model_id: "claude-sonnet-4".into(),
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
            requests: 3,
        };
        let v = serde_json::to_value(&row).unwrap();
        for key in [
            "date",
            "source",
            "agent",
            "provider_id",
            "model_id",
            "prompt_tokens",
            "completion_tokens",
            "total_tokens",
            "requests",
        ] {
            assert!(v.get(key).is_some(), "缺字段 {key}");
        }
        assert!(v.get("providerId").is_none());
    }

    /// 日期解析容错:非法输入按缺省处理(不报错、不 panic)。
    #[test]
    fn parse_day_rejects_garbage() {
        assert!(super::parse_day("2026-10-21").is_some());
        assert!(super::parse_day("2026-13-01").is_none());
        assert!(super::parse_day("not-a-date").is_none());
        assert!(super::parse_day("").is_none());
        assert!(super::parse_day("2026-1-1").is_none());
    }

    /// 查询结果 wire 形状:{ days: [...] }(内层 snake_case 上行已钉)。
    #[test]
    fn query_result_wraps_days_key() {
        let result = super::UsageStatsQueryResult { days: vec![] };
        let v = serde_json::to_value(&result).unwrap();
        assert!(v.get("days").is_some());
        assert_eq!(v["days"], serde_json::json!([]));
    }

    /// 默认窗口锚 tripwire(2026-10-22 PR #123 review B1):日文件按事件
    /// ts(UTC)切日,默认窗口锚必须同口径用 UTC 日期——UTC 负时区用户本地
    /// 晚间(UTC 已跨日)的用量落进「明天」的日文件,锚用本地日期会被默认
    /// 窗口排除。本测试注入 today,锁定缺省窗口 = [today - 89 天, today],
    /// 锚值由命令侧传 `chrono::Utc::now().date_naive()`。
    #[test]
    fn default_window_anchors_on_injected_utc_today() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 22).unwrap();
        let (from, to) = super::default_window(None, None, today);
        assert_eq!(to, today);
        assert_eq!(from, today - chrono::Duration::days(89));
        // 非法输入回落到同一个缺省窗口。
        let (from2, to2) = super::default_window(Some("garbage"), Some("garbage"), today);
        assert_eq!((from2, to2), (from, to));
        // 显式 from / to 照常生效。
        let (from3, to3) = super::default_window(Some("2026-10-01"), Some("2026-10-20"), today);
        assert_eq!(from3, chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap());
        assert_eq!(to3, chrono::NaiveDate::from_ymd_opt(2026, 10, 20).unwrap());
    }

    /// 2026-10-22 #123:窗口起点用 `checked_sub_days`,下溢饱和到
    /// `NaiveDate::MIN` —— 不是 panic,也不是回落到别的窗口。
    #[test]
    fn default_window_start_saturates_instead_of_panicking() {
        assert_eq!(
            super::default_window_start(chrono::NaiveDate::MIN),
            chrono::NaiveDate::MIN,
            "下溢必须饱和到最小日期"
        );
        // 正常日期照旧是 to - 89 天(与缺省窗口断言同口径)。
        let today = chrono::NaiveDate::from_ymd_opt(2026, 10, 22).unwrap();
        assert_eq!(
            super::default_window_start(today),
            today - chrono::Duration::days(89)
        );
        // 前端能传的远古 to(10 字符形态下界 `0000-01-01`)不得 panic。
        let (from, to) = super::default_window(None, Some("0000-01-01"), today);
        assert_eq!(to, chrono::NaiveDate::from_ymd_opt(0, 1, 1).unwrap());
        assert_eq!(from, to - chrono::Duration::days(89));
    }
}
