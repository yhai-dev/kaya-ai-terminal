//! 原生验证只走全临时HOME/配置白名单/OS sandbox入口。
//! 手动运行：KAYA_LIVE_AGENT_TESTS=1 cargo test -p kaya --lib
//! live_isolated_native_evidence -- --ignored --nocapture
//! 缺少可验证隔离时失败且零CLI启动；绝不回退用户凭据或真实配置。
//! 安装元数据不等于隔离CLI版本，启动/送键不等于字段生效。
//!
//! 报告口径：每个 agent 都必须显式声明 field_effect = "not_proven"，
//! 且 field_evidence 为空 —— 通用启动探测只提供交互/样式帧/证据容器，
//! 不执行也不声称任何字段已生效或 session-only。
//!
//! **读屏对照矩阵（2026-11-25，Task 6）不在本基座内自动执行**。报告若
//! 携带可选的 `screen_observation` 段，`validate_screen_observation_section`
//! 只接受「完整闭集证据」或「明确未测」：段缺席 = 未测（不是 proven），
//! 缺维 / 缺场景 / 零样本 / `wrong_pane > 0`、以及把未测的中断写成数字 0
//! 都会被拒。验证记录必须写 `sample_count=0 / not_measured`，不得由本基座
//! 推断准确率。
//!
//! **Kimi Permission 是唯一的例外**：它有独立的 `kimi_permission` 段，
//! 里面是真实的三实例验收（A 改 / B 不变 / C 默认不变 / 配置无未声明
//! 写入）。那段只有在四条证据齐全时才允许 `field_effect = "proven"`；
//! 通用段仍然恒为 `not_proven`。
//!
//! **Codex 模型**同样有独立的 `codex_model` 段(2026-11-06,隔离环境
//! codex-cli 0.166.0):A 改 / **并发** B 不变 / C 默认不变 / 配置无未声明
//! 写入,外加 codex 自己写出的 `for this session only` 转写,以及 picker
//! 兜底的真实帧证据(目标行带完整行锚点与 `(current)`,且这一行是**本次
//! 新产生**的)。六条齐全才允许 `proven`。
//!
//! **Codex 思考强度**有独立的 `codex_thinking` 段(2026-11-06,同一隔离
//! 环境):A 改成目标档位且**模型没变** / **并发** B 不变 / C 默认不变 /
//! 配置无未声明写入(含**全局默认档位**写入)/ codex 自己写出的
//! `for this session only` 转写。七条齐全才允许 `proven`。

/// `codex_thinking` 段的**目标集合闸**。
///
/// live 证据必须逐个覆盖 donor 暴露的**每一个**档位
/// (`supported_reasoning_levels`)—— 只验一个档位不构成「该字段在当前
/// donor 上可用」的证据。返回 (donor 档位, 已覆盖档位)。
///
/// 另有一道交叉检查:覆盖到的每个档位都必须落在**数据层闭集**里 ——
/// 否则用户在 UI 上根本选不到它,live 证据证明不了用户能用的那条路径。
fn codex_thinking_coverage(
    section: &serde_json::Value,
) -> Result<(Vec<String>, Vec<String>), String> {
    let supported: Vec<String> = section
        .get("supported_levels")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if supported.is_empty() {
        return Err("codex_thinking must report the donor's supported levels".to_string());
    }
    let covered: Vec<String> = section
        .get("targets")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("target").and_then(|value| value.as_str()))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut expected = supported.clone();
    let mut actual = covered.clone();
    expected.sort();
    actual.sort();
    if expected != actual {
        return Err(
            "codex_thinking must cover every donor-supported effort level exactly once".to_string(),
        );
    }
    let closed: Vec<String> = kaya_core::agents::runtime_config::runtime_field_options("codex")
        .map(|options| {
            options
                .thinking
                .iter()
                .map(|value| value.to_string())
                .collect()
        })
        .unwrap_or_default();
    for level in &supported {
        if !closed.contains(level) {
            return Err(format!(
                "codex_thinking covered level {level} must be selectable in the closed set"
            ));
        }
    }
    Ok((supported, covered))
}

/// Task 6:实时报告里的读屏对照矩阵只能「完整测得」或「明确未测」——
/// 缺段只表示未测,绝不构成 proven;缺样本、缺维、缺场景或把未测的
/// `missed_interrupt` 写成数字 0 都不构成证明。
///
/// harness 现有顶层键(`isolation` / `agents` / `field_effect` / 各字段段)
/// 不受影响:本段是**可选**键,缺席 = `NotMeasured`。约定形状:
///
/// ```json
/// { "field_effect": "proven" | "not_proven",
///   "dimensions": {
///     "versions":     {"measured": true, "sample_count": 8,
///                      "versions": ["0.166.0", "9.9.9"]},
///     "widths":       {"measured": true, "sample_count": 6,
///                      "widths": [24, 40, 53, 80, 120, 200]},
///     "screen_modes": {"measured": true, "sample_count": 2,
///                      "modes": ["inline", "alt_screen"]},
///     "scenarios":    {"measured": true, "sample_count": 12,
///                      "scenarios": ["idle", "...", "two_instances"]},
///     "interrupt":    {"measured": true, "sample_count": 4}
///   },
///   "metrics": {
///     "false_idle":      {"value": 0, "measured": true, "sample_count": 211},
///     "missed_wait":     {"value": 0, "measured": true, "sample_count": 211},
///     "false_wait":      {"value": 0, "measured": true, "sample_count": 211},
///     "missed_interrupt":{"value": 0, "measured": true, "sample_count": 4},
///     "wrong_pane":      {"value": 0, "measured": true, "sample_count": 211}
///   } }
/// ```
///
/// `proven` 要求五个维度全部存在、measured 且样本 > 0;versions 至少两个
/// 不同版本;widths / modes / scenarios 恰好覆盖闭集;interrupt 维度与
/// `missed_interrupt` 指标都必须有实际样本。`not_proven` 允许部分 / 缺失
/// 维度与指标,但任何 `measured=true` 都必须有样本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenObservationMeasurement {
    NotMeasured,
    Measured { proven: bool },
}

const SCREEN_DIMENSIONS: &[&str] = &[
    "versions",
    "widths",
    "screen_modes",
    "scenarios",
    "interrupt",
];
const SCREEN_WIDTHS: &[u64] = &[24, 40, 53, 80, 120, 200];
const SCREEN_MODES: &[&str] = &["inline", "alt_screen"];
const SCREEN_SCENARIOS: &[&str] = &[
    "idle",
    "waiting",
    "working_static",
    "spinner",
    "brief_permission",
    "auto_resolve",
    "consecutive_permissions",
    "stop_continue",
    "queued_input",
    "user_interrupt",
    "resize",
    "two_instances",
];
const SCREEN_METRICS: &[&str] = &[
    "false_idle",
    "missed_wait",
    "false_wait",
    "missed_interrupt",
    "wrong_pane",
];

fn screen_measurement(entry: &serde_json::Value, subject: &str) -> Result<(bool, u64), String> {
    let measured = entry
        .get("measured")
        .and_then(|value| value.as_bool())
        .ok_or_else(|| format!("screen_observation '{subject}' must declare measured"))?;
    let samples = entry
        .get("sample_count")
        .and_then(|value| value.as_u64())
        .ok_or_else(|| format!("screen_observation '{subject}' must carry sample_count"))?;
    if measured && samples == 0 {
        return Err(format!(
            "screen_observation '{subject}' cannot be measured with zero samples"
        ));
    }
    Ok((measured, samples))
}

fn screen_dimension_strings(
    dimension: &serde_json::Value,
    key: &str,
    closed: &[&str],
) -> Result<Vec<String>, String> {
    let values = dimension
        .get(key)
        .and_then(|value| value.as_array())
        .ok_or_else(|| format!("screen_observation dimension must carry '{key}'"))?;
    let mut out = Vec::new();
    for value in values {
        let text = value
            .as_str()
            .ok_or_else(|| format!("screen_observation '{key}' entries must be strings"))?;
        if text.trim().is_empty() {
            return Err(format!(
                "screen_observation '{key}' entries must not be empty"
            ));
        }
        if !closed.is_empty() && !closed.contains(&text) {
            return Err(format!(
                "screen_observation '{key}' contains unknown value {text}"
            ));
        }
        out.push(text.to_string());
    }
    Ok(out)
}

fn screen_dimension_widths(dimension: &serde_json::Value) -> Result<Vec<u64>, String> {
    let values = dimension
        .get("widths")
        .and_then(|value| value.as_array())
        .ok_or("screen_observation dimension must carry 'widths'")?;
    let mut out = Vec::new();
    for value in values {
        let width = value
            .as_u64()
            .ok_or("screen_observation 'widths' entries must be numbers")?;
        if !SCREEN_WIDTHS.contains(&width) {
            return Err(format!(
                "screen_observation 'widths' contains unknown value {width}"
            ));
        }
        out.push(width);
    }
    Ok(out)
}

fn validate_screen_observation_section(
    section: Option<&serde_json::Value>,
) -> Result<ScreenObservationMeasurement, String> {
    let Some(section) = section else {
        // 段缺席只表示未测,不能据此生成任何 proven 结论。
        return Ok(ScreenObservationMeasurement::NotMeasured);
    };
    let effect = section
        .get("field_effect")
        .and_then(|value| value.as_str())
        .ok_or("screen_observation must declare field_effect")?;
    if effect != "proven" && effect != "not_proven" {
        return Err("screen_observation field_effect must be proven/not_proven".to_string());
    }
    let proven = effect == "proven";
    let dimensions = section.get("dimensions");
    if let Some(dimensions) = dimensions {
        let dimensions = dimensions
            .as_object()
            .ok_or("screen_observation dimensions must be an object")?;
        for (name, dimension) in dimensions {
            if !SCREEN_DIMENSIONS.contains(&name.as_str()) {
                return Err(format!(
                    "screen_observation contains unknown dimension '{name}'"
                ));
            }
            let (measured, samples) = screen_measurement(dimension, name)?;
            if proven && (!measured || samples == 0) {
                return Err(format!(
                    "a proven screen_observation matrix must measure every dimension ({name})"
                ));
            }
            match name.as_str() {
                "versions" => {
                    if measured || proven {
                        let versions = screen_dimension_strings(dimension, "versions", &[])?;
                        if versions.is_empty() {
                            return Err("screen_observation versions must not be empty".to_string());
                        }
                        let distinct: std::collections::BTreeSet<&str> =
                            versions.iter().map(String::as_str).collect();
                        if distinct.len() != versions.len() {
                            return Err("screen_observation versions must not repeat".to_string());
                        }
                        if proven && distinct.len() < 2 {
                            return Err(
                                "a proven screen_observation matrix needs registered and unregistered versions"
                                    .to_string(),
                            );
                        }
                    }
                }
                "widths" => {
                    if measured || proven {
                        let widths = screen_dimension_widths(dimension)?;
                        let distinct: std::collections::BTreeSet<u64> =
                            widths.iter().copied().collect();
                        if proven
                            && (distinct.len() != SCREEN_WIDTHS.len()
                                || !SCREEN_WIDTHS.iter().all(|width| distinct.contains(width)))
                        {
                            return Err(
                                "a proven screen_observation matrix must cover every width"
                                    .to_string(),
                            );
                        }
                    }
                }
                "screen_modes" => {
                    if measured || proven {
                        let modes = screen_dimension_strings(dimension, "modes", SCREEN_MODES)?;
                        let distinct: std::collections::BTreeSet<&str> =
                            modes.iter().map(String::as_str).collect();
                        if proven
                            && (distinct.len() != SCREEN_MODES.len()
                                || !SCREEN_MODES.iter().all(|mode| distinct.contains(mode)))
                        {
                            return Err(
                                "a proven screen_observation matrix must cover inline and alt_screen"
                                    .to_string(),
                            );
                        }
                    }
                }
                "scenarios" => {
                    if measured || proven {
                        let scenarios =
                            screen_dimension_strings(dimension, "scenarios", SCREEN_SCENARIOS)?;
                        let distinct: std::collections::BTreeSet<&str> =
                            scenarios.iter().map(String::as_str).collect();
                        if proven
                            && (distinct.len() != SCREEN_SCENARIOS.len()
                                || !SCREEN_SCENARIOS
                                    .iter()
                                    .all(|scenario| distinct.contains(scenario)))
                        {
                            return Err(
                                "a proven screen_observation matrix must cover every scenario"
                                    .to_string(),
                            );
                        }
                    }
                }
                // proven 的实测性由上面的通用检查保证;指标侧的
                // missed_interrupt 还必须在 metrics 中带实际样本。
                "interrupt" => {}
                _ => unreachable!("dimension name validated against the closed set"),
            }
        }
        if proven {
            for required in SCREEN_DIMENSIONS {
                if !dimensions.contains_key(*required) {
                    return Err(format!(
                        "a proven screen_observation matrix must declare dimension '{required}'"
                    ));
                }
            }
        }
    } else if proven {
        return Err(
            "a proven screen_observation matrix must declare every closed-set dimension"
                .to_string(),
        );
    }
    if let Some(metrics) = section.get("metrics") {
        let metrics = metrics
            .as_object()
            .ok_or("screen_observation metrics must be an object")?;
        for (key, entry) in metrics {
            if !SCREEN_METRICS.contains(&key.as_str()) {
                return Err(format!(
                    "screen_observation contains unknown metric '{key}'"
                ));
            }
            let (measured, samples) = screen_measurement(entry, key)?;
            if measured {
                // 0 是有意义的数值,但只有带实际样本时才算测得;未测时用
                // `"value": null` + `"measured": false`,不能写 0。
                if entry
                    .get("value")
                    .and_then(|value| value.as_u64())
                    .is_none()
                {
                    return Err(format!(
                        "measured screen_observation metric {key} must carry a numeric value"
                    ));
                }
            }
            if proven {
                if !measured || samples == 0 {
                    return Err(format!(
                        "a proven screen_observation matrix must measure every metric ({key})"
                    ));
                }
                if key == "wrong_pane"
                    && entry.get("value").and_then(|value| value.as_u64()) != Some(0)
                {
                    return Err(
                        "a proven screen_observation matrix must have wrong_pane == 0".to_string(),
                    );
                }
                if key == "missed_interrupt" {
                    let interrupt_measured = dimensions
                        .and_then(|value| value.get("interrupt"))
                        .map(|dimension| screen_measurement(dimension, "interrupt"))
                        .transpose()?
                        .is_some_and(|(measured, samples)| measured && samples > 0);
                    if !interrupt_measured {
                        return Err(
                            "missed_interrupt cannot be proven without measured interrupt samples"
                                .to_string(),
                        );
                    }
                }
            }
        }
        if proven {
            for required in SCREEN_METRICS {
                if !metrics.contains_key(*required) {
                    return Err(format!(
                        "a proven screen_observation matrix must carry metric '{required}'"
                    ));
                }
            }
        }
    } else if proven {
        return Err("a proven screen_observation matrix must carry metrics".to_string());
    }
    Ok(ScreenObservationMeasurement::Measured { proven })
}

/// Task 6 回归:完整闭集证据才可通过;缺段 = 未测(不是 proven);缺维 /
/// 缺场景 / 零样本 / wrong_pane>0 / 未测 interrupt 一律拒绝。
#[test]
fn screen_observation_section_requires_complete_closed_set_evidence() {
    fn complete() -> serde_json::Value {
        serde_json::json!({
            "field_effect": "proven",
            "dimensions": {
                "versions": {"measured": true, "sample_count": 8,
                             "versions": ["0.166.0", "9.9.9"]},
                "widths": {"measured": true, "sample_count": 6,
                           "widths": [24, 40, 53, 80, 120, 200]},
                "screen_modes": {"measured": true, "sample_count": 2,
                                 "modes": ["inline", "alt_screen"]},
                "scenarios": {"measured": true, "sample_count": 12,
                              "scenarios": ["idle", "waiting", "working_static",
                                            "spinner", "brief_permission", "auto_resolve",
                                            "consecutive_permissions", "stop_continue",
                                            "queued_input", "user_interrupt", "resize",
                                            "two_instances"]},
                "interrupt": {"measured": true, "sample_count": 4}
            },
            "metrics": {
                "false_idle": {"value": 0, "measured": true, "sample_count": 211},
                "missed_wait": {"value": 0, "measured": true, "sample_count": 211},
                "false_wait": {"value": 0, "measured": true, "sample_count": 211},
                "missed_interrupt": {"value": 0, "measured": true, "sample_count": 4},
                "wrong_pane": {"value": 0, "measured": true, "sample_count": 211}
            }
        })
    }

    // 缺段 = NotMeasured;它不构成 proven。
    assert_eq!(
        validate_screen_observation_section(None),
        Ok(ScreenObservationMeasurement::NotMeasured)
    );
    assert_eq!(
        validate_screen_observation_section(Some(&complete())),
        Ok(ScreenObservationMeasurement::Measured { proven: true })
    );

    // 缺一个闭集维度 → proven 拒绝。
    let mut missing_dimension = complete();
    missing_dimension["dimensions"]
        .as_object_mut()
        .expect("dimensions")
        .remove("interrupt");
    assert!(validate_screen_observation_section(Some(&missing_dimension)).is_err());

    // 缺一个场景 → 拒绝。
    let mut missing_scenario = complete();
    missing_scenario["dimensions"]["scenarios"]["scenarios"] =
        serde_json::json!(["idle", "waiting", "working_static"]);
    assert!(validate_screen_observation_section(Some(&missing_scenario)).is_err());

    // 缺一个列宽 / 模式 / 版本 → 拒绝。
    let mut missing_width = complete();
    missing_width["dimensions"]["widths"]["widths"] = serde_json::json!([24, 40, 53, 80, 120]);
    assert!(validate_screen_observation_section(Some(&missing_width)).is_err());
    let mut single_mode = complete();
    single_mode["dimensions"]["screen_modes"]["modes"] = serde_json::json!(["inline"]);
    assert!(validate_screen_observation_section(Some(&single_mode)).is_err());
    let mut single_version = complete();
    single_version["dimensions"]["versions"]["versions"] = serde_json::json!(["0.166.0"]);
    assert!(validate_screen_observation_section(Some(&single_version)).is_err());

    // proven 的维度即使列全了闭集值,只要 measured=false 也不能算证明。
    let mut unmeasured_widths = complete();
    unmeasured_widths["dimensions"]["widths"] = serde_json::json!({
        "measured": false,
        "sample_count": 0,
        "widths": [24, 40, 53, 80, 120, 200]
    });
    assert!(validate_screen_observation_section(Some(&unmeasured_widths)).is_err());

    // 零样本却 measured → 拒绝(proven 与 not_proven 都一样)。
    let mut zero_sample = complete();
    zero_sample["dimensions"]["interrupt"]["sample_count"] = serde_json::json!(0);
    assert!(validate_screen_observation_section(Some(&zero_sample)).is_err());
    let mut zero_metric = complete();
    zero_metric["metrics"]["missed_wait"]["sample_count"] = serde_json::json!(0);
    assert!(validate_screen_observation_section(Some(&zero_metric)).is_err());

    // wrong_pane > 0 → 拒绝。
    let mut wrong_pane = complete();
    wrong_pane["metrics"]["wrong_pane"] = serde_json::json!({"value": 1, "measured": true,
                                                              "sample_count": 211});
    assert!(validate_screen_observation_section(Some(&wrong_pane)).is_err());

    // interrupt 未测时,`missed_interrupt` 的数字 0 不是证明。
    let mut interrupt_unmeasured = complete();
    interrupt_unmeasured["dimensions"]["interrupt"] =
        serde_json::json!({"measured": false, "sample_count": 0});
    interrupt_unmeasured["metrics"]["missed_interrupt"] =
        serde_json::json!({"value": 0, "measured": true, "sample_count": 4});
    assert!(validate_screen_observation_section(Some(&interrupt_unmeasured)).is_err());
    let mut interrupt_metric_unmeasured = complete();
    interrupt_metric_unmeasured["metrics"]["missed_interrupt"] =
        serde_json::json!({"value": null, "measured": false, "sample_count": 0});
    assert!(validate_screen_observation_section(Some(&interrupt_metric_unmeasured)).is_err());

    // not_proven 可以部分测量,但 measured 必须有样本;未测中断不是证明。
    let partial = serde_json::json!({
        "field_effect": "not_proven",
        "dimensions": {
            "widths": {"measured": true, "sample_count": 6,
                       "widths": [24, 40, 53, 80, 120, 200]},
            "interrupt": {"measured": false, "sample_count": 0}
        },
        "metrics": {
            "false_idle": {"value": 0, "measured": true, "sample_count": 211},
            "missed_interrupt": {"value": 0, "measured": false, "sample_count": 0}
        }
    });
    assert_eq!(
        validate_screen_observation_section(Some(&partial)),
        Ok(ScreenObservationMeasurement::Measured { proven: false })
    );
    let mut partial_zero = partial.clone();
    partial_zero["metrics"]["missed_interrupt"] =
        serde_json::json!({"value": 0, "measured": true, "sample_count": 0});
    assert!(validate_screen_observation_section(Some(&partial_zero)).is_err());

    // 未知维度 / 指标不是「未来兼容」:闭集之外一律拒绝。
    let mut unknown_dimension = complete();
    unknown_dimension["dimensions"]["future"] =
        serde_json::json!({"measured": true, "sample_count": 1});
    assert!(validate_screen_observation_section(Some(&unknown_dimension)).is_err());
}

/// 目标集合闸的回归:旧形态(只验一个档位、没有 `supported_levels`)与
/// 少档位的形态都必须被拒。
#[test]
fn codex_thinking_coverage_requires_the_complete_donor_level_set() {
    // 旧形态:只有 high、没有 supported_levels → 必须被拒。
    let old = serde_json::json!({
        "targets": [{"target": "high", "field_effect": "proven"}],
        "field_effect": "proven"
    });
    assert!(codex_thinking_coverage(&old).is_err());
    // 少一个档位 → 必须被拒。
    let partial = serde_json::json!({
        "supported_levels": ["low", "medium", "high", "xhigh"],
        "targets": [{"target": "high"}]
    });
    assert!(codex_thinking_coverage(&partial).is_err());
    // 完整覆盖 → 通过。
    let full = serde_json::json!({
        "supported_levels": ["low", "medium", "high", "xhigh"],
        "targets": [{"target": "low"}, {"target": "medium"},
                    {"target": "high"}, {"target": "xhigh"}]
    });
    assert!(codex_thinking_coverage(&full).is_ok());
    // 覆盖到闭集外的档位 → 必须被拒(用户在 UI 上选不到它)。
    let outside = serde_json::json!({
        "supported_levels": ["turbo"],
        "targets": [{"target": "turbo"}]
    });
    assert!(codex_thinking_coverage(&outside).is_err());
}

#[cfg(unix)]
fn python_script(name: &str, args: &[&str]) -> std::process::Output {
    let home = tempfile::tempdir().expect("isolated controller HOME");
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/agent_runtime")
        .join(name);
    // 控制器仅用PATH定位安装文件；不继承API keys/proxy/Python钩子。
    std::process::Command::new("/usr/bin/python3")
        .arg("-I")
        .arg("-B")
        .arg(script)
        .args(args)
        .env_clear()
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .current_dir(home.path())
        .output()
        .expect("run isolated native harness controller")
}

#[test]
#[cfg(unix)]
fn native_harness_isolation_contract() {
    let result = python_script("test_native_harness.py", &[]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
#[ignore = "requires explicit opt-in and a successfully verified macOS OS sandbox"]
#[cfg(unix)]
fn live_isolated_native_evidence() {
    assert_eq!(std::env::var("KAYA_LIVE_AGENT_TESTS").as_deref(), Ok("1"));
    let result = python_script("native_harness.py", &["--live"]);
    let stdout = String::from_utf8_lossy(&result.stdout);
    eprintln!("{}", stdout);
    assert!(
        result.status.success(),
        "OS isolation failed; no CLI/field validation claimed: {}\n{}",
        String::from_utf8_lossy(&result.stderr),
        stdout,
    );
    // 报告必须是可解析 JSON，并显式声明「没有任何字段被证明生效」。
    let report: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("live report is not valid JSON: {error}\n{stdout}"));
    // Task 6:读屏对照矩阵目前不在本基座内自动执行。报告若携带该段,
    // 必须「完整测得」或「明确未测」—— 缺段只是未测,缺样本 / 未测中断
    // 不得声明 proven。当前 harness 不产出该段,故真实四 CLI 读屏矩阵在
    // 验证记录里保持 not_measured。
    match validate_screen_observation_section(report.get("screen_observation")) {
        Ok(ScreenObservationMeasurement::NotMeasured) => {
            eprintln!("screen observation live matrix: not measured")
        }
        Ok(ScreenObservationMeasurement::Measured { proven }) => {
            eprintln!("screen observation live matrix measured: proven={proven}")
        }
        Err(error) => panic!("screen_observation evidence is dishonest: {error}\n{stdout}"),
    }
    assert_eq!(
        report.get("field_effect").and_then(|value| value.as_str()),
        Some("not_proven"),
        "live report must not claim any field effect: {stdout}"
    );
    assert_eq!(
        report
            .get("field_evidence")
            .and_then(|value| value.as_array())
            .map(|items| items.len()),
        Some(0),
        "live report must not carry field evidence entries: {stdout}"
    );
    if let Some(agents) = report.get("agents").and_then(|value| value.as_object()) {
        for (name, agent) in agents {
            assert_eq!(
                agent.get("field_effect").and_then(|value| value.as_str()),
                Some("not_proven"),
                "agent {name} must not claim any field effect: {stdout}"
            );
            assert_eq!(
                agent
                    .get("field_evidence")
                    .and_then(|value| value.as_array())
                    .map(|items| items.len()),
                Some(0),
                "agent {name} must not carry field evidence entries: {stdout}"
            );
        }
    }
    // Kimi 字段段(permission / thinking):三态语义必须自洽 ——
    // 「proven」只能在证据齐全时出现;任何一条缺失都必须退回
    // `not_proven`(不谎报)。
    for section_name in ["kimi_permission", "kimi_thinking"] {
        let Some(section) = report.get(section_name) else {
            continue;
        };
        let effect = section
            .get("field_effect")
            .and_then(|value| value.as_str())
            .unwrap_or("not_proven");
        assert!(
            effect == "proven" || effect == "not_proven",
            "{section_name} field_effect must be proven/not_proven: {stdout}"
        );
        let targets = section
            .get("targets")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        // 目标数量必须与该字段的闭集一致(少跑一个目标 = 证据不完整)。
        let expected = if section_name == "kimi_permission" {
            3
        } else {
            5
        };
        assert_eq!(
            targets.len(),
            expected,
            "{section_name} must cover every target of its closed set: {stdout}"
        );
        for target in &targets {
            let target_effect = target
                .get("field_effect")
                .and_then(|value| value.as_str())
                .unwrap_or("not_proven");
            if target_effect == "proven" {
                assert_eq!(
                    target.get("after").and_then(|value| value.as_str()),
                    target.get("target").and_then(|value| value.as_str()),
                    "a proven {section_name} target must equal the observed value: {stdout}"
                );
                // **并发**第二实例:A 操作之前 / 之后都要读到同一个值 ——
                // 「先后起停的两个实例」证明不了 session-only。
                assert_eq!(
                    target
                        .get("second_instance_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven {section_name} target must leave the concurrent second instance unchanged: {stdout}"
                );
                let before = target
                    .get("second_instance_before")
                    .and_then(|value| value.as_str());
                let after = target
                    .get("second_instance_after")
                    .and_then(|value| value.as_str());
                assert!(
                    before.is_some() && before == after,
                    "a proven {section_name} target must have two concurrent observations: {stdout}"
                );
                assert_eq!(
                    target
                        .get("fresh_default_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven {section_name} target must keep the fresh default unchanged: {stdout}"
                );
                // 配置证据:`config.toml` 逐字未变 + 稳定基线后的清单差异
                // 只落在白名单内 + 没有任何默认值写入。
                assert_eq!(
                    target
                        .get("config_toml_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven {section_name} target must not write the global default: {stdout}"
                );
                assert!(
                    target
                        .get("config_allowlist_violations")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven {section_name} target must have no undeclared config change: {stdout}"
                );
                assert!(
                    target
                        .get("default_writes")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven {section_name} target must have no default writes: {stdout}"
                );
            } else {
                assert_eq!(
                    target_effect, "not_proven",
                    "unproven {section_name} targets must stay not_proven: {stdout}"
                );
            }
        }
        // 段级结论必须与逐目标结论一致:有任何一个目标没通过,整段就
        // 不能声明 proven。
        let all_proven = targets.iter().all(|target| {
            target.get("field_effect").and_then(|value| value.as_str()) == Some("proven")
        });
        assert_eq!(
            effect == "proven",
            all_proven,
            "{section_name} section effect must match its targets: {stdout}"
        );
        // Plan 来源必须可观测,否则「Plan 时零按键」那道闸在生产上是盲的。
        if effect == "proven" && section_name == "kimi_permission" {
            assert_eq!(
                section
                    .get("plan_source")
                    .and_then(|value| value.get("plan_observable"))
                    .and_then(|value| value.as_bool()),
                Some(true),
                "a proven kimi_permission section must observe the plan source: {stdout}"
            );
        }
    }
    // OpenCode 模型段(样式焦点证据):四段验收 + 焦点/当前标记证据。
    //
    // OpenCode 的 `/models` 对话框把行焦点渲染成**背景色** —— 焦点证据
    // 只能来自样式帧。`proven` 必须同时满足:A 的新鲜状态栏读出**完整行
    // 锚点**、**并发** B 不变、全新默认实例仍是默认、配置无未声明写入,
    // 以及**当前模型标记落在目标行**。
    if let Some(section) = report.get("opencode_model") {
        let effect = section
            .get("field_effect")
            .and_then(|value| value.as_str())
            .unwrap_or("not_proven");
        assert!(
            effect == "proven" || effect == "not_proven",
            "opencode_model field_effect must be proven/not_proven: {stdout}"
        );
        let targets = section
            .get("targets")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            targets.len(),
            1,
            "opencode_model must cover its single model target: {stdout}"
        );
        for target in &targets {
            let target_effect = target
                .get("field_effect")
                .and_then(|value| value.as_str())
                .unwrap_or("not_proven");
            if target_effect == "proven" {
                let row_anchor = target
                    .get("anchor")
                    .and_then(|value| value.as_str())
                    .unwrap_or_default();
                assert!(
                    !row_anchor.is_empty(),
                    "a proven opencode_model target must carry the full row anchor: {stdout}"
                );
                let after = target.get("after").and_then(|value| value.as_str());
                assert!(
                    after.is_some_and(|value| value.contains(row_anchor)),
                    "a proven opencode_model target must show the full row anchor in the status bar: {stdout}"
                );
                // **并发**第二实例:A 操作之前 / 之后都要读到同一个模型。
                assert_eq!(
                    target
                        .get("second_instance_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model target must leave the concurrent second instance unchanged: {stdout}"
                );
                let before = target
                    .get("second_instance_before")
                    .and_then(|value| value.as_str());
                let after_b = target
                    .get("second_instance_after")
                    .and_then(|value| value.as_str());
                assert!(
                    before.is_some() && before == after_b,
                    "a proven opencode_model target must have two concurrent observations: {stdout}"
                );
                assert_eq!(
                    target
                        .get("fresh_default_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model target must keep the fresh default unchanged: {stdout}"
                );
                assert_eq!(
                    target
                        .get("opencode_json_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model target must not write the global default: {stdout}"
                );
                assert!(
                    target
                        .get("config_allowlist_violations")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven opencode_model target must have no undeclared config change: {stdout}"
                );
                assert!(
                    target
                        .get("default_writes")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven opencode_model target must have no default writes: {stdout}"
                );
                // 焦点证据:当前模型标记必须落在**目标行**(与焦点行分开判)。
                assert_eq!(
                    target
                        .get("current_marker_is_target")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model target must show the current marker on the target row: {stdout}"
                );
                // **任一轮的矛盾都阻止 proven**:段级重试只允许「没观测到 /
                // 实例没就绪 / 异常」,已观测到的矛盾(并发实例变了 / 配置被
                // 写 / 目标或当前项证据对不上)绝不能被下一轮覆盖。
                if let Some(attempts) = target.get("attempts").and_then(|value| value.as_array()) {
                    for attempt in attempts {
                        assert!(
                            attempt.get("contradiction").and_then(|value| value.as_str()).is_none(),
                            "a proven opencode_model target must have no contradiction in any attempt: {stdout}"
                        );
                    }
                }
                assert!(
                    target
                        .get("contradictions")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven opencode_model target must have an empty contradiction list: {stdout}"
                );
            } else {
                assert_eq!(
                    target_effect, "not_proven",
                    "unproven opencode_model targets must stay not_proven: {stdout}"
                );
            }
        }
        let all_proven = targets.iter().all(|target| {
            target.get("field_effect").and_then(|value| value.as_str()) == Some("proven")
        });
        assert_eq!(
            effect == "proven",
            all_proven,
            "opencode_model section effect must match its targets: {stdout}"
        );
    }
    // OpenCode 搜索兜底段:目标**不在可见区**时的真机证据。
    //
    // 搜索路径必须被真机证明过:输入真的落在搜索框里、过滤后目标行唯一
    // (搜索框那一行的回显被排除)、焦点落在目标行、且**只改 A**。
    if let Some(section) = report.get("opencode_model_search") {
        let effect = section
            .get("field_effect")
            .and_then(|value| value.as_str())
            .unwrap_or("not_proven");
        assert!(
            effect == "proven" || effect == "not_proven",
            "opencode_model_search field_effect must be proven/not_proven: {stdout}"
        );
        let targets = section
            .get("targets")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            targets.len(),
            1,
            "opencode_model_search must cover its single model target: {stdout}"
        );
        for target in &targets {
            let target_effect = target
                .get("field_effect")
                .and_then(|value| value.as_str())
                .unwrap_or("not_proven");
            if target_effect == "proven" {
                // 目标必须**真的**不在可见区(否则这条证据证明的不是搜索)。
                assert_eq!(
                    target
                        .get("target_visible_before_search")
                        .and_then(|value| value.as_bool()),
                    Some(false),
                    "a proven opencode_model_search target must have been off screen: {stdout}"
                );
                // 输入必须真的落在搜索框里。
                assert_eq!(
                    target
                        .get("search_input_landed")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model_search target must land the input in the search box: {stdout}"
                );
                // 搜索框那一行的回显必须被排除(否则目标行不唯一)。
                assert_eq!(
                    target
                        .get("search_echo_excluded")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model_search target must exclude the search echo: {stdout}"
                );
                assert_eq!(
                    target.get("search_used").and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model_search target must have used the search box: {stdout}"
                );
                // 只改 A:并发 B 不变、全新默认不变、配置无未声明写入。
                assert_eq!(
                    target
                        .get("second_instance_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model_search target must leave the concurrent second instance unchanged: {stdout}"
                );
                assert_eq!(
                    target
                        .get("fresh_default_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model_search target must keep the fresh default unchanged: {stdout}"
                );
                assert_eq!(
                    target
                        .get("opencode_json_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model_search target must not write the global default: {stdout}"
                );
                assert_eq!(
                    target
                        .get("current_marker_is_target")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_model_search target must show the current marker on the target row: {stdout}"
                );
            } else {
                assert_eq!(
                    target_effect, "not_proven",
                    "unproven opencode_model_search targets must stay not_proven: {stdout}"
                );
            }
        }
    }
    // Codex 模型段:同一套四段验收 + codex 自己写出的 session-only 转写。
    if let Some(section) = report.get("codex_model") {
        let effect = section
            .get("field_effect")
            .and_then(|value| value.as_str())
            .unwrap_or("not_proven");
        assert!(
            effect == "proven" || effect == "not_proven",
            "codex_model field_effect must be proven/not_proven: {stdout}"
        );
        let targets = section
            .get("targets")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            targets.len(),
            1,
            "codex_model must cover its single model target: {stdout}"
        );
        for target in &targets {
            let target_effect = target
                .get("field_effect")
                .and_then(|value| value.as_str())
                .unwrap_or("not_proven");
            if target_effect == "proven" {
                assert_eq!(
                    target.get("after").and_then(|value| value.as_str()),
                    target.get("target").and_then(|value| value.as_str()),
                    "a proven codex_model target must equal the observed model: {stdout}"
                );
                // **并发**第二实例:A 操作之前 / 之后都要读到同一个模型。
                assert_eq!(
                    target
                        .get("second_instance_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_model target must leave the concurrent second instance unchanged: {stdout}"
                );
                let before = target
                    .get("second_instance_before")
                    .and_then(|value| value.as_str());
                let after = target
                    .get("second_instance_after")
                    .and_then(|value| value.as_str());
                assert!(
                    before.is_some() && before == after,
                    "a proven codex_model target must have two concurrent observations: {stdout}"
                );
                assert_eq!(
                    target
                        .get("fresh_default_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_model target must keep the fresh default unchanged: {stdout}"
                );
                assert_eq!(
                    target
                        .get("config_toml_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_model target must not write the global default: {stdout}"
                );
                assert!(
                    target
                        .get("config_allowlist_violations")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven codex_model target must have no undeclared config change: {stdout}"
                );
                assert!(
                    target
                        .get("default_writes")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven codex_model target must have no default writes: {stdout}"
                );
                // codex 自己写出的「仅当前会话」转写。
                assert_eq!(
                    target
                        .get("session_only_notice")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_model target must carry codex's own session-only notice: {stdout}"
                );
                // picker 兜底也必须有真实帧证据:目标行带**完整行锚点**与
                // 当前标记,且这一行是**本次新产生**的(新鲜性闸)。
                assert_eq!(
                    target
                        .get("picker_anchor_present")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_model target must show the full row anchor in the picker: {stdout}"
                );
                assert_eq!(
                    target
                        .get("picker_current_present")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_model target must show the current marker on the picker row: {stdout}"
                );
                assert_eq!(
                    target
                        .get("picker_row_is_new")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_model target must read a freshly produced picker row: {stdout}"
                );
            } else {
                assert_eq!(
                    target_effect, "not_proven",
                    "unproven codex_model targets must stay not_proven: {stdout}"
                );
            }
        }
        let all_proven = targets.iter().all(|target| {
            target.get("field_effect").and_then(|value| value.as_str()) == Some("proven")
        });
        assert_eq!(
            effect == "proven",
            all_proven,
            "codex_model section effect must match its targets: {stdout}"
        );
    }

    // Codex 思考强度段:同一套四段验收 + **模型必须没变** + codex 自己
    // 写出的 session-only 转写。
    if let Some(section) = report.get("codex_thinking") {
        let effect = section
            .get("field_effect")
            .and_then(|value| value.as_str())
            .unwrap_or("not_proven");
        assert!(
            effect == "proven" || effect == "not_proven",
            "codex_thinking field_effect must be proven/not_proven: {stdout}"
        );
        let targets = section
            .get("targets")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        // **完整目标集合**:live 必须逐个覆盖 donor 暴露的**每一个**档位
        // (`supported_reasoning_levels`)—— 只验一个档位不构成「该字段
        // 在当前 donor 上可用」的证据。
        let (supported, covered) =
            codex_thinking_coverage(section).unwrap_or_else(|error| panic!("{error}: {stdout}"));
        assert_eq!(
            supported.len(),
            covered.len(),
            "codex_thinking must cover every donor-supported effort level exactly once: {stdout}"
        );
        for target in &targets {
            let target_effect = target
                .get("field_effect")
                .and_then(|value| value.as_str())
                .unwrap_or("not_proven");
            if target_effect == "proven" {
                assert_eq!(
                    target.get("after").and_then(|value| value.as_str()),
                    target.get("target").and_then(|value| value.as_str()),
                    "a proven codex_thinking target must equal the observed effort: {stdout}"
                );
                // 起点必须读到了(观测得到当前档位)。
                assert!(
                    target
                        .get("before")
                        .and_then(|value| value.as_str())
                        .is_some(),
                    "a proven codex_thinking target must record the starting effort: {stdout}"
                );
                // 「目标本来就是当前档位」的档位没有可观测的改动 —— 必须
                // 由**新渲染**的 `/status` 块证明(实测 codex 在这种情形下
                // 也写 session-only 转写),所以转写仍是硬要求。
                assert_eq!(
                    target
                        .get("session_only_notice")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_thinking target must carry codex's own session-only notice: {stdout}"
                );
                // **模型没变**:思考档位只改 effort。
                assert_eq!(
                    target
                        .get("model_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_thinking target must not change the model: {stdout}"
                );
                // **并发**第二实例:A 操作之前 / 之后都要读到同一个档位。
                assert_eq!(
                    target
                        .get("second_instance_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_thinking target must leave the concurrent second instance unchanged: {stdout}"
                );
                let second_before = target
                    .get("second_instance_before")
                    .and_then(|value| value.as_str());
                let second_after = target
                    .get("second_instance_after")
                    .and_then(|value| value.as_str());
                assert!(
                    second_before.is_some() && second_before == second_after,
                    "a proven codex_thinking target must have two concurrent observations: {stdout}"
                );
                assert_eq!(
                    target
                        .get("fresh_default_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_thinking target must keep the fresh default unchanged: {stdout}"
                );
                assert_eq!(
                    target
                        .get("config_toml_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_thinking target must not write the global default: {stdout}"
                );
                assert!(
                    target
                        .get("config_allowlist_violations")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven codex_thinking target must have no undeclared config change: {stdout}"
                );
                assert!(
                    target
                        .get("default_writes")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven codex_thinking target must have no default writes: {stdout}"
                );
                assert_eq!(
                    target
                        .get("session_only_notice")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_thinking target must carry codex's own session-only notice: {stdout}"
                );
            } else {
                assert_eq!(
                    target_effect, "not_proven",
                    "unproven codex_thinking targets must stay not_proven: {stdout}"
                );
            }
        }
        let all_proven = targets.iter().all(|target| {
            target.get("field_effect").and_then(|value| value.as_str()) == Some("proven")
        });
        assert_eq!(
            effect == "proven",
            all_proven,
            "codex_thinking section effect must match its targets: {stdout}"
        );
    }

    if let Some(section) = report.get("codex_permission") {
        let effect = section
            .get("field_effect")
            .and_then(|value| value.as_str())
            .unwrap_or("not_proven");
        assert!(
            effect == "proven" || effect == "not_proven",
            "codex_permission field_effect must be proven/not_proven: {stdout}"
        );
        let targets = section
            .get("targets")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        // **完整目标集合**:live 必须逐个覆盖闭集里的**每一个** preset
        // (`auto` / `read only`)—— 只验一个不构成「该字段可用」的证据。
        let closed: Vec<String> = kaya_core::agents::runtime_config::runtime_field_options("codex")
            .map(|options| {
                options
                    .permission
                    .iter()
                    .map(|value| value.to_string())
                    .collect()
            })
            .unwrap_or_default();
        let covered: Vec<String> = targets
            .iter()
            .filter_map(|target| target.get("target").and_then(|value| value.as_str()))
            .map(str::to_string)
            .collect();
        let mut expected = closed.clone();
        let mut actual = covered.clone();
        expected.sort();
        actual.sort();
        assert_eq!(
            expected, actual,
            "codex_permission must cover every closed-set preset exactly once: {stdout}"
        );
        for target in &targets {
            let target_effect = target
                .get("field_effect")
                .and_then(|value| value.as_str())
                .unwrap_or("not_proven");
            if target_effect == "proven" {
                // A 必须读出目标 preset 的权限值(逐字等于期望值)。
                let expected = target.get("expected").and_then(|value| value.as_str());
                assert!(
                    expected.is_some(),
                    "a proven codex_permission target must declare the expected permission value: {stdout}"
                );
                assert_eq!(
                    target.get("after").and_then(|value| value.as_str()),
                    expected,
                    "a proven codex_permission target must equal the observed permission: {stdout}"
                );
                // 起点必须读到了。
                assert!(
                    target
                        .get("before")
                        .and_then(|value| value.as_str())
                        .is_some(),
                    "a proven codex_permission target must record the starting permission: {stdout}"
                );
                // **往返**:切到另一个 preset 再切回来,两段都要有证据,
                // 且最后一段回到目标值。
                let round_trip = target
                    .get("round_trip")
                    .and_then(|value| value.as_array())
                    .cloned()
                    .unwrap_or_default();
                assert_eq!(
                    round_trip.len(),
                    2,
                    "a proven codex_permission target must round-trip through the other preset: {stdout}"
                );
                assert_eq!(
                    round_trip[1].as_str(),
                    expected,
                    "a proven codex_permission target must end the round trip on the target preset: {stdout}"
                );
                assert_ne!(
                    round_trip[0].as_str(),
                    expected,
                    "a proven codex_permission target must visit the other preset on the way: {stdout}"
                );
                // **并发**第二实例:A 操作之前 / 之后都要读到同一个值。
                assert_eq!(
                    target
                        .get("second_instance_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_permission target must leave the concurrent second instance unchanged: {stdout}"
                );
                let second_before = target
                    .get("second_instance_before")
                    .and_then(|value| value.as_str());
                let second_after = target
                    .get("second_instance_after")
                    .and_then(|value| value.as_str());
                assert!(
                    second_before.is_some() && second_before == second_after,
                    "a proven codex_permission target must have two concurrent observations: {stdout}"
                );
                assert_eq!(
                    target
                        .get("fresh_default_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_permission target must keep the fresh default unchanged: {stdout}"
                );
                assert_eq!(
                    target
                        .get("config_toml_unchanged")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_permission target must not write the global default: {stdout}"
                );
                assert!(
                    target
                        .get("config_allowlist_violations")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven codex_permission target must have no undeclared config change: {stdout}"
                );
                assert!(
                    target
                        .get("default_writes")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven codex_permission target must have no default writes: {stdout}"
                );
                assert!(
                    target
                        .get("permission_default_writes")
                        .and_then(|value| value.as_array())
                        .map(|items| items.is_empty())
                        .unwrap_or(false),
                    "a proven codex_permission target must have no global permission writes: {stdout}"
                );
                // picker 当前项证据:目标行必须带 `(current)`。
                assert_eq!(
                    target
                        .get("picker_current_present")
                        .and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven codex_permission target must show the current marker on the picker row: {stdout}"
                );
            } else {
                assert_eq!(
                    target_effect, "not_proven",
                    "unproven codex_permission targets must stay not_proven: {stdout}"
                );
            }
        }
        let all_proven = targets.iter().all(|target| {
            target.get("field_effect").and_then(|value| value.as_str()) == Some("proven")
        });
        assert_eq!(
            effect == "proven",
            all_proven,
            "codex_permission section effect must match its targets: {stdout}"
        );
    }

    if let Some(section) = report.get("opencode_thinking") {
        let effect = section
            .get("field_effect")
            .and_then(|value| value.as_str())
            .unwrap_or("not_proven");
        assert!(
            effect == "proven" || effect == "not_proven",
            "opencode_thinking field_effect must be proven/not_proven: {stdout}"
        );
        if effect == "proven" {
            for key in [
                "second_instance_unchanged",
                "fresh_default_unchanged",
                "same_home_new_default_restores_last_variant",
                "opencode_json_unchanged",
            ] {
                assert_eq!(
                    section.get(key).and_then(|value| value.as_bool()),
                    Some(true),
                    "a proven opencode_thinking section must satisfy {key}: {stdout}"
                );
            }
            for (sequence_key, after_key, target) in [
                ("transitions", "after_first_model", "xhigh"),
                ("second_model_transitions", "after_second_model", "low"),
            ] {
                let sequence = section
                    .get(sequence_key)
                    .and_then(|value| value.as_array())
                    .cloned()
                    .unwrap_or_default();
                assert!(
                    sequence.len() > 1 && sequence[1].as_str() == Some("high"),
                    "a proven opencode_thinking sequence must start at the explicit first variant: {stdout}"
                );
                assert_eq!(
                    section
                        .get(after_key)
                        .and_then(|value| value.get("thinking"))
                        .and_then(|value| value.as_str()),
                    Some(target),
                    "a proven opencode_thinking sequence must reach {target}: {stdout}"
                );
            }
            assert!(
                section
                    .get("config_allowlist_violations")
                    .and_then(|value| value.as_array())
                    .map(|items| items.is_empty())
                    .unwrap_or(false),
                "a proven opencode_thinking section must have no undeclared config change: {stdout}"
            );
            assert!(
                section
                    .get("errors")
                    .and_then(|value| value.as_array())
                    .map(|items| items.is_empty())
                    .unwrap_or(false),
                "a proven opencode_thinking section must not carry errors: {stdout}"
            );
        }
    }
}
