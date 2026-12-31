//! LiteLLM vision 蒸馏快照的 Rust 侧查表(2026-10-20 批次一):与
//! `src/lib/imageCapability.ts::litellmVisionLookup` **同一份 JSON、同一
//! 归一化口径**(trim + 小写;含 "/" 时额外试最后一个 "/" 后片段;精确
//! 匹配,不做子串匹配)。消费方:agent 投影的 vision 有效值(auto 三态
//! 查表)。改表只动 `src/lib/data/litellmVision.json` 一个文件。

/// 归一化精确查表:true/false 命中;查不到 → None(unknown,warn-but-allow,
/// 与 TS 同口径)。
pub(crate) fn litellm_vision_lookup(model_id: &str) -> Option<bool> {
    static TABLE: std::sync::OnceLock<std::collections::HashMap<String, bool>> =
        std::sync::OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let raw: serde_json::Value =
            serde_json::from_str(include_str!("../../src/lib/data/litellmVision.json"))
                .expect("litellmVision.json 是 tracked 受控文件");
        raw.get("models")
            .and_then(|m| m.as_object())
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_bool().map(|b| (k.clone(), b)))
                    .collect()
            })
            .unwrap_or_default()
    });
    let id = model_id.trim().to_lowercase();
    if id.is_empty() {
        return None;
    }
    if let Some(hit) = table.get(&id) {
        return Some(*hit);
    }
    id.rsplit_once('/')
        .and_then(|(_, seg)| table.get(seg).copied())
}

/// vision 三态 → 有效布尔:"on" 恒 true;"off" 恒 false;"auto" / 缺省查
/// LiteLLM 快照(查不到按 false —— agent 配置面 fail-safe:不声明 image_in
/// 只是不能发图,声明错了会 400)。
pub(crate) fn vision_effective_on(vision: Option<&str>, model_id: &str) -> bool {
    match vision.map(str::trim) {
        Some("on") => true,
        Some("off") => false,
        _ => litellm_vision_lookup(model_id) == Some(true),
    }
}

/// vision 三态 → 有效布尔,带**目录蒸馏**首查(2026-10-24 匹配收敛)。
///
/// 顺序与前端 `imageCapability::catalogVisionLookup` **必须一致**:
/// 用户声明(on/off) > 目录 `input_modalities`(models.dev `modalities.input`,
/// provider 级) > LiteLLM 跨供应商快照 > false。目录是编译期内嵌、随
/// 供应商更新的真实数据,比 LiteLLM 表更贴近「这个供应商部署的模型」;
/// 两者都查不到仍 fail-safe false。
pub(crate) fn vision_effective_with_catalog(
    vision: Option<&str>,
    model_id: &str,
    catalog: Option<&'static kaya_core::catalog::CatalogProvider>,
) -> bool {
    // auto / 缺省才查目录;显式 on/off 的语义由 `vision_effective_on` 单点持有。
    if matches!(vision.map(str::trim), None | Some("auto")) {
        if let Some(cp) = catalog {
            let modalities = cp.input_modalities_for_model(model_id);
            if !modalities.is_empty() {
                return modalities.iter().any(|m| m == "image");
            }
        }
    }
    vision_effective_on(vision, model_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 查表命中 true(表内 id 大小写 / 空白不敏感)。
    #[test]
    fn lookup_hits_true() {
        assert_eq!(litellm_vision_lookup("gpt-4o"), Some(true));
        assert_eq!(litellm_vision_lookup("  GPT-4O  "), Some(true));
    }

    /// 纯文本模型命中 false —— 与 TS 同口径「查得到就以表为准」。
    #[test]
    fn lookup_hits_false() {
        assert_eq!(litellm_vision_lookup("deepseek-chat"), Some(false));
    }

    /// "provider/model" 形态:精确未命中 → 回落最后一个 "/" 后片段。
    #[test]
    fn lookup_falls_back_to_last_segment() {
        assert_eq!(litellm_vision_lookup("openai/gpt-4o"), Some(true));
        assert_eq!(litellm_vision_lookup("org/deepseek-chat"), Some(false));
    }

    /// 查不到 → None(unknown,消费方 warn-but-allow)。
    #[test]
    fn lookup_miss_returns_none() {
        assert_eq!(litellm_vision_lookup("nonexistent-model-xyz"), None);
        assert_eq!(litellm_vision_lookup("   "), None);
    }

    /// 三态收敛:"on" / "off" 恒定,"auto" / 缺省查表,查不到按 false。
    #[test]
    fn vision_effective_resolves_three_states() {
        assert!(vision_effective_on(Some("on"), "deepseek-chat"));
        assert!(!vision_effective_on(Some("off"), "gpt-4o"));
        assert!(vision_effective_on(Some("auto"), "gpt-4o"));
        assert!(!vision_effective_on(Some("auto"), "deepseek-chat"));
        assert!(vision_effective_on(None, "gpt-4o"));
        assert!(!vision_effective_on(None, "nonexistent-model-xyz"));
    }

    /// 2026-10-24 匹配收敛:auto 先查**目录蒸馏**(provider 级
    /// `input_modalities`),再退 LiteLLM 快照;显式 on/off 仍压过两者。
    #[test]
    fn vision_effective_with_catalog_prefers_catalog_then_litellm() {
        let deepseek = kaya_core::catalog::find("deepseek").expect("目录应含 deepseek");
        // 目录模态含 image → true(即便 LiteLLM 表里没有该 id)。
        assert!(vision_effective_with_catalog(
            Some("auto"),
            "deepseek-v4-flash",
            Some(deepseek)
        ));
        // 目录说只有 text → false。
        assert!(!vision_effective_with_catalog(
            Some("auto"),
            "deepseek-v4-pro",
            Some(deepseek)
        ));
        // 显式 on / off 压过目录。
        assert!(vision_effective_with_catalog(
            Some("on"),
            "deepseek-v4-pro",
            Some(deepseek)
        ));
        assert!(!vision_effective_with_catalog(
            Some("off"),
            "deepseek-v4-flash",
            Some(deepseek)
        ));
        // 目录查不到该模型 → 退回 LiteLLM 快照。
        assert!(vision_effective_with_catalog(
            Some("auto"),
            "gpt-4o",
            Some(deepseek)
        ));
        assert!(!vision_effective_with_catalog(
            None,
            "nonexistent-model-xyz",
            Some(deepseek)
        ));
        // 无目录条目 → 与旧行为逐字相同。
        assert!(vision_effective_with_catalog(Some("auto"), "gpt-4o", None));
    }
}
