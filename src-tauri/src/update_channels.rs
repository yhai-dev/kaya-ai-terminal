// 预发布版本闭集、更新通道与官网分通道 endpoint 唯一领域模块。
//
// 契约见 docs/superpowers/specs/2026-11-26-prerelease-channels-design.md §2–§4：
// - 构建版本仅允许 X.Y.Z / X.Y.Z-alpha.N / X.Y.Z-beta.N / X.Y.Z-rc.N（N >= 1，无前导零、
//   无 build metadata、无大写标签）；
// - 更新通道只有 stable / beta / alpha，RC 通过 beta 通道交付；
// - Stable 永久沿用 /api/kaya/desktop/latest 与 /downloads/kaya/latest.json，
//   保证旧客户端与未上线新路径时的兼容；
// - URL 只从 Region + UpdateChannel 生成，IPC 绝不接受前端传入 URL。

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

use crate::auth_region::{website_base, Region};

/// 用户更新通道偏好 —— wire 为 snake_case（stable | beta | alpha）。
/// RC 通过 Beta 通道交付，不新增第四条通道。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateChannel {
    Stable,
    Beta,
    Alpha,
}

/// 构建版本所属发布阶段 —— 由严格闭集版本号推导，不得与 UpdateChannel 混用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseStage {
    Stable,
    Alpha,
    Beta,
    Rc,
}

impl UpdateChannel {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
            Self::Alpha => "alpha",
        }
    }

    /// 通道阶段准入表（设计 §2.2）：
    /// - stable: 仅 Stable
    /// - beta:   Beta、RC、Stable
    /// - alpha:  Alpha、Beta、RC、Stable
    pub(crate) const fn allows(self, stage: ReleaseStage) -> bool {
        match self {
            Self::Stable => matches!(stage, ReleaseStage::Stable),
            Self::Beta => matches!(
                stage,
                ReleaseStage::Stable | ReleaseStage::Beta | ReleaseStage::Rc
            ),
            Self::Alpha => true,
        }
    }
}

impl ReleaseStage {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Alpha => "alpha",
            Self::Beta => "beta",
            Self::Rc => "rc",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedVersion {
    pub version: semver::Version,
    pub stage: ReleaseStage,
}

/// 解析闭集版本号并推导阶段。
///
/// 兼容现有官网清单可带一个前导小写 `v`（如 `"v3.4.0"`），但拒绝大写 `V`、
/// 重复 `vv`、空白、前导零、build metadata、`alpha.0` 等任何闭集外形态。
/// 规范化结果一律使用 `parsed.version.to_string()`。
pub(crate) fn parse_version(value: &str) -> Result<ParsedVersion, String> {
    let raw = value.strip_prefix('v').unwrap_or(value);
    let version =
        semver::Version::parse(raw).map_err(|_| format!("invalid release version: {value:?}"))?;
    if !version.build.is_empty() {
        return Err(format!(
            "release version must not carry build metadata: {value:?}"
        ));
    }
    let stage = if version.pre.is_empty() {
        ReleaseStage::Stable
    } else {
        let mut parts = version.pre.as_str().split('.');
        let label = parts.next();
        let number = parts.next();
        let extra = parts.next();
        if extra.is_some() {
            return Err(format!("invalid prerelease version: {value:?}"));
        }
        let stage = match label {
            Some("alpha") => ReleaseStage::Alpha,
            Some("beta") => ReleaseStage::Beta,
            Some("rc") => ReleaseStage::Rc,
            _ => return Err(format!("unsupported prerelease stage: {value:?}")),
        };
        let Some(num) = number else {
            return Err(format!("missing prerelease number: {value:?}"));
        };
        if num.is_empty() || num.starts_with('0') || !num.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid prerelease number: {value:?}"));
        }
        stage
    };
    Ok(ParsedVersion { version, stage })
}

/// 严格按闭集规则与 SemVer 2.0 比较 `current` 与 `latest`，返回 `current.cmp(&latest)`：
/// - `Ordering::Less`：`current < latest`（存在更新版本）
/// - `Ordering::Equal`：`current == latest`（版本一致）
/// - `Ordering::Greater`：`current > latest`（当前版本高于通道最新，等待通道追平）
pub(crate) fn compare_versions(current: &str, latest: &str) -> Result<Ordering, String> {
    let cur = parse_version(current)?;
    let lat = parse_version(latest)?;
    Ok(cur.version.cmp(&lat.version))
}

/// latest 严格大于 current 时返回 true；任一版本不合法保守返回 false。
#[cfg(test)]
pub(crate) fn is_newer_version(current: &str, latest: &str) -> bool {
    compare_versions(current, latest) == Ok(Ordering::Less)
}

/// 官网更新检查清单 URL —— 仅由 Region + UpdateChannel 生成。
/// Stable 永久沿用 `/api/kaya/desktop/latest`，不依赖新的 `/stable` 路径。
/// staging 固定为 false（与历史行为一致）。
pub(crate) fn check_url(region: Region, channel: UpdateChannel) -> String {
    let base = website_base(region, false);
    match channel {
        UpdateChannel::Stable => format!("{base}/api/kaya/desktop/latest"),
        UpdateChannel::Beta => format!("{base}/api/kaya/desktop/beta/latest"),
        UpdateChannel::Alpha => format!("{base}/api/kaya/desktop/alpha/latest"),
    }
}

/// 官网 Tauri updater 清单 URL —— 仅由 Region + UpdateChannel 生成。
/// Stable 永久沿用 `/downloads/kaya/latest.json`。
pub(crate) fn updater_url(region: Region, channel: UpdateChannel) -> String {
    let base = website_base(region, false);
    match channel {
        UpdateChannel::Stable => format!("{base}/downloads/kaya/latest.json"),
        UpdateChannel::Beta => format!("{base}/downloads/kaya/beta/latest.json"),
        UpdateChannel::Alpha => format!("{base}/downloads/kaya/alpha/latest.json"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_and_is_newer_version() {
        assert!(is_newer_version("3.4.0-alpha.2", "3.4.0-alpha.10"));
        assert!(is_newer_version("3.4.0-alpha.10", "3.4.0-beta.1"));
        assert!(is_newer_version("3.4.0-beta.1", "3.4.0-rc.1"));
        assert!(is_newer_version("3.4.0-rc.1", "3.4.0"));
        assert!(is_newer_version("3.3.6", "3.4.0-alpha.1"));
        assert!(is_newer_version("3.3.6", "4.0.0-alpha.1"));
        assert!(is_newer_version("3.3.6", "v3.3.7"));

        assert!(!is_newer_version("3.4.0", "3.4.0"));
        assert!(!is_newer_version("3.4.0", "v3.4.0"));
        assert!(!is_newer_version("3.5.0-alpha.1", "3.4.0"));
        assert!(!is_newer_version("3.4.0", "3.4.0-rc.1"));
        assert!(!is_newer_version("3.4.0-alpha.10", "3.4.0-alpha.2"));
        assert!(!is_newer_version("3.4.0", "3.4.0-alpha.0"));

        assert_eq!(
            compare_versions("3.5.0-alpha.1", "3.4.0"),
            Ok(Ordering::Greater)
        );
        assert_eq!(compare_versions("3.4.0-rc.1", "3.4.0"), Ok(Ordering::Less));
        assert_eq!(
            compare_versions("v3.4.0-beta.2", "3.4.0-beta.2"),
            Ok(Ordering::Equal)
        );
    }

    #[test]
    fn parse_version_normalizes_and_derives_stage() {
        let cases = [
            ("3.4.0", "3.4.0", ReleaseStage::Stable),
            ("v3.4.0", "3.4.0", ReleaseStage::Stable),
            ("0.0.1", "0.0.1", ReleaseStage::Stable),
            ("3.4.0-alpha.1", "3.4.0-alpha.1", ReleaseStage::Alpha),
            ("v3.4.0-alpha.10", "3.4.0-alpha.10", ReleaseStage::Alpha),
            ("3.4.0-beta.2", "3.4.0-beta.2", ReleaseStage::Beta),
            ("v3.4.0-rc.1", "3.4.0-rc.1", ReleaseStage::Rc),
        ];
        for (input, normalized, expected_stage) in cases {
            let parsed = parse_version(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(parsed.version.to_string(), normalized, "input={input}");
            assert_eq!(parsed.stage, expected_stage, "input={input}");
        }
    }

    #[test]
    fn parse_version_rejects_outside_closed_set() {
        for bad in [
            "",
            "3.4",
            "3.4.0.1",
            "03.4.0",
            "3.04.0",
            "3.4.00",
            "V3.4.0",
            "vv3.4.0",
            " 3.4.0",
            "3.4.0 ",
            "3.4.0-alpha",
            "3.4.0-alpha.0",
            "3.4.0-beta.0",
            "3.4.0-rc.0",
            "3.4.0-rc.01",
            "3.4.0-preview.1",
            "3.4.0-RC.1",
            "3.4.0-ALPHA.1",
            "3.4.0-alpha.1.2",
            "3.4.0-rc.1+build.1",
            "3.4.0+build",
            "not-a-version",
        ] {
            assert!(
                parse_version(bad).is_err(),
                "must reject invalid version {bad:?}"
            );
        }
    }

    #[test]
    fn channel_stage_admission_matrix() {
        assert!(UpdateChannel::Stable.allows(ReleaseStage::Stable));
        assert!(!UpdateChannel::Stable.allows(ReleaseStage::Rc));
        assert!(!UpdateChannel::Stable.allows(ReleaseStage::Beta));
        assert!(!UpdateChannel::Stable.allows(ReleaseStage::Alpha));

        assert!(UpdateChannel::Beta.allows(ReleaseStage::Stable));
        assert!(UpdateChannel::Beta.allows(ReleaseStage::Rc));
        assert!(UpdateChannel::Beta.allows(ReleaseStage::Beta));
        assert!(!UpdateChannel::Beta.allows(ReleaseStage::Alpha));

        assert!(UpdateChannel::Alpha.allows(ReleaseStage::Stable));
        assert!(UpdateChannel::Alpha.allows(ReleaseStage::Rc));
        assert!(UpdateChannel::Alpha.allows(ReleaseStage::Beta));
        assert!(UpdateChannel::Alpha.allows(ReleaseStage::Alpha));
    }

    #[test]
    fn endpoints_preserve_legacy_stable_and_isolate_regions() {
        assert_eq!(
            check_url(Region::Cn, UpdateChannel::Stable),
            "https://www.yunhouai.com/api/kaya/desktop/latest"
        );
        assert_eq!(
            check_url(Region::Cn, UpdateChannel::Beta),
            "https://www.yunhouai.com/api/kaya/desktop/beta/latest"
        );
        assert_eq!(
            check_url(Region::Cn, UpdateChannel::Alpha),
            "https://www.yunhouai.com/api/kaya/desktop/alpha/latest"
        );

        assert_eq!(
            check_url(Region::Intl, UpdateChannel::Stable),
            "https://yhai.dev/api/kaya/desktop/latest"
        );
        assert_eq!(
            check_url(Region::Intl, UpdateChannel::Beta),
            "https://yhai.dev/api/kaya/desktop/beta/latest"
        );
        assert_eq!(
            check_url(Region::Intl, UpdateChannel::Alpha),
            "https://yhai.dev/api/kaya/desktop/alpha/latest"
        );

        assert_eq!(
            updater_url(Region::Cn, UpdateChannel::Stable),
            "https://www.yunhouai.com/downloads/kaya/latest.json"
        );
        assert_eq!(
            updater_url(Region::Cn, UpdateChannel::Beta),
            "https://www.yunhouai.com/downloads/kaya/beta/latest.json"
        );
        assert_eq!(
            updater_url(Region::Cn, UpdateChannel::Alpha),
            "https://www.yunhouai.com/downloads/kaya/alpha/latest.json"
        );

        assert_eq!(
            updater_url(Region::Intl, UpdateChannel::Stable),
            "https://yhai.dev/downloads/kaya/latest.json"
        );
        assert_eq!(
            updater_url(Region::Intl, UpdateChannel::Beta),
            "https://yhai.dev/downloads/kaya/beta/latest.json"
        );
        assert_eq!(
            updater_url(Region::Intl, UpdateChannel::Alpha),
            "https://yhai.dev/downloads/kaya/alpha/latest.json"
        );
    }

    #[test]
    fn wire_format_round_trip_and_rejects_unknown_channel() {
        for (channel, expected) in [
            (UpdateChannel::Stable, "\"stable\""),
            (UpdateChannel::Beta, "\"beta\""),
            (UpdateChannel::Alpha, "\"alpha\""),
        ] {
            let json = serde_json::to_string(&channel).expect("serialize channel");
            assert_eq!(json, expected);
            let parsed: UpdateChannel = serde_json::from_str(&json).expect("deserialize channel");
            assert_eq!(parsed, channel);
        }
        for bad in ["\"rc\"", "\"nightly\"", "\"Stable\"", "\"\""] {
            assert!(
                serde_json::from_str::<UpdateChannel>(bad).is_err(),
                "must reject unknown channel {bad}"
            );
        }
        for (stage, expected) in [
            (ReleaseStage::Stable, "\"stable\""),
            (ReleaseStage::Alpha, "\"alpha\""),
            (ReleaseStage::Beta, "\"beta\""),
            (ReleaseStage::Rc, "\"rc\""),
        ] {
            assert_eq!(serde_json::to_string(&stage).unwrap(), expected);
        }
    }
}
