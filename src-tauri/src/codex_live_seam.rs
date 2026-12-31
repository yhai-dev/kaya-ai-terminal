//! Codex P0 live 凭据/路由装配 test seam（`#[cfg(test)]`，零生产行为）。
//!
//! live 批次授权后，本 seam 负责把**同源** provider/model/protocol/alias、
//! 冻结 revision 与 bearer（发送期由 src-tauri 的 model-library /
//! provider_auth / gateway 路径解析，本模块绝不读 keychain）装进既有
//! `RouteSnapshot`，并产出红acted 启动材料（config.toml、前门 endpoint、
//! consumer token env）交给 kaya-core 的 live runner。bearer 只进内存快照
//! （与生产 `build_route_snapshot` 同一口径：真实 key 不落盘、不进 IPC/
//! 日志/证据），任何 Debug/格式化输出都不得携带它。
//!
//! 真实凭据解析只在授权的 live 阶段由调用方注入；本任务只用 synthetic
//! bearer 验证装配形状、同源 revision 绑定与负向漂移拒绝。

#[cfg(test)]
pub(crate) mod seam {
    use std::fmt;

    use kaya_core::gateway::pipeline::Protocol;
    use kaya_core::gateway::state::{CatalogEntry, EntryRoute, RouteAuth, RouteSnapshot};

    /// 既有网关口令通道：consumer token 只经该 env 名交付 App Server 子进程。
    pub(crate) const GATEWAY_TOKEN_ENV: &str = "KAYA_CODEX_P0_GATEWAY_TOKEN";

    /// 模型库行视图（N2）：经既有 `model_library::load_library` 只读路径
    /// 从库文件投影 —— provider/model 行是 base_url/alias/protocol/revision
    /// 的真实来源，approval 只能逐字核对，不能替代；凭据（api key/OAuth）
    /// 永不进本视图。
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct LibraryRowView {
        pub provider_id: String,
        pub model_id: String,
        /// provider 行的确定性 SHA-256（canonical JSON，含端点与模型行），
        /// 与批准时捕获的 revision 逐字核对；与凭据无关。
        pub revision: String,
        pub protocol: Protocol,
        pub alias: String,
        pub base_url: String,
    }

    /// 批准路由：fixed case 批次授权的一部分。provider/model/revision 与
    /// 库行同源；base_url/alias/protocol 是批准时捕获的期望值，装配前必须与
    /// 库行逐字一致（N2 反中继：env 单独无法把 bearer 指向任意 URL ——
    /// 库行与批准必须同时同意）。base_url 只进快照、不进 core runner。
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct LiveRouteApproval {
        pub provider_id: String,
        pub model_id: String,
        pub protocol: Protocol,
        pub alias: String,
        pub revision: String,
        pub base_url: String,
        pub scope_id: String,
    }

    /// 固定失败码（零内容哨兵，不带漂移细节）。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum SeamError {
        /// provider/model/revision 与库行不同源。
        SourceDrift,
        /// protocol 不是可执行的 Responses 切片。
        Protocol,
        /// alias 不是 `kaya/<slug>` 形态。
        AliasShape,
        /// base_url / scope_id / 前门端点形状非法。
        Shape,
        /// bearer 形状非法（空/空白/非 ASCII）。
        Bearer,
        /// 授权 live 批次键缺失或不在闭集内（fail-closed，零发送）。
        LiveBatch,
        /// 授权 live run id 缺失或形状非法（fail-closed，零发送）。
        LiveRunId,
        /// recover 批的 cancel run id 缺失或形状非法（fail-closed，零发送）。
        LiveCancelRunId,
    }

    impl SeamError {
        pub(crate) fn code(self) -> &'static str {
            match self {
                Self::SourceDrift => "codex_live_seam_source_drift",
                Self::Protocol => "codex_live_seam_protocol",
                Self::AliasShape => "codex_live_seam_alias_shape",
                Self::Shape => "codex_live_seam_shape",
                Self::Bearer => "codex_live_seam_bearer",
                Self::LiveBatch => "codex_live_seam_live_batch",
                Self::LiveRunId => "codex_live_seam_live_run_id",
                Self::LiveCancelRunId => "codex_live_seam_live_cancel_run_id",
            }
        }
    }

    /// 红acted 启动材料：交给 core runner 的部分（真实 base_url/bearer
    /// 只留在内存快照里）。token 是 consumer 口令通道值，同样脱敏。
    /// 前门由 serving harness 绑定后回传；钉死 config 由 launch policy
    /// 生成 —— 两者都不在 seam 的材料面。
    pub(crate) struct RedactedLaunchMaterial {
        pub(crate) token_env: &'static str,
        pub(crate) token: String,
    }

    impl fmt::Debug for RedactedLaunchMaterial {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("RedactedLaunchMaterial")
                .field("token_env", &self.token_env)
                .field("token", &"<redacted>")
                .finish()
        }
    }

    /// 装配结果：完整快照（含真实 base_url 与 bearer，仅内存）+ 红acted
    /// 启动材料。bearer 不进 Debug。
    pub(crate) struct LiveRouteAssembly {
        pub(crate) snapshot: RouteSnapshot,
        pub(crate) material: RedactedLaunchMaterial,
        bearer: String,
    }

    impl LiveRouteAssembly {
        /// 仅测试断言用：当前 bearer 是否与候选逐字一致（绝不输出内容）。
        #[cfg(test)]
        pub(crate) fn bearer_matches(&self, candidate: &str) -> bool {
            self.bearer == candidate
        }

        /// 发送期 CAS 轮换 bearer（401 刷新重放同一通道）：expected 必须
        /// 逐字等于当前 bearer，失配零变更。
        pub(crate) fn rotate_bearer(
            &self,
            state: &kaya_core::gateway::state::GatewayState,
            provider_id: &str,
            route_id: &str,
            expected_bearer: &str,
            next: &str,
        ) -> bool {
            state.replace_route_bearer(provider_id, route_id, expected_bearer, next, None)
        }
    }

    impl fmt::Debug for LiveRouteAssembly {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("LiveRouteAssembly")
                .field("snapshot", &"<route snapshot>")
                .field("material", &self.material)
                .field("bearer", &"<redacted>")
                .finish()
        }
    }

    fn is_slug_alias(alias: &str) -> bool {
        let Some(suffix) = alias.strip_prefix("kaya/") else {
            return false;
        };
        !suffix.is_empty()
            && suffix.len() <= 96
            && suffix.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
            })
    }

    /// base_url 形态：批准上游只走 https（本地回环 http 仅限测试夹具），
    /// host 非空、无 userinfo/query/fragment —— 反中继硬边界（N2）。
    fn validate_upstream_base_url(base_url: &str) -> Result<(), SeamError> {
        let url = url::Url::parse(base_url).map_err(|_| SeamError::Shape)?;
        let host_ok = match url.host() {
            Some(url::Host::Domain(_)) => url.scheme() == "https",
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        if !host_ok
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(SeamError::Shape);
        }
        Ok(())
    }

    /// 同源校验（N2）：批准路由与库行必须**逐字一致** —— provider、
    /// model、revision（provider 行确定性哈希）、protocol、alias、
    /// base_url 任一漂移即拒（bearer 永远到不了漂移目标：装配前失败、
    /// 零发送）。形态闭集同前。
    pub(crate) fn validate_live_route(
        approved: &LiveRouteApproval,
        library: &LibraryRowView,
    ) -> Result<(), SeamError> {
        if approved.provider_id != library.provider_id
            || approved.model_id != library.model_id
            || approved.revision != library.revision
            || approved.protocol != library.protocol
            || approved.alias != library.alias
            || approved.base_url != library.base_url
        {
            return Err(SeamError::SourceDrift);
        }
        if approved.protocol != Protocol::OpenAiResponses {
            return Err(SeamError::Protocol);
        }
        if !is_slug_alias(&approved.alias) {
            return Err(SeamError::AliasShape);
        }
        validate_upstream_base_url(&approved.base_url)?;
        if approved.scope_id.is_empty()
            || approved.provider_id.is_empty()
            || approved.model_id.is_empty()
        {
            return Err(SeamError::Shape);
        }
        Ok(())
    }

    /// provider 行的确定性 revision：canonical JSON（serde_json Map 按键
    /// 排序）的 SHA-256。批准时与装配时用同一函数捕获，逐字核对。
    pub(crate) fn provider_row_revision(provider_row: &serde_json::Value) -> String {
        use sha2::Digest;
        let canonical = serde_json::to_string(provider_row).unwrap_or_default();
        let mut hasher = sha2::Sha256::new();
        hasher.update(canonical.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    /// 只读库行加载（N2）：经既有 `model_library::load_library`（版本守卫、
    /// 只读、非敏感）取得真实 provider/model 行，投影 protocol/alias/
    /// base_url/revision。Responses 路由要求 provider 有启用且形态合法的
    /// OpenAI 兼容端点；alias = `kaya/<slug>`（slug 缺失即拒）。
    /// 零网络、零凭据读取；装配前的全部漂移都在本函数与 validate 处失败。
    pub(crate) fn load_library_row(
        library_path: &std::path::Path,
        provider_id: &str,
        model_id: &str,
    ) -> Result<LibraryRowView, SeamError> {
        let map = crate::model_library::load_library(library_path).map_err(|_| SeamError::Shape)?;
        let providers = map.get("providers").and_then(|value| value.as_array());
        let provider = providers
            .and_then(|rows| {
                let mut matched = rows
                    .iter()
                    .filter(|row| row.get("id").and_then(|id| id.as_str()) == Some(provider_id));
                let row = matched.next()?;
                matched.next().is_none().then_some(row)
            })
            .ok_or(SeamError::SourceDrift)?;
        let model = provider
            .get("models")
            .and_then(|models| models.as_array())
            .and_then(|rows| {
                rows.iter().find(|row| {
                    row.get("id").and_then(|id| id.as_str()) == Some(model_id)
                        && row.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true)
                })
            })
            .ok_or(SeamError::SourceDrift)?;
        let slug = model
            .get("slug")
            .and_then(|slug| slug.as_str())
            .filter(|slug| !slug.is_empty())
            .ok_or(SeamError::AliasShape)?;
        let alias = format!("kaya/{slug}");
        let openai = provider
            .get("openai")
            .and_then(|endpoint| endpoint.as_object())
            .filter(|endpoint| {
                endpoint
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true)
            })
            .ok_or(SeamError::Protocol)?;
        let base_url = openai
            .get("base_url")
            .and_then(|url| url.as_str())
            .unwrap_or_default()
            .to_string();
        if base_url.is_empty() {
            return Err(SeamError::Shape);
        }
        validate_upstream_base_url(&base_url)?;
        Ok(LibraryRowView {
            provider_id: provider_id.to_string(),
            model_id: model_id.to_string(),
            revision: provider_row_revision(provider),
            protocol: Protocol::OpenAiResponses,
            alias,
            base_url,
        })
    }

    /// 装配：同源校验通过后，把路由行（含 bearer，仅内存）装进快照并产出
    /// 红acted 启动材料。bearer 形状校验通过但绝不进任何输出面。
    pub(crate) fn assemble_live_route(
        approved: &LiveRouteApproval,
        library: &LibraryRowView,
        bearer: &str,
        token: String,
    ) -> Result<LiveRouteAssembly, SeamError> {
        validate_live_route(approved, library)?;
        if bearer.is_empty() || bearer.trim() != bearer || !bearer.is_ascii() {
            return Err(SeamError::Bearer);
        }
        let route_id = format!("{}:{}", approved.provider_id, approved.model_id);
        let entry = EntryRoute {
            base_url: approved.base_url.clone(),
            model: approved.model_id.clone(),
            api_key: Some(bearer.to_string()),
            auth: RouteAuth::Bearer,
            oauth_bearer: true,
            provider_id: approved.provider_id.clone(),
            protocol: Some(Protocol::OpenAiResponses),
            adapter: None,
            alias: approved.alias.clone(),
            route_id: route_id.clone(),
            ..EntryRoute::default()
        };
        let catalog_entry = CatalogEntry {
            provider_id: approved.provider_id.clone(),
            model_id: approved.model_id.clone(),
            slug: Some(
                approved
                    .alias
                    .strip_prefix("kaya/")
                    .unwrap_or_default()
                    .to_string(),
            ),
            routes: [(Protocol::OpenAiResponses, entry)].into(),
            ..CatalogEntry::default()
        };
        // RouteSnapshot 含私有字段（revision/consumers），跨 crate 只能
        // 先 Default 再改 pub 字段（与壳层生产装配同一约束）。
        let mut snapshot = RouteSnapshot::default();
        {
            let mut scope = EntryRoute::default();
            scope.base_url = approved.base_url.clone();
            scope.model = approved.model_id.clone();
            scope.provider_id = approved.provider_id.clone();
            scope.route_id = route_id.clone();
            scope.alias = approved.alias.clone();
            scope.protocol = Some(Protocol::OpenAiResponses);
            scope.auth = RouteAuth::Bearer;
            snapshot.routes = [(approved.scope_id.clone(), scope)].into();
        }
        snapshot.catalog = [(route_id, catalog_entry)].into();
        snapshot.strict_unknown = true;
        Ok(LiveRouteAssembly {
            snapshot,
            material: RedactedLaunchMaterial {
                token_env: GATEWAY_TOKEN_ENV,
                token,
            },
            bearer: bearer.to_string(),
        })
    }

    #[cfg(test)]
    mod tests {
        use kaya_core::gateway::state::GatewayState;
        use kaya_core::gateway::tokenize::Tokenizer;

        use super::*;

        const BEARER: &str = "kayap0_synthetic_bearer_0123456789abcdef";

        const REVISION: &str = "kayap0_approval_revision_sha256_hex_value_0000";

        fn library() -> LibraryRowView {
            LibraryRowView {
                provider_id: "qualification-native".into(),
                model_id: "qualification-model".into(),
                revision: REVISION.into(),
                protocol: Protocol::OpenAiResponses,
                alias: "kaya/qualification-fixture".into(),
                base_url: "https://provider.example/v1".into(),
            }
        }

        fn approval() -> LiveRouteApproval {
            LiveRouteApproval {
                provider_id: "qualification-native".into(),
                model_id: "qualification-model".into(),
                protocol: Protocol::OpenAiResponses,
                alias: "kaya/qualification-fixture".into(),
                revision: REVISION.into(),
                base_url: "https://provider.example/v1".into(),
                scope_id: "scope-live-1".into(),
            }
        }

        /// 非敏感 v2 库文件夹具（N2 测试用 temp 文件；真实库读取只发生在
        /// 授权 ignored 入口，测试永不触真实库）。
        fn write_library(t: &tempfile::TempDir, provider: serde_json::Value) -> std::path::PathBuf {
            let path = t.path().join("model-library.json");
            std::fs::write(
                &path,
                serde_json::json!({"version": 2, "providers": [provider]}).to_string(),
            )
            .unwrap();
            path
        }

        fn fixture_provider(base_url: &str, slug: Option<&str>) -> serde_json::Value {
            serde_json::json!({
                "id": "p_test",
                "name": "P Test",
                "openai": {"base_url": base_url, "enabled": true},
                "models": [{
                    "id": "m_test",
                    "enabled": true,
                    "slug": slug,
                }],
            })
        }

        #[test]
        fn synthetic_bearer_assembles_into_snapshot_with_redacted_delivery() {
            let assembly = assemble_live_route(
                &approval(),
                &library(),
                BEARER,
                "kayap0_consumer_token".into(),
            )
            .expect("synthetic bearer assembly must succeed");
            // 快照含真实路由与 bearer（仅内存）。
            let state = GatewayState::new(Tokenizer::new([9; 32], vec![]));
            state.swap_snapshot(assembly.snapshot.clone());
            let snapshot = state.snapshot();
            let route = snapshot
                .catalog
                .values()
                .flat_map(|entry| entry.routes.values())
                .next()
                .expect("assembled snapshot must carry the route");
            assert_eq!(route.base_url, "https://provider.example/v1");
            assert_eq!(route.api_key.as_deref(), Some(BEARER));
            assert_eq!(route.route_id, "qualification-native:qualification-model");
            // 红acted 启动材料：只含口令通道；绝不携带 bearer。
            let material = &assembly.material;
            assert_eq!(material.token_env, GATEWAY_TOKEN_ENV);
            assert!(assembly.bearer_matches(BEARER));
            assert_eq!(material.token, "kayap0_consumer_token");
            let rendered = format!("{assembly:?} {material:?}");
            assert!(
                !rendered.contains(BEARER) && !rendered.contains("kayap0_consumer_token"),
                "no Debug/Format surface may carry the bearer or token: {rendered}"
            );
            let json = serde_json::to_string(&serde_json::json!({
                "token_env": material.token_env,
            }))
            .unwrap();
            assert!(!json.contains(BEARER));
        }

        /// N2：库行只读加载（temp 夹具）——正向后逐字段投影；负向全部
        /// 在装配前失败（零发送、零网络、零凭据读取）。
        #[test]
        fn load_library_row_projects_real_route_target_from_store() {
            let dir = tempfile::tempdir().unwrap();
            let path = write_library(
                &dir,
                fixture_provider("https://provider.example/v1", Some("qualification-fixture")),
            );
            let row = load_library_row(&path, "p_test", "m_test").expect("row must load");
            assert_eq!(row.provider_id, "p_test");
            assert_eq!(row.model_id, "m_test");
            assert_eq!(row.protocol, Protocol::OpenAiResponses);
            assert_eq!(row.alias, "kaya/qualification-fixture");
            assert_eq!(row.base_url, "https://provider.example/v1");
            // revision 是 provider 行的确定性哈希：重载必同值，行内容变则变。
            let again = load_library_row(&path, "p_test", "m_test").unwrap();
            assert_eq!(row.revision, again.revision);
            assert_eq!(row.revision.len(), 64);
            let other = write_library(
                &dir,
                fixture_provider("https://provider.example/v2", Some("qualification-fixture")),
            );
            let changed = load_library_row(&other, "p_test", "m_test").unwrap();
            assert_ne!(row.revision, changed.revision);

            // 负向：provider/model 不存在、model 停用、缺 OpenAI 端点、
            // 端点停用、slug 缺失、非 https 非回环 host —— 全部固定码拒绝。
            let cases: Vec<(serde_json::Value, &str, &str, SeamError)> = vec![
                // provider id 不符。
                (
                    serde_json::json!({"id":"p_other","models":[{"id":"m_test","enabled":true,"slug":"s"}],
                    "openai":{"base_url":"https://provider.example/v1","enabled":true}}),
                    "p_test",
                    "m_test",
                    SeamError::SourceDrift,
                ),
                // model 缺失。
                (
                    fixture_provider("https://provider.example/v1", Some("s")),
                    "p_test",
                    "m_other",
                    SeamError::SourceDrift,
                ),
                // model 停用。
                (
                    serde_json::json!({"id":"p_test","models":[{"id":"m_test","enabled":false,"slug":"s"}],
                    "openai":{"base_url":"https://provider.example/v1","enabled":true}}),
                    "p_test",
                    "m_test",
                    SeamError::SourceDrift,
                ),
                // 缺 OpenAI 端点（Responses 路由不可执行）。
                (
                    serde_json::json!({"id":"p_test","models":[{"id":"m_test","enabled":true,"slug":"s"}]}),
                    "p_test",
                    "m_test",
                    SeamError::Protocol,
                ),
                // 端点停用。
                (
                    serde_json::json!({"id":"p_test","models":[{"id":"m_test","enabled":true,"slug":"s"}],
                    "openai":{"base_url":"https://provider.example/v1","enabled":false}}),
                    "p_test",
                    "m_test",
                    SeamError::Protocol,
                ),
                // slug 缺失 → alias 不可投影。
                (
                    fixture_provider("https://provider.example/v1", None),
                    "p_test",
                    "m_test",
                    SeamError::AliasShape,
                ),
                // 非 https 非回环 host（反中继：bearer 不得 relay 到任意 URL）。
                (
                    fixture_provider("http://evil.example/v1", Some("s")),
                    "p_test",
                    "m_test",
                    SeamError::Shape,
                ),
                (
                    fixture_provider("https://user:pass@provider.example/v1", Some("s")),
                    "p_test",
                    "m_test",
                    SeamError::Shape,
                ),
            ];
            for (provider, provider_id, model_id, error) in cases {
                let path = write_library(&dir, provider);
                assert_eq!(
                    load_library_row(&path, provider_id, model_id).err(),
                    Some(error),
                    "case must fail before any send"
                );
            }
        }

        /// N2：库行与批准逐字一致才可装配；任一漂移（含 base_url host）
        /// 在装配前拒绝 —— 零发送（本测试纯文件/CPU，无网络面）。
        #[test]
        fn assembly_requires_library_and_approval_agreement_zero_send() {
            let dir = tempfile::tempdir().unwrap();
            let path = write_library(
                &dir,
                fixture_provider("https://provider.example/v1", Some("qualification-fixture")),
            );
            let row = load_library_row(&path, "p_test", "m_test").unwrap();
            let approval = LiveRouteApproval {
                provider_id: "p_test".into(),
                model_id: "m_test".into(),
                protocol: row.protocol,
                alias: row.alias.clone(),
                revision: row.revision.clone(),
                base_url: row.base_url.clone(),
                scope_id: "scope-live-1".into(),
            };
            // 一致：装配成功（synthetic bearer，零发送语义不变）。
            assemble_live_route(&approval, &row, BEARER, "token".into())
                .expect("agreeing library + approval must assemble");
            // 批准漂移：base_url 指向未授权 host / alias / revision —— 全拒。
            let approval_mutators: [(&str, fn(&mut LiveRouteApproval)); 3] = [
                ("approval-base_url", |a| {
                    a.base_url = "https://attacker.example/v1".into()
                }),
                ("approval-alias", |a: &mut LiveRouteApproval| {
                    a.alias = "kaya/attacker".into()
                }),
                ("approval-revision", |a| a.revision = "stale".into()),
            ];
            for (label, mutate) in approval_mutators {
                let mut drifted = approval.clone();
                mutate(&mut drifted);
                assert_eq!(
                    assemble_live_route(&drifted, &row, BEARER, "token".into()).err(),
                    Some(SeamError::SourceDrift),
                    "{label} must be rejected before assembly (zero send)"
                );
            }
        }

        #[test]
        fn bearer_rotation_is_cas_and_send_time_only() {
            let assembly =
                assemble_live_route(&approval(), &library(), BEARER, "token".into()).unwrap();
            let state = GatewayState::new(Tokenizer::new([9; 32], vec![]));
            state.swap_snapshot(assembly.snapshot.clone());
            // 错误 expected：零变更（fail-closed）。
            assert!(!assembly.rotate_bearer(
                &state,
                "qualification-native",
                "qualification-native:qualification-model",
                "kayap0_wrong_old",
                "kayap0_next",
            ));
            // 正确 expected：CAS 轮换生效，只进内存快照。
            assert!(assembly.rotate_bearer(
                &state,
                "qualification-native",
                "qualification-native:qualification-model",
                BEARER,
                "kayap0_next",
            ));
            let snapshot = state.snapshot();
            let route = snapshot
                .catalog
                .values()
                .flat_map(|entry| entry.routes.values())
                .next()
                .unwrap();
            assert_eq!(route.api_key.as_deref(), Some("kayap0_next"));
        }

        #[test]
        fn source_drift_protocol_alias_and_shape_are_rejected_with_fixed_codes() {
            let base = approval();
            // 不同源：provider / model / revision 任一漂移。
            let mutators: [(&str, fn(&mut LiveRouteApproval)); 3] = [
                ("provider", |a| a.provider_id = "other".into()),
                ("model", |a| a.model_id = "other-model".into()),
                ("revision", |a: &mut LiveRouteApproval| {
                    a.revision = "other".into()
                }),
            ];
            for (label, mutate) in mutators {
                let mut drifted = base.clone();
                mutate(&mut drifted);
                let error = validate_live_route(&drifted, &library()).unwrap_err();
                assert_eq!(
                    error,
                    SeamError::SourceDrift,
                    "{label} drift: {}",
                    error.code()
                );
            }
            // 库行自身与批准不一致（N2：base_url/alias 漂移 = 反中继闸，
            // 装配前失败、零发送）同样拒。
            let row_mutators: [(&str, fn(&mut LibraryRowView)); 3] = [
                ("row-base_url", |row| {
                    row.base_url = "https://evil.example/v1".into()
                }),
                ("row-alias", |row: &mut LibraryRowView| {
                    row.alias = "kaya/other".into()
                }),
                ("row-protocol", |row| row.protocol = Protocol::OpenAiChat),
            ];
            for (label, mutate) in row_mutators {
                let mut row = library();
                mutate(&mut row);
                assert_eq!(
                    validate_live_route(&base, &row),
                    Err(SeamError::SourceDrift),
                    "{label} drift must be rejected before assembly (zero send)"
                );
            }
            let mut row = library();
            row.revision = "other".into();
            assert_eq!(
                validate_live_route(&base, &row),
                Err(SeamError::SourceDrift)
            );
            // 非 Responses 切片：与库行协议漂移先按 SourceDrift 拒绝；
            // 协议形状闸在 approved.protocol 与库行一致时才单独生效。
            let mut bad = base.clone();
            bad.protocol = Protocol::OpenAiChat;
            assert_eq!(
                validate_live_route(&bad, &library()),
                Err(SeamError::SourceDrift)
            );
            let mut row = library();
            row.protocol = Protocol::OpenAiChat;
            assert_eq!(
                validate_live_route(&base, &row),
                Err(SeamError::SourceDrift)
            );
            // alias 形状闸：库行与批准一致但形态非法（库行自身投影不可能
            // 到达这里 —— load_library_row 已拒；闸保手工构造的同形状）。
            for alias in [
                "qualification-fixture",
                "kaya/",
                "kaya/UPPER",
                "kaya/含中文",
            ] {
                let mut bad = base.clone();
                bad.alias = alias.into();
                let mut row = library();
                row.alias = alias.into();
                assert_eq!(
                    validate_live_route(&bad, &row),
                    Err(SeamError::AliasShape),
                    "alias {alias:?}"
                );
            }
            // 空 base_url 与库行漂移 → SourceDrift；库行自身空 base_url 在
            // load_library_row 阶段已被形态闸拒（见 load_library_row 负向）。
            let mut bad = base.clone();
            bad.base_url.clear();
            assert_eq!(
                validate_live_route(&bad, &library()),
                Err(SeamError::SourceDrift)
            );
            let mut bad = base.clone();
            bad.scope_id.clear();
            assert_eq!(validate_live_route(&bad, &library()), Err(SeamError::Shape));
            // bearer 形状：空 / 首尾空白 / 非 ASCII。
            for bearer in ["", " padded", "padded ", "密钥"] {
                assert_eq!(
                    assemble_live_route(&base, &library(), bearer, "token".into()).err(),
                    Some(SeamError::Bearer),
                    "bearer {bearer:?}"
                );
            }
        }
    }
}

/// 授权批次的真实 live 入口（#[ignore]，只注册不执行）。冻结后无需再加
/// 接线代码：授权运行本测试即完成「seam 装配 → serving gateway → 硬预算
/// → 故障缝 → run_model_cases」的完整交接。真实凭据由本模块在发送期经
/// secret_tauri 的 keychain 路径解析（kaya-core 永不读 keychain）；
/// 路由元数据/批准上限/工件哈希全部来自 env 的显式授权值。
///
/// Task 4C R5/R6：**每次调用只执行一个批次** —— 强制 `KAYA_CODEX_P0_LIVE_BATCH`
/// （闭集 main / cancel / recover / stream_failure / stream_truncated）与
/// `KAYA_CODEX_P0_LIVE_RUN_ID`（Evidence run id 形状），在任何 keychain /
/// 装配 / 发送之前 fail-closed 选择；执行后逐行核验（全部 PASS/ok），
/// 任一失败立即结束本次调用，绝不自动继续其它批次。
///
/// Task 4C R6（I6）：cancel / recover 的交接不再只看固定根是否存在 ——
/// cancel 只有在本批全部行验收 PASS 后才写 0o600 success marker（仅含
/// cancel run id、resolved thread id、rollout SHA-256）；recover 必须经
/// 强制 `KAYA_CODEX_P0_LIVE_CANCEL_RUN_ID` 逐字匹配 marker，并在 serving /
/// launch / 发送之前复核 rollout 当前哈希。两批共用同一 create_new 锁。
#[cfg(all(test, target_os = "macos"))]
mod live_entry {
    use std::fs::{self, File, OpenOptions};
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
    use std::path::{Path, PathBuf};

    use kaya_core::codex_qualification::affinity::RouteIdentity;
    use kaya_core::codex_qualification::launch::LaunchPolicy;
    use kaya_core::codex_qualification::live::{
        self, run_model_cases_with_handoff, serve_live_gateway, with_qualification_cleanup,
        GatewayChannel, LiveCase, LiveRouteCaps, LiveServingArgs, ModelProbeConfig,
        ModelRunOutcome, ProbeLimits,
    };
    use kaya_core::gateway::pipeline::Protocol;

    use super::seam::{
        assemble_live_route, LibraryRowView, LiveRouteApproval, SeamError, GATEWAY_TOKEN_ENV,
    };
    use crate::auth_region::Region;
    use crate::secret_tauri::secret_get_sync;

    fn env_required(key: &str) -> String {
        std::env::var(key).unwrap_or_else(|_| panic!("authorized live batch requires {key}"))
    }

    /// 发送期凭据解析：授权运行时才执行（#[ignore] 保护），走 src-tauri
    /// 既有 keychain 路径（llm_api_key_<provider_id>），零落盘零回显。
    fn resolve_live_bearer(provider_id: &str) -> Result<String, String> {
        let staging = std::env::var("KAYA_CODEX_P0_LIVE_STAGING").ok().as_deref() == Some("1");
        let region = match std::env::var("KAYA_CODEX_P0_LIVE_REGION").ok().as_deref() {
            Some("intl") => Region::Intl,
            _ => Region::Cn,
        };
        secret_get_sync(region, staging, &format!("llm_api_key_{provider_id}"))
            .and_then(|value| value.ok_or_else(|| "llm_api_key missing in keychain".to_string()))
    }

    /// Task 4C R5：授权批次键（强制、闭集）。每次调用只执行一批。
    const LIVE_BATCH_ENV: &str = "KAYA_CODEX_P0_LIVE_BATCH";
    /// Task 4C R5：授权 run id（强制；与 Evidence run id 同一形状校验）。
    const LIVE_RUN_ID_ENV: &str = "KAYA_CODEX_P0_LIVE_RUN_ID";
    /// Task 4C R6（I6）：recover 必须逐字匹配的 cancel run id（强制）。
    const LIVE_CANCEL_RUN_ID_ENV: &str = "KAYA_CODEX_P0_LIVE_CANCEL_RUN_ID";
    /// 交接协调目录仅保存锁、当前根定位记录和各批独占的随机子目录。
    const LIVE_HANDOFF_COORDINATOR: &str = "kaya-codex-p0-live-handoff-v1";
    const LIVE_CANCEL_PREFIX: &str = "cancel-";
    const LIVE_CANCEL_LOCATOR: &str = "current.json";
    /// cancel 成功后才写入的 marker（0o600；仅三个字段，无正文/路径）。
    const LIVE_CANCEL_MARKER: &str = "cancel-success.json";

    /// 授权闭集：每次调用只选择并执行一个批次。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum LiveBatch {
        Main,
        Cancel,
        Recover,
        StreamFailure,
        StreamTruncated,
    }

    impl LiveBatch {
        const ALL: [Self; 5] = [
            Self::Main,
            Self::Cancel,
            Self::Recover,
            Self::StreamFailure,
            Self::StreamTruncated,
        ];

        fn name(self) -> &'static str {
            match self {
                Self::Main => "main",
                Self::Cancel => "cancel",
                Self::Recover => "recover",
                Self::StreamFailure => "stream_failure",
                Self::StreamTruncated => "stream_truncated",
            }
        }

        fn parse(value: &str) -> Option<Self> {
            Self::ALL.into_iter().find(|batch| batch.name() == value)
        }

        fn cases(self) -> Vec<&'static str> {
            self.live_cases()
                .into_iter()
                .map(|case| case.case_id())
                .collect()
        }

        fn live_cases(self) -> Vec<LiveCase> {
            match self {
                Self::Main => vec![
                    LiveCase::SingleTurn,
                    LiveCase::ToolRoundtrip,
                    LiveCase::StreamCompleted,
                    LiveCase::LongHistoryResume,
                    LiveCase::ConcurrentThreads,
                    LiveCase::ReasoningSameRoute,
                    LiveCase::Compact,
                    LiveCase::Image,
                ],
                Self::Cancel => vec![LiveCase::Cancel],
                Self::Recover => vec![LiveCase::Recover],
                Self::StreamFailure => vec![LiveCase::StreamFailure],
                Self::StreamTruncated => vec![LiveCase::StreamTruncated],
            }
        }

        fn caps(self) -> LiveRouteCaps {
            match self {
                Self::Main => LiveRouteCaps {
                    compact: true,
                    image: true,
                },
                _ => LiveRouteCaps::default(),
            }
        }
    }

    /// R6：一次调用的显式授权选择（批次 + run id + recover 的 cancel run id）。
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct LiveSelection {
        batch: LiveBatch,
        run_id: String,
        cancel_run_id: Option<String>,
    }

    /// 强制批次与 run id 的闭集选择（发送前、零 keychain、零 assembly）。
    /// 缺失 / 空值 / 未知批次 / 非法 run id 一律 fail-closed；recover 另有
    /// 强制的 `KAYA_CODEX_P0_LIVE_CANCEL_RUN_ID`（同一 run id 形状）。
    fn select_live_batch(
        flags: &std::collections::BTreeMap<String, String>,
    ) -> Result<LiveSelection, SeamError> {
        let batch = flags
            .get(LIVE_BATCH_ENV)
            .and_then(|value| LiveBatch::parse(value))
            .ok_or(SeamError::LiveBatch)?;
        let run_id = flags
            .get(LIVE_RUN_ID_ENV)
            .filter(|value| kaya_core::codex_qualification::evidence::is_valid_run_id(value))
            .cloned()
            .ok_or(SeamError::LiveRunId)?;
        let cancel_run_id = if batch == LiveBatch::Recover {
            Some(
                flags
                    .get(LIVE_CANCEL_RUN_ID_ENV)
                    .filter(|value| {
                        kaya_core::codex_qualification::evidence::is_valid_run_id(value)
                    })
                    .cloned()
                    .ok_or(SeamError::LiveCancelRunId)?,
            )
        } else {
            None
        };
        Ok(LiveSelection {
            batch,
            run_id,
            cancel_run_id,
        })
    }

    /// Task 5A：批次行闸的固定拒绝码（零内容；绝不插值 row 字段，
    /// 保证失败报告只能包含固定/折叠后的 token）。
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum BatchReject {
        CountMismatch,
        MissingCaseId,
        UnexpectedCase,
        DuplicateCase,
        RunMismatch,
        NotPass,
        SourceMismatch,
    }

    impl BatchReject {
        fn code(self) -> &'static str {
            match self {
                Self::CountMismatch => "count_mismatch",
                Self::MissingCaseId => "missing_case_id",
                Self::UnexpectedCase => "unexpected_case",
                Self::DuplicateCase => "duplicate_case",
                Self::RunMismatch => "run_mismatch",
                Self::NotPass => "not_pass",
                Self::SourceMismatch => "source_mismatch",
            }
        }
    }

    /// 选中批次逐行核验：case 集合必须与批次闭集逐字一致，每行
    /// `run_id` 必须等于本次选中的 run id，且每行
    /// `outcome=PASS` / `reason_code=ok` / `source=live_model`。任一缺失、
    /// 重复、额外、串 run 或非 PASS 都返回固定 `BatchReject`（不携带任何
    /// row 字段；调用方立即失败，不开启后续批次，也不输出正式 EVIDENCE）。
    fn check_batch_rows(
        batch: LiveBatch,
        run_id: &str,
        rows: &[serde_json::Value],
    ) -> Result<(), BatchReject> {
        let expected = batch.cases();
        if rows.len() != expected.len() {
            return Err(BatchReject::CountMismatch);
        }
        let mut seen = std::collections::HashSet::new();
        for row in rows {
            let case_id = row
                .get("case_id")
                .and_then(serde_json::Value::as_str)
                .ok_or(BatchReject::MissingCaseId)?;
            if !expected.iter().any(|expected| *expected == case_id) {
                return Err(BatchReject::UnexpectedCase);
            }
            if !seen.insert(case_id) {
                return Err(BatchReject::DuplicateCase);
            }
            let row_run_id = row
                .get("run_id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if row_run_id != run_id {
                return Err(BatchReject::RunMismatch);
            }
            let outcome = row
                .get("outcome")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let reason = row
                .get("reason_code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let source = row
                .get("source")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if outcome != "PASS" || reason != "ok" {
                return Err(BatchReject::NotPass);
            }
            if source != "live_model" {
                return Err(BatchReject::SourceMismatch);
            }
        }
        Ok(())
    }

    /// Task 5A：失败批次的固定零内容诊断行（结构化 outcome/reason/counts）。
    /// 只渲染闭集 token 与数字；未知形状折叠为 `unexpected`，绝不输出
    /// 正文/ID 原值/header/RPC/密钥/推理。
    fn failure_diagnostic_lines(batch: LiveBatch, rows: &[serde_json::Value]) -> Vec<String> {
        fn closed<'a>(value: Option<&'a str>, allowed: &[&str]) -> &'a str {
            match value {
                Some(value) if allowed.contains(&value) => value,
                _ => "unexpected",
            }
        }
        fn case_id(value: Option<&str>) -> &str {
            match value {
                Some(value)
                    if !value.is_empty()
                        && value.len() <= 64
                        && value.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                        }) =>
                {
                    value
                }
                _ => "unexpected",
            }
        }
        fn count(row: &serde_json::Value, key: &str) -> String {
            row.get("counts")
                .and_then(|counts| counts.get(key))
                .and_then(serde_json::Value::as_u64)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unexpected".to_string())
        }
        rows.iter()
            .map(|row| {
                let outcome = closed(
                    row.get("outcome").and_then(serde_json::Value::as_str),
                    &["PASS", "FAIL", "BLOCKED", "NOT_RUN"],
                );
                let reason = closed(
                    row.get("reason_code").and_then(serde_json::Value::as_str),
                    &[
                        "ok",
                        "assertion_failed",
                        "authorization_missing",
                        "binary_unavailable",
                        "not_run",
                    ],
                );
                let case = case_id(row.get("case_id").and_then(serde_json::Value::as_str));
                format!(
                    "DIAGNOSTIC batch={} case={case} outcome={outcome} reason={reason} \
                     turns={} requests={} input_tokens={} output_tokens={} cost_microusd={}",
                    batch.name(),
                    count(row, "logical_turns"),
                    count(row, "upstream_requests"),
                    count(row, "input_tokens"),
                    count(row, "output_tokens"),
                    count(row, "cost_microusd"),
                )
            })
            .collect()
    }

    /// Task 5A：批次收尾的唯一输出面。正式证据与失败诊断互斥：
    /// `failure: Some` 时只允许打印 `diagnostics`，`evidence` 必为空。
    struct BatchConsole {
        evidence: Vec<String>,
        diagnostics: Vec<String>,
        failure: Option<String>,
        cancel_marker_committed: bool,
    }

    impl BatchConsole {
        fn record_cancellation(&mut self, evidence: Option<live::CancellationEvidence>) {
            if self.failure.is_none() {
                if let Some(evidence) = evidence {
                    self.diagnostics.push(format!(
                        "DIAGNOSTIC model_cancel evidence={}",
                        serde_json::to_string(&evidence).expect("closed cancellation evidence")
                    ));
                }
            }
        }

        /// 行闸失败：固定拒绝码 + 逐行折叠后的诊断；不含任何 row 自由文本。
        fn failure(batch: LiveBatch, code: &str, rows: &[serde_json::Value]) -> Self {
            let mut diagnostics = vec![format!("DIAGNOSTIC batch={} reject={code}", batch.name())];
            diagnostics.extend(failure_diagnostic_lines(batch, rows));
            Self {
                evidence: Vec::new(),
                diagnostics,
                failure: Some(format!("live batch {} failed: {code}", batch.name())),
                cancel_marker_committed: false,
            }
        }

        /// 交接/收尾失败（行已 PASS，但 marker 未落地）：固定短码。
        fn fixed_failure(batch: LiveBatch, code: &str) -> Self {
            Self {
                evidence: Vec::new(),
                diagnostics: vec![format!("DIAGNOSTIC batch={} reject={code}", batch.name())],
                failure: Some(format!("live batch {} failed: {code}", batch.name())),
                cancel_marker_committed: false,
            }
        }
    }

    /// Task 5A / #43：批次收尾。全批 PASS → 正式 `EVIDENCE` 行（cancel 必须携带经验证的
    /// `cancel_thread_id` 并按其唯一匹配 rollout 后才写成功 marker）；失败 → 固定短原因 +
    /// `DIAGNOSTIC` 行（无正式证据行，也不创建 marker）。任何失败原因都不含 row 字段或 thread_id。
    fn batch_console_lines(
        batch: LiveBatch,
        run_id: &str,
        rows: &[serde_json::Value],
        cancel_root: Option<&std::path::Path>,
        cancel_thread_id: Option<&str>,
    ) -> BatchConsole {
        if let Err(reject) = check_batch_rows(batch, run_id, rows) {
            return BatchConsole::failure(batch, reject.code(), rows);
        }
        let mut cancel_marker_committed = false;
        if batch == LiveBatch::Cancel {
            let Some(root) = cancel_root else {
                return BatchConsole::fixed_failure(batch, "cancel_root_missing");
            };
            let Some(expected_thread_id) = cancel_thread_id else {
                return BatchConsole::fixed_failure(batch, "cancel_thread_id_missing");
            };
            if !is_thread_id(expected_thread_id) {
                return BatchConsole::fixed_failure(batch, "cancel_thread_id_invalid");
            }
            if finalize_cancel_marker(root, run_id, expected_thread_id).is_err() {
                return BatchConsole::fixed_failure(batch, "cancel_marker_failed");
            }
            cancel_marker_committed = true;
        }
        let mut evidence: Vec<String> = rows.iter().map(|row| format!("EVIDENCE {row}")).collect();
        evidence.push(format!(
            "EVIDENCE live batch {} complete: {} rows (run_id={run_id})",
            batch.name(),
            rows.len()
        ));
        BatchConsole {
            evidence,
            diagnostics: Vec::new(),
            failure: None,
            cancel_marker_committed,
        }
    }

    /// #33 / #43：仅当运行结果与 serving/session 停机回收**全部**成功时，才允许进入正式
    /// `EVIDENCE` 输出与 cancel marker 落盘；任何回收/停机失败或缺失/失配的
    /// `cancel_thread_id` 一律阻断 PASS 交付。
    fn batch_console_for_result(
        batch: LiveBatch,
        run_id: &str,
        run_result: Result<
            (&[serde_json::Value], Option<&str>),
            kaya_core::codex_qualification::ProbeError,
        >,
        shutdown_result: Result<(), kaya_core::codex_qualification::ProbeError>,
        cancel_root: Option<&std::path::Path>,
    ) -> BatchConsole {
        let (rows, cancel_thread_id) = match run_result {
            Ok(result) => result,
            Err(err) => return BatchConsole::fixed_failure(batch, err.code()),
        };
        if let Err(err) = shutdown_result {
            return BatchConsole::fixed_failure(batch, err.code());
        }
        batch_console_lines(batch, run_id, rows, cancel_root, cancel_thread_id)
    }

    /// Task 5A：唯一打印边界。失败时**先**写出固定诊断再返回固定短原因
    /// （调用方随后 panic），成功时写出正式证据；两类输出互斥。
    fn write_batch_console<W: std::io::Write>(
        console: &BatchConsole,
        out: &mut W,
    ) -> Result<(), String> {
        if let Some(reason) = &console.failure {
            for line in &console.diagnostics {
                writeln!(out, "{line}")
                    .map_err(|_| format!("{reason}: diagnostic_write_failed"))?;
            }
            out.flush()
                .map_err(|_| format!("{reason}: diagnostic_write_failed"))?;
            return Err(reason.clone());
        }
        let write_err = || {
            if console.cancel_marker_committed {
                "live batch console write failed: evidence_write_failed_after_cancel_marker"
                    .to_string()
            } else {
                "live batch console write failed: evidence_write_failed".to_string()
            }
        };
        for line in console.evidence.iter().chain(&console.diagnostics) {
            writeln!(out, "{line}").map_err(|_| write_err())?;
        }
        out.flush().map_err(|_| write_err())?;
        Ok(())
    }

    /// R6（I6）：cancel 成功后才写出的交接 marker —— 只含三个字段，
    /// 不保存正文/路径。`deny_unknown_fields` 让任何额外字段都按损坏拒绝。
    #[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CancelMarker {
        cancel_run_id: String,
        thread_id: String,
        rollout_sha256: String,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct DirectoryIdentity {
        dev: u64,
        ino: u64,
    }

    impl DirectoryIdentity {
        fn from_metadata(meta: &fs::Metadata) -> Self {
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
    }

    fn directory_metadata(path: &Path) -> Result<fs::Metadata, String> {
        let meta = fs::symlink_metadata(path).map_err(|_| "handoff directory missing")?;
        if !meta.file_type().is_dir() || path.canonicalize().ok().as_deref() != Some(path) {
            return Err("handoff directory identity rejected".to_string());
        }
        Ok(meta)
    }

    fn private_directory_identity(path: &Path) -> Result<DirectoryIdentity, String> {
        let meta = directory_metadata(path)?;
        // SAFETY: geteuid 无参数，也不读取调用者提供的内存。
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid || meta.mode() & 0o777 != 0o700 {
            return Err("handoff directory identity rejected".to_string());
        }
        Ok(DirectoryIdentity::from_metadata(&meta))
    }

    fn private_file(file: &File) -> Result<fs::Metadata, String> {
        let meta = file
            .metadata()
            .map_err(|_| "handoff file metadata unavailable")?;
        // SAFETY: geteuid 无参数，也不读取调用者提供的内存。
        let uid = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.uid() != uid || meta.mode() & 0o777 != 0o600 || meta.nlink() != 1
        {
            return Err("handoff file identity rejected".to_string());
        }
        Ok(meta)
    }

    /// 锁使用一直保留的 inode。调用结束或崩溃皆由内核释放锁。
    #[derive(Debug)]
    struct CancelLock {
        file: File,
    }

    impl CancelLock {
        fn acquire_at(path: &Path) -> Result<Self, String> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .map_err(|_| "live handoff lock unavailable")?;
            private_file(&file)?;
            // SAFETY: file 持有有效 fd，flock 非阻塞，由 fd 关闭释放。
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err("another cancel/recover batch holds the live handoff lock".to_string());
            }
            let lock = Self { file };
            lock.verify_at(path)?;
            Ok(lock)
        }

        fn verify_at(&self, path: &Path) -> Result<(), String> {
            let owned = private_file(&self.file)?;
            let path = fs::symlink_metadata(path).map_err(|_| "live handoff lock disappeared")?;
            if !path.is_file()
                || DirectoryIdentity::from_metadata(&owned)
                    != DirectoryIdentity::from_metadata(&path)
            {
                return Err("live handoff lock replaced".to_string());
            }
            Ok(())
        }
    }

    #[derive(Debug, serde::Serialize, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct CancelLocator {
        name: String,
        directory: DirectoryIdentity,
    }

    impl CancelLocator {
        fn path_under(&self, coordinator: &Path) -> Result<PathBuf, String> {
            let suffix = self.name.strip_prefix(LIVE_CANCEL_PREFIX).unwrap_or("");
            if suffix.len() != 32
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            {
                return Err("cancel handoff locator rejected".to_string());
            }
            Ok(coordinator.join(&self.name))
        }

        fn read_at(coordinator: &Path) -> Result<Option<Self>, String> {
            let file = match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(coordinator.join(LIVE_CANCEL_LOCATOR))
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err("cancel handoff locator unavailable".to_string()),
            };
            private_file(&file)?;
            let mut bytes = Vec::new();
            file.take(1025)
                .read_to_end(&mut bytes)
                .map_err(|_| "cancel handoff locator unreadable")?;
            if bytes.len() > 1024 {
                return Err("cancel handoff locator oversized".to_string());
            }
            let locator: Self =
                serde_json::from_slice(&bytes).map_err(|_| "cancel handoff locator corrupt")?;
            locator.path_under(coordinator)?;
            Ok(Some(locator))
        }

        fn publish_at(&self, coordinator: &Path) -> Result<(), String> {
            use std::io::Write as _;
            // 不覆盖无法识别的文件或链接。旧 locator 的根可能是失败后已清理的根。
            Self::read_at(coordinator)?;
            let mut file = tempfile::NamedTempFile::new_in(coordinator)
                .map_err(|_| "cancel handoff locator create failed")?;
            private_file(file.as_file())?;
            let bytes = serde_json::to_vec(self).map_err(|_| "cancel handoff locator invalid")?;
            file.write_all(&bytes)
                .and_then(|()| file.as_file().sync_all())
                .map_err(|_| "cancel handoff locator write failed")?;
            file.persist(coordinator.join(LIVE_CANCEL_LOCATOR))
                .map_err(|_| "cancel handoff locator publish failed")?;
            Ok(())
        }
    }

    #[derive(Debug)]
    struct VerifiedHandoffRoot {
        path: PathBuf,
        directory: DirectoryIdentity,
        coordinator: DirectoryIdentity,
        base: DirectoryIdentity,
    }

    impl VerifiedHandoffRoot {
        fn verify(&self) -> Result<(), String> {
            let parent = self.path.parent().ok_or("handoff coordinator missing")?;
            let base = parent.parent().ok_or("handoff base missing")?;
            if DirectoryIdentity::from_metadata(&directory_metadata(base)?) != self.base
                || private_directory_identity(parent)? != self.coordinator
                || private_directory_identity(&self.path)? != self.directory
            {
                return Err("cancel handoff root replaced".to_string());
            }
            Ok(())
        }
    }

    /// 只有原子新建的根才带删除权。成功的根交给独立授权的 recover。
    #[derive(Debug)]
    struct OwnedHandoffRoot {
        root: VerifiedHandoffRoot,
        preserve: bool,
    }

    impl Drop for OwnedHandoffRoot {
        fn drop(&mut self) {
            if !self.preserve && self.root.verify().is_ok() {
                let _ = fs::remove_dir_all(&self.root.path);
            }
        }
    }

    #[derive(Debug)]
    struct LiveHandoff {
        owned: Option<OwnedHandoffRoot>,
        recovered: Option<VerifiedHandoffRoot>,
        resume_thread_id: Option<String>,
        _lock: Option<CancelLock>,
    }

    impl LiveHandoff {
        fn root(&self) -> Result<Option<&Path>, String> {
            let root = self
                .owned
                .as_ref()
                .map(|owned| &owned.root)
                .or(self.recovered.as_ref());
            if let Some(root) = root {
                root.verify()?;
                self._lock
                    .as_ref()
                    .ok_or("handoff lock missing")?
                    .verify_at(
                        &root
                            .path
                            .parent()
                            .ok_or("handoff coordinator missing")?
                            .join("handoff.lock"),
                    )?;
                return Ok(Some(&root.path));
            }
            Ok(None)
        }

        fn preserve_cancel(&mut self, run_id: &str) -> Result<(), String> {
            self.root()?;
            if let Some(owned) = self.owned.as_mut() {
                resolve_recover_handoff(&owned.root.path, run_id)?;
                owned.preserve = true;
            }
            Ok(())
        }
    }

    fn is_lower_sha256(value: &str) -> bool {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    }

    /// 36 字符小写 UUID 形状（rollout 文件名尾部即 thread id）。
    fn is_thread_id(value: &str) -> bool {
        value.len() == 36
            && value.bytes().enumerate().all(|(index, byte)| match index {
                8 | 13 | 18 | 23 => byte == b'-',
                _ => byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'),
            })
    }

    fn validate_cancel_marker(marker: &CancelMarker) -> Result<(), String> {
        if !kaya_core::codex_qualification::evidence::is_valid_run_id(&marker.cancel_run_id) {
            return Err("cancel marker run id is not a valid run id".to_string());
        }
        if !is_thread_id(&marker.thread_id) {
            return Err("cancel marker thread id is not a UUID".to_string());
        }
        if !is_lower_sha256(&marker.rollout_sha256) {
            return Err("cancel marker rollout hash is not a sha256".to_string());
        }
        Ok(())
    }

    fn cancel_marker_path(root: &std::path::Path) -> std::path::PathBuf {
        root.join(LIVE_CANCEL_MARKER)
    }

    /// 0o600 原子创建 marker（`create_new`，不覆盖既有文件）。
    fn write_cancel_marker(
        root: &std::path::Path,
        cancel_run_id: &str,
        thread_id: &str,
        rollout_sha256: &str,
    ) -> Result<(), String> {
        let marker = CancelMarker {
            cancel_run_id: cancel_run_id.to_string(),
            thread_id: thread_id.to_string(),
            rollout_sha256: rollout_sha256.to_string(),
        };
        validate_cancel_marker(&marker)?;
        let json = serde_json::to_vec(&marker)
            .map_err(|_| "cancel marker serialization failed".to_string())?;
        let path = cancel_marker_path(root);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| format!("cancel marker write: {error}"))?;
        private_file(&file)?;
        use std::io::Write;
        file.write_all(&json)
            .map_err(|error| format!("cancel marker write: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("cancel marker sync: {error}"))?;
        Ok(())
    }

    /// 严格读取并逐字比对 marker：缺失 / 非普通文件 / 超大 / 损坏 /
    /// 未知字段 / 形状非法 / cancel run id 不匹配一律 Err。
    fn read_cancel_marker(
        root: &std::path::Path,
        expected_cancel_run_id: &str,
    ) -> Result<CancelMarker, String> {
        let path = cancel_marker_path(root);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(|_| "cancel marker missing or unreadable (successful cancel required)")?;
        private_file(&file)?;
        let mut bytes = Vec::new();
        file.take(4097)
            .read_to_end(&mut bytes)
            .map_err(|_| "cancel marker unreadable")?;
        if bytes.len() > 4096 {
            return Err("cancel marker is oversized".to_string());
        }
        let marker: CancelMarker =
            serde_json::from_slice(&bytes).map_err(|_| "cancel marker is corrupt".to_string())?;
        validate_cancel_marker(&marker)?;
        if marker.cancel_run_id != expected_cancel_run_id {
            return Err(
                "cancel marker run id does not match KAYA_CODEX_P0_LIVE_CANCEL_RUN_ID".to_string(),
            );
        }
        Ok(marker)
    }

    /// 交接根下的全部普通 `.jsonl` 文件（字典序；含子目录，经 `symlink_metadata` 忽略
    /// 符号链接与非普通文件，绝不跟随外部目录或链接目标）。
    fn rollout_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut rollouts = Vec::new();
        let Ok(root_meta) = std::fs::symlink_metadata(root) else {
            return rollouts;
        };
        if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
            return rollouts;
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let ft = meta.file_type();
                if ft.is_symlink() {
                    continue;
                }
                if ft.is_dir() {
                    stack.push(path);
                } else if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                {
                    rollouts.push(path);
                }
            }
        }
        rollouts.sort();
        rollouts
    }

    /// 从持久化 rollout 文件名提取合法 thread id（尾部 36 字符 UUID）。
    fn thread_id_of(rollout: &std::path::Path) -> Option<String> {
        let stem = rollout.file_stem()?.to_str()?;
        let suffix: String = stem
            .chars()
            .rev()
            .take(36)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        is_thread_id(&suffix).then_some(suffix)
    }

    /// rollout 当前内容的 SHA-256（流式读取，不把长历史整文件读入内存）。
    fn sha256_file(path: &std::path::Path) -> Result<String, String> {
        use sha2::Digest;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|_| "rollout read failed")?;
        if !file.metadata().is_ok_and(|meta| meta.is_file()) {
            return Err("rollout identity rejected".to_string());
        }
        let mut reader = std::io::BufReader::new(file);
        let mut hasher = sha2::Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|_| "rollout read failed".to_string())?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    /// #43：cancel 批验收通过后解析：严格绑定到经验证的 `expected_thread_id`，
    /// 仅接受根内**唯一一份**匹配的普通 rollout 文件；0 份、多份或非法 thread id
    /// 一律返回固定零内容错误码（绝不回显 `thread_id`，绝不写 marker）。
    fn resolve_cancel_rollout(
        root: &std::path::Path,
        expected_thread_id: &str,
    ) -> Result<(String, String), String> {
        if !is_thread_id(expected_thread_id) {
            return Err("cancel_thread_id_invalid".to_string());
        }
        let mut matching: Vec<std::path::PathBuf> = rollout_files(root)
            .into_iter()
            .filter(|path| thread_id_of(path).as_deref() == Some(expected_thread_id))
            .collect();
        if matching.is_empty() {
            return Err("cancel_rollout_missing".to_string());
        }
        if matching.len() != 1 {
            return Err("cancel_rollout_ambiguous".to_string());
        }
        let path = matching.remove(0);
        let hash = sha256_file(&path)?;
        Ok((expected_thread_id.to_string(), hash))
    }

    /// recover 前的完整交接核验：根存在 → marker 严格读取且 cancel run id
    /// 逐字匹配 → 按 marker 的 thread id 唯一定位 rollout → 当前哈希与
    /// marker 一致。全部失败都发生在 serving / launch / 发送之前。
    fn resolve_recover_handoff(
        root: &std::path::Path,
        cancel_run_id: &str,
    ) -> Result<CancelMarker, String> {
        if !root.is_dir() {
            return Err(
                "recover requires a prior separately-authorized cancel batch on this machine"
                    .to_string(),
            );
        }
        let marker = read_cancel_marker(root, cancel_run_id)?;
        let mut matching: Vec<std::path::PathBuf> = rollout_files(root)
            .into_iter()
            .filter(|path| thread_id_of(path).as_deref() == Some(marker.thread_id.as_str()))
            .collect();
        if matching.len() != 1 {
            return Err(format!(
                "recover expects exactly one rollout for the cancelled thread, found {}",
                matching.len()
            ));
        }
        let digest = sha256_file(&matching.remove(0))?;
        if digest != marker.rollout_sha256 {
            return Err(
                "rollout hash no longer matches the cancel marker (stale marker)".to_string(),
            );
        }
        Ok(marker)
    }

    /// 在受验证的协调目录内原子预留随机根。新 locator 立即使旧交接失效，
    /// 只有当新根写出 marker 后 recover 才能使用它。
    fn begin_handoff_at(
        parent: &Path,
        batch: LiveBatch,
        cancel_run_id: Option<&str>,
    ) -> Result<LiveHandoff, String> {
        let mut handoff = LiveHandoff {
            owned: None,
            recovered: None,
            resume_thread_id: None,
            _lock: None,
        };
        if !matches!(batch, LiveBatch::Cancel | LiveBatch::Recover) {
            return Ok(handoff);
        }

        let parent = parent
            .canonicalize()
            .map_err(|_| "handoff base unavailable")?;
        let base = DirectoryIdentity::from_metadata(&directory_metadata(&parent)?);
        let coordinator = parent.join(LIVE_HANDOFF_COORDINATOR);
        if batch == LiveBatch::Cancel {
            match fs::DirBuilder::new().mode(0o700).create(&coordinator) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err("handoff coordinator create failed".to_string()),
            }
        }
        let coordinator_identity = private_directory_identity(&coordinator)?;
        handoff._lock = Some(CancelLock::acquire_at(&coordinator.join("handoff.lock"))?);
        if private_directory_identity(&coordinator)? != coordinator_identity {
            return Err("handoff coordinator replaced".to_string());
        }

        if batch == LiveBatch::Cancel {
            let name = format!("{LIVE_CANCEL_PREFIX}{}", uuid::Uuid::new_v4().simple());
            let path = coordinator.join(&name);
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|_| "cancel handoff root reservation failed")?;
            let directory = private_directory_identity(&path)?;
            handoff.owned = Some(OwnedHandoffRoot {
                root: VerifiedHandoffRoot {
                    path,
                    directory,
                    coordinator: coordinator_identity,
                    base,
                },
                preserve: false,
            });
            CancelLocator { name, directory }.publish_at(&coordinator)?;
        } else {
            let cancel_run_id =
                cancel_run_id.ok_or("recover requires KAYA_CODEX_P0_LIVE_CANCEL_RUN_ID")?;
            let locator = CancelLocator::read_at(&coordinator)?
                .ok_or("cancel marker missing (successful cancel required)")?;
            let root = VerifiedHandoffRoot {
                path: locator.path_under(&coordinator)?,
                directory: locator.directory,
                coordinator: coordinator_identity,
                base,
            };
            root.verify()
                .map_err(|_| "cancel marker root missing or replaced")?;
            let marker = resolve_recover_handoff(&root.path, cancel_run_id)?;
            handoff.resume_thread_id = Some(marker.thread_id);
            handoff.recovered = Some(root);
        }

        Ok(handoff)
    }

    fn begin_live_handoff(
        batch: LiveBatch,
        cancel_run_id: Option<&str>,
    ) -> Result<LiveHandoff, String> {
        begin_handoff_at(&std::env::temp_dir(), batch, cancel_run_id)
    }

    /// cancel 批验收 PASS 之后才按经验证的 `expected_thread_id` 写 marker，并读回复核。
    fn finalize_cancel_marker(
        root: &std::path::Path,
        cancel_run_id: &str,
        expected_thread_id: &str,
    ) -> Result<CancelMarker, String> {
        let (thread_id, rollout_sha256) = resolve_cancel_rollout(root, expected_thread_id)?;
        write_cancel_marker(root, cancel_run_id, &thread_id, &rollout_sha256)?;
        read_cancel_marker(root, cancel_run_id)
    }

    /// Task 4C R1/R6 / #43：单个 live 批次（serving + launch policy +
    /// run_model_cases_with_handoff）。有交接时复用同一 CODEX_HOME（cancel 新建 /
    /// recover 复用已验证的交接根）；未给出时（main / terminal）用 TempDir
    /// 隔离并在函数返回后自动清理。行不在此输出 —— 调用方只有在
    /// `check_batch_rows` 通过且 cancel 交接线程匹配后才写正式 EVIDENCE 日志。
    #[allow(clippy::too_many_arguments)]
    async fn run_live_batch(
        approval: &LiveRouteApproval,
        library: &LibraryRowView,
        bearer: &str,
        binary: &std::path::Path,
        artifact: &str,
        code_ref: &str,
        run_id: &str,
        limits: ProbeLimits,
        price: kaya_core::codex_qualification::live::LiveUnitPrice,
        caps: LiveRouteCaps,
        cases: Vec<LiveCase>,
        handoff: &LiveHandoff,
    ) -> (
        Result<ModelRunOutcome, kaya_core::codex_qualification::ProbeError>,
        Result<(), kaya_core::codex_qualification::ProbeError>,
    ) {
        use kaya_core::codex_qualification::ProbeError;

        let batch = with_qualification_cleanup(async {
            let token = format!(
                "kayap0_{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            let assembly = assemble_live_route(approval, library, bearer, token.clone())
                .map_err(|_| ProbeError::PolicyConfig)?;
            let serving = serve_live_gateway(LiveServingArgs {
                snapshot: assembly.snapshot,
                token: token.clone(),
                scope_id: approval.scope_id.clone(),
                limits,
                unit_price: price,
                model: approval.model_id.clone(),
                token_vault_key: format!("kayagw_{}", uuid::Uuid::new_v4().simple()),
                output_cap: kaya_core::codex_qualification::live::LIVE_OUTPUT_CAP,
            })
            .await?;
            let run_res = async {
                // main / terminal 的私有根用 TempDir 自动清理；cancel / recover 的
                // 已验证交接根由调用方持有并跨调用保留。
                let root = handoff.root().map_err(|_| ProbeError::PolicyPath)?;
                let owned_root = root
                    .is_none()
                    .then(tempfile::TempDir::new)
                    .transpose()
                    .map_err(|_| ProbeError::PolicyPath)?;
                let root = root
                    .or_else(|| owned_root.as_ref().map(tempfile::TempDir::path))
                    .ok_or(ProbeError::PolicyPath)?;
                let policy =
                    LaunchPolicy::for_private_codex(binary, root, vec![serving.front_door])?;
                let verified_artifact = policy.evidence_artifact_sha256();
                if verified_artifact != artifact {
                    return Err(ProbeError::PolicyHash);
                }
                let config = ModelProbeConfig {
                    policy,
                    state: serving.state.clone(),
                    route: RouteIdentity {
                        provider_id: approval.provider_id.clone(),
                        model_id: approval.model_id.clone(),
                        protocol: kaya_core::codex_qualification::affinity::WireProtocol::Responses,
                    },
                    alias: approval.alias.clone(),
                    run_id: run_id.to_string(),
                    code_ref: code_ref.to_string(),
                    artifact_sha256: Some(verified_artifact),
                    limits,
                    cases,
                    channel: GatewayChannel {
                        endpoint: serving.front_door,
                        token_env: GATEWAY_TOKEN_ENV,
                        token,
                        scope_id: approval.scope_id.clone(),
                    },
                    caps,
                    fault: serving.fault.clone(),
                    resume_thread_id: handoff.resume_thread_id.clone(),
                    request_shape: std::sync::Arc::clone(&serving.request_shape),
                };
                // 无论 run_model_cases_with_handoff 成功或失败都必须执行 serving.shutdown()，
                // 两者全部 Ok 才允许上层输出正式 EVIDENCE PASS 行或写 cancel marker。
                run_model_cases_with_handoff(&config).await
            }
            .await;
            let shutdown_res = serving.shutdown().await;
            Ok((run_res, shutdown_res))
        })
        .await;
        match batch {
            Ok(outcome) => outcome,
            Err(error) => (Err(error), Ok(())),
        }
    }

    // ── Task 4C R5/R6：批次/run id 选择、失败即停与交接的普通测试 ─────────

    const RUN_ID: &str = "run-abc123";
    const CANCEL_RUN_ID: &str = "cancel-run-0001";
    const OTHER_RUN_ID: &str = "other-run-0001";
    const THREAD: &str = "12345678-1234-1234-1234-123456789abc";
    const OTHER_THREAD: &str = "87654321-4321-4321-4321-cba987654321";

    fn batch_flags(
        batch: Option<&str>,
        run_id: Option<&str>,
    ) -> std::collections::BTreeMap<String, String> {
        let mut flags = std::collections::BTreeMap::new();
        if let Some(batch) = batch {
            flags.insert(LIVE_BATCH_ENV.to_string(), batch.to_string());
        }
        if let Some(run_id) = run_id {
            flags.insert(LIVE_RUN_ID_ENV.to_string(), run_id.to_string());
        }
        flags
    }

    fn recover_flags(cancel_run_id: Option<&str>) -> std::collections::BTreeMap<String, String> {
        let mut flags = batch_flags(Some("recover"), Some(RUN_ID));
        if let Some(value) = cancel_run_id {
            flags.insert(LIVE_CANCEL_RUN_ID_ENV.to_string(), value.to_string());
        }
        flags
    }

    fn row(
        case_id: &str,
        run_id: &str,
        outcome: &str,
        reason: &str,
        source: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "case_id": case_id, "run_id": run_id, "outcome": outcome,
            "reason_code": reason, "source": source
        })
    }

    fn row_with_counts(
        case_id: &str,
        run_id: &str,
        outcome: &str,
        reason: &str,
        counts: [u64; 5],
    ) -> serde_json::Value {
        serde_json::json!({
            "case_id": case_id, "run_id": run_id, "outcome": outcome,
            "reason_code": reason, "source": "live_model",
            "counts": {
                "logical_turns": counts[0],
                "upstream_requests": counts[1],
                "input_tokens": counts[2],
                "output_tokens": counts[3],
                "cost_microusd": counts[4],
            }
        })
    }

    /// 各交接测试在独立的临时父目录中，使用与生产相同的随机根和协调目录。
    struct HandoffFixture {
        _temp: tempfile::TempDir,
        root: std::path::PathBuf,
    }

    impl HandoffFixture {
        fn new() -> Self {
            let temp = tempfile::TempDir::new().expect("handoff temp");
            Self {
                root: temp.path().join("kaya-codex-p0-live-cancel"),
                _temp: temp,
            }
        }

        fn begin(
            &mut self,
            batch: LiveBatch,
            cancel_run_id: Option<&str>,
        ) -> Result<LiveHandoff, String> {
            let handoff = begin_handoff_at(self._temp.path(), batch, cancel_run_id)?;
            if let Some(root) = handoff.root()? {
                self.root = root.to_path_buf();
            }
            Ok(handoff)
        }

        fn seed_rollout(&self, thread_id: &str, body: &str) -> std::path::PathBuf {
            let dir = self.root.join("sessions/2026/11/24");
            std::fs::create_dir_all(&dir).expect("rollout dir");
            let path = dir.join(format!("rollout-2026-11-24T00-00-00-{thread_id}.jsonl"));
            std::fs::write(&path, body).expect("rollout write");
            path
        }
    }

    #[test]
    fn live_batch_is_mandatory_and_closed() {
        let run_id = "run-abc123";
        assert_eq!(
            select_live_batch(&batch_flags(None, Some(run_id))).err(),
            Some(SeamError::LiveBatch)
        );
        assert_eq!(
            select_live_batch(&batch_flags(Some(""), Some(run_id))).err(),
            Some(SeamError::LiveBatch)
        );
        for bad in [
            "Main",
            "main ",
            "all",
            "cancel,recover",
            "stream-failure",
            "stream_failure ",
        ] {
            assert_eq!(
                select_live_batch(&batch_flags(Some(bad), Some(run_id))).err(),
                Some(SeamError::LiveBatch),
                "{bad:?} must be rejected"
            );
        }
        // 闭集恰好五个；逐个名字可往返，且 case 集合非空、与 live_cases 一致。
        assert_eq!(LiveBatch::ALL.len(), 5);
        for name in [
            "main",
            "cancel",
            "recover",
            "stream_failure",
            "stream_truncated",
        ] {
            let flags = if name == "recover" {
                recover_flags(Some(CANCEL_RUN_ID))
            } else {
                batch_flags(Some(name), Some(run_id))
            };
            let selection = select_live_batch(&flags).unwrap();
            let batch = selection.batch;
            assert_eq!(batch.name(), name);
            assert_eq!(selection.run_id, run_id);
            assert_eq!(batch.cases().len(), batch.live_cases().len());
            assert!(!batch.cases().is_empty());
        }
        assert_eq!(LiveBatch::Main.cases().len(), 8);
        assert_eq!(LiveBatch::Cancel.cases(), vec!["model_cancel"]);
        assert_eq!(LiveBatch::Recover.cases(), vec!["model_recover"]);
        assert_eq!(
            LiveBatch::StreamFailure.cases(),
            vec!["model_stream_failure"]
        );
        assert_eq!(
            LiveBatch::StreamTruncated.cases(),
            vec!["model_stream_truncated"]
        );
    }

    #[test]
    fn live_run_id_is_mandatory_and_matches_the_evidence_shape() {
        assert_eq!(
            select_live_batch(&batch_flags(Some("main"), None)).err(),
            Some(SeamError::LiveRunId)
        );
        assert_eq!(
            select_live_batch(&batch_flags(Some("main"), Some(""))).err(),
            Some(SeamError::LiveRunId)
        );
        let too_long = "a".repeat(97);
        for bad in [
            "run id",
            "run/id",
            "-run",
            "run\nid",
            "run:id",
            too_long.as_str(),
        ] {
            assert_eq!(
                select_live_batch(&batch_flags(Some("main"), Some(bad))).err(),
                Some(SeamError::LiveRunId),
                "{bad:?} must be rejected"
            );
        }
        // 与 Evidence run id 校验同一实现（<=96、首字符字母数字、后续
        // [A-Za-z0-9_.-]）。
        assert!(kaya_core::codex_qualification::evidence::is_valid_run_id(
            "run_1.2-3"
        ));
        assert!(!kaya_core::codex_qualification::evidence::is_valid_run_id(
            "-run"
        ));
        assert!(!kaya_core::codex_qualification::evidence::is_valid_run_id(
            &too_long
        ));
        let max_len = format!("run-{}", "a".repeat(92));
        assert_eq!(max_len.len(), 96);
        let selected = select_live_batch(&batch_flags(Some("main"), Some(&max_len))).unwrap();
        assert_eq!(selected.run_id, max_len);
    }

    #[test]
    fn live_batch_rows_must_all_pass_and_match_the_selected_batch() {
        let main_cases = LiveBatch::Main.cases();
        let passing: Vec<_> = main_cases
            .iter()
            .map(|case| row(case, RUN_ID, "PASS", "ok", "live_model"))
            .collect();
        assert_eq!(check_batch_rows(LiveBatch::Main, RUN_ID, &passing), Ok(()));

        // 任一非 PASS/ok 都必须失败（FAIL/BLOCKED/NOT_RUN）。
        for (outcome, reason) in [
            ("FAIL", "assertion_failed"),
            ("BLOCKED", "authorization_missing"),
            ("NOT_RUN", "not_run"),
        ] {
            let mut rows = passing.clone();
            rows[0] = row(main_cases[0], RUN_ID, outcome, reason, "live_model");
            assert!(
                check_batch_rows(LiveBatch::Main, RUN_ID, &rows).is_err(),
                "{outcome} must fail the batch"
            );
        }
        // 行必须绑定本次选中的 run id（防串批；Reviewer Minor M1）。
        let mut wrong_run = passing.clone();
        wrong_run[0] = row(main_cases[0], OTHER_RUN_ID, "PASS", "ok", "live_model");
        assert!(check_batch_rows(LiveBatch::Main, RUN_ID, &wrong_run).is_err());
        let missing_run: Vec<_> = passing
            .iter()
            .map(|row| {
                let mut row = row.clone();
                row.as_object_mut().expect("row object").remove("run_id");
                row
            })
            .collect();
        assert!(check_batch_rows(LiveBatch::Main, RUN_ID, &missing_run).is_err());
        // 行必须是 live_model 来源。
        let mut wrong_source = passing.clone();
        wrong_source[0] = row(main_cases[0], RUN_ID, "PASS", "ok", "synthetic");
        assert!(check_batch_rows(LiveBatch::Main, RUN_ID, &wrong_source).is_err());

        // 缺失 / 额外 / 重复 / 错批次 都失败。
        assert!(check_batch_rows(LiveBatch::Main, RUN_ID, &passing[..7]).is_err());
        let mut extra = passing.clone();
        extra.push(row("model_cancel", RUN_ID, "PASS", "ok", "live_model"));
        assert!(check_batch_rows(LiveBatch::Main, RUN_ID, &extra).is_err());
        let mut duplicate = passing.clone();
        duplicate[1] = duplicate[0].clone();
        assert!(check_batch_rows(LiveBatch::Main, RUN_ID, &duplicate).is_err());
        assert!(check_batch_rows(LiveBatch::Cancel, RUN_ID, &passing).is_err());

        // cancel / recover / terminal 的单行 PASS 是合法完成（cancel 的
        // 预期 Unknown 结算仍按现有语义记 PASS）。
        for (batch, case_id) in [
            (LiveBatch::Cancel, "model_cancel"),
            (LiveBatch::Recover, "model_recover"),
            (LiveBatch::StreamFailure, "model_stream_failure"),
            (LiveBatch::StreamTruncated, "model_stream_truncated"),
        ] {
            assert_eq!(
                check_batch_rows(
                    batch,
                    RUN_ID,
                    &[row(case_id, RUN_ID, "PASS", "ok", "live_model")]
                ),
                Ok(())
            );
        }
    }

    #[test]
    fn failure_diagnostics_are_fixed_fields_and_counts_only() {
        let mut row = row_with_counts(
            "model_single_turn",
            RUN_ID,
            "FAIL",
            "assertion_failed",
            [1, 2, 30, 4, 38],
        );
        row["deltas"] = serde_json::json!("TOP_SECRET_COMPLETION");
        row["thread_id"] = serde_json::json!("SECRET-THREAD-ID");
        let lines = failure_diagnostic_lines(LiveBatch::Main, &[row]);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0],
            "DIAGNOSTIC batch=main case=model_single_turn outcome=FAIL \
             reason=assertion_failed turns=1 requests=2 input_tokens=30 \
             output_tokens=4 cost_microusd=38"
        );
        for forbidden in ["TOP_SECRET", "SECRET-THREAD-ID", "run_id=", "thread_id="] {
            assert!(!lines[0].contains(forbidden), "{forbidden} leaked");
        }

        // 自由文本/未知形状折叠为固定 token；只有数字计数原样保留。
        let hostile = serde_json::json!({
            "case_id": "TOP SECRET PROMPT",
            "run_id": "TOP SECRET PROMPT",
            "outcome": "TOP SECRET PROMPT",
            "reason_code": "TOP SECRET PROMPT",
            "counts": {"logical_turns": "not-a-number", "input_tokens": 7}
        });
        let line = &failure_diagnostic_lines(LiveBatch::Main, &[hostile])[0];
        assert!(line.starts_with("DIAGNOSTIC batch=main "));
        assert!(line.contains("case=unexpected"));
        assert!(line.contains("outcome=unexpected"));
        assert!(line.contains("reason=unexpected"));
        assert!(line.contains("turns=unexpected"));
        assert!(line.contains("input_tokens=7"));
        assert!(!line.contains("TOP SECRET"));
    }

    #[test]
    fn failed_batch_emits_no_evidence_and_no_cancel_marker() {
        // main：一行 FAIL → 控制台只含 DIAGNOSTIC，panic 原因是固定短码。
        let mut rows: Vec<_> = LiveBatch::Main
            .cases()
            .iter()
            .map(|case| row_with_counts(case, RUN_ID, "PASS", "ok", [1, 1, 10, 2, 12]))
            .collect();
        rows[0] = row_with_counts(
            "model_single_turn",
            RUN_ID,
            "FAIL",
            "assertion_failed",
            [1, 2, 20, 3, 24],
        );
        let console = batch_console_lines(LiveBatch::Main, RUN_ID, &rows, None, None);
        assert!(console.evidence.is_empty());
        let mut buffer = Vec::new();
        let reason = write_batch_console(&console, &mut buffer).unwrap_err();
        assert_eq!(reason, "live batch main failed: not_pass");
        let text = String::from_utf8(buffer).expect("utf8");
        assert!(!text.contains("EVIDENCE "), "{text}");
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("DIAGNOSTIC "))
                .count(),
            rows.len() + 1
        );
        assert!(text.contains("reject=not_pass"));
        assert!(text.contains("case=model_single_turn"));
        assert!(text.contains("outcome=FAIL"));

        // cancel：失败批次不产生 marker；全批 PASS 才创建并输出正式证据。
        let mut fixture = HandoffFixture::new();
        let handoff = fixture.begin(LiveBatch::Cancel, None).unwrap();
        let failed = [row_with_counts(
            "model_cancel",
            RUN_ID,
            "FAIL",
            "assertion_failed",
            [0, 1, 0, 0, 0],
        )];
        let console = batch_console_lines(
            LiveBatch::Cancel,
            RUN_ID,
            &failed,
            Some(&fixture.root),
            Some(THREAD),
        );
        let mut buffer = Vec::new();
        assert!(write_batch_console(&console, &mut buffer).is_err());
        assert!(!String::from_utf8(buffer).unwrap().contains("EVIDENCE "));
        assert!(!cancel_marker_path(&fixture.root).exists());

        fixture.seed_rollout(THREAD, "{}\n");
        let passed = [row_with_counts(
            "model_cancel",
            RUN_ID,
            "PASS",
            "ok",
            [0, 1, 0, 0, 0],
        )];
        let mut console = batch_console_lines(
            LiveBatch::Cancel,
            RUN_ID,
            &passed,
            Some(&fixture.root),
            Some(THREAD),
        );
        assert!(console.failure.is_none());
        console.record_cancellation(Some(live::CancellationEvidence {
            local_relay_drop: live::CancellationProof::Proven,
            ..Default::default()
        }));
        assert_eq!(console.evidence.len(), 2);
        let mut buffer = Vec::new();
        assert!(write_batch_console(&console, &mut buffer).is_ok());
        let text = String::from_utf8(buffer).unwrap();
        assert!(text.starts_with("EVIDENCE "));
        assert!(text.contains("EVIDENCE live batch cancel complete: 1 rows"));
        let line = text
            .lines()
            .find_map(|line| line.strip_prefix("DIAGNOSTIC model_cancel evidence="))
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(line).unwrap(),
            serde_json::json!({
                "local_relay_drop":"proven",
                "peer_disconnect":"not_proven",
                "supplier_generation_stopped":"not_proven",
                "supplier_billing_stopped":"not_proven",
            })
        );
        assert!(cancel_marker_path(&fixture.root).exists());
        drop(handoff);
    }

    fn assert_reject_is_zero_content(batch: LiveBatch, rows: &[serde_json::Value], code: &str) {
        let console = batch_console_lines(batch, RUN_ID, rows, None, None);
        assert!(console.evidence.is_empty(), "{code}");
        let mut buffer = Vec::new();
        let reason = write_batch_console(&console, &mut buffer).unwrap_err();
        let text = String::from_utf8(buffer).expect("utf8");
        assert!(text.contains(&format!("reject={code}")), "{text}");
        assert_eq!(
            reason,
            format!("live batch {} failed: {code}", batch.name())
        );
        for haystack in [&text, &reason] {
            for forbidden in ["TOP SECRET", "run_id=", "thread_id=", "EVIDENCE "] {
                assert!(
                    !haystack.contains(forbidden),
                    "{forbidden} leaked in {haystack}"
                );
            }
        }
    }

    #[test]
    fn failure_console_never_echoes_row_fields() {
        // check_batch_rows 的每个拒绝分支都不得把 row 字段带进失败报告。
        let base: Vec<_> = LiveBatch::Main
            .cases()
            .iter()
            .map(|case| row_with_counts(case, RUN_ID, "PASS", "ok", [1, 1, 10, 2, 12]))
            .collect();

        // unexpected_case：自由文本 case_id。
        let mut unexpected = base.clone();
        unexpected[0] = serde_json::json!({
            "case_id": "TOP SECRET PROMPT",
            "run_id": RUN_ID,
            "outcome": "PASS",
            "reason_code": "ok",
            "source": "live_model",
            "counts": {"logical_turns": 1, "upstream_requests": 1,
                       "input_tokens": 10, "output_tokens": 2, "cost_microusd": 12}
        });
        assert_reject_is_zero_content(LiveBatch::Main, &unexpected, "unexpected_case");

        // not_pass：合法 case id，自由文本 outcome/reason。
        let mut not_pass = base.clone();
        not_pass[0] = serde_json::json!({
            "case_id": "model_single_turn",
            "run_id": RUN_ID,
            "outcome": "TOP SECRET PROMPT",
            "reason_code": "TOP SECRET PROMPT",
            "source": "live_model",
            "counts": {"logical_turns": 1, "upstream_requests": 1,
                       "input_tokens": 10, "output_tokens": 2, "cost_microusd": 12}
        });
        assert_reject_is_zero_content(LiveBatch::Main, &not_pass, "not_pass");

        // run_mismatch：自由文本 run id 不得回显。
        let mut run_mismatch = base.clone();
        run_mismatch[0]["run_id"] = serde_json::json!("TOP SECRET PROMPT");
        assert_reject_is_zero_content(LiveBatch::Main, &run_mismatch, "run_mismatch");

        // count_mismatch：行数不符。
        assert_reject_is_zero_content(LiveBatch::Main, &base[..7], "count_mismatch");

        // source_mismatch：自由文本 source。
        let mut source = base.clone();
        source[0]["source"] = serde_json::json!("TOP SECRET PROMPT");
        assert_reject_is_zero_content(LiveBatch::Main, &source, "source_mismatch");

        // duplicate_case：重复行（case 本身合法）。
        let mut duplicate = base.clone();
        duplicate[1] = duplicate[0].clone();
        assert_reject_is_zero_content(LiveBatch::Main, &duplicate, "duplicate_case");
    }

    #[test]
    fn recover_requires_cancel_run_id_selection() {
        assert_eq!(
            select_live_batch(&recover_flags(None)).err(),
            Some(SeamError::LiveCancelRunId)
        );
        for bad in ["", "bad run", "run/id", "-run"] {
            assert_eq!(
                select_live_batch(&recover_flags(Some(bad))).err(),
                Some(SeamError::LiveCancelRunId),
                "{bad:?} must be rejected"
            );
        }
        let selection = select_live_batch(&recover_flags(Some(CANCEL_RUN_ID))).unwrap();
        assert_eq!(selection.batch, LiveBatch::Recover);
        assert_eq!(selection.run_id, RUN_ID);
        assert_eq!(selection.cancel_run_id.as_deref(), Some(CANCEL_RUN_ID));
        // 其它批次不要求 cancel run id；即使环境里带了也不参与选择。
        for name in ["main", "cancel", "stream_failure", "stream_truncated"] {
            let mut flags = batch_flags(Some(name), Some(RUN_ID));
            flags.insert(
                LIVE_CANCEL_RUN_ID_ENV.to_string(),
                CANCEL_RUN_ID.to_string(),
            );
            let selection = select_live_batch(&flags).unwrap();
            assert_eq!(selection.batch.name(), name);
            assert_eq!(selection.cancel_run_id, None);
        }
    }

    #[test]
    fn cancel_success_marker_allows_recover_and_stays_private() {
        let mut fixture = HandoffFixture::new();
        let mut cancel = fixture.begin(LiveBatch::Cancel, None).unwrap();
        let rollout = fixture.seed_rollout(THREAD, "{\"turn\":1}\n");
        // 模拟本批全部行已 PASS：只有此时才 finalize marker。
        let marker = finalize_cancel_marker(&fixture.root, CANCEL_RUN_ID, THREAD).unwrap();
        assert_eq!(marker.cancel_run_id, CANCEL_RUN_ID);
        assert_eq!(marker.thread_id, THREAD);
        assert_eq!(marker.rollout_sha256, sha256_file(&rollout).unwrap());

        // marker 只含三个字段（无正文/路径），且文件为 0o600。
        let marker_path = cancel_marker_path(&fixture.root);
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
        let mut keys: Vec<&str> = json
            .as_object()
            .expect("marker object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(keys, vec!["cancel_run_id", "rollout_sha256", "thread_id"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&marker_path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            let root_mode = std::fs::metadata(&fixture.root)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(root_mode & 0o777, 0o700);
        }
        cancel.preserve_cancel(CANCEL_RUN_ID).unwrap();
        drop(cancel);

        // 成功的 cancel marker 可被同一 cancel run id 的 recover 接受，
        // 并携带 marker 中的 thread id（而非重新猜测文件名）。
        let recover = fixture
            .begin(LiveBatch::Recover, Some(CANCEL_RUN_ID))
            .unwrap();
        assert_eq!(recover.resume_thread_id.as_deref(), Some(THREAD));
        assert_eq!(recover.root().unwrap(), Some(fixture.root.as_path()));
    }

    #[test]
    fn failed_cancel_leaves_no_valid_marker_and_invalidates_old_marker() {
        let mut fixture = HandoffFixture::new();
        // 先成功一次（模拟），确认 marker 有效。
        let mut cancel = fixture.begin(LiveBatch::Cancel, None).unwrap();
        fixture.seed_rollout(THREAD, "{}\n");
        finalize_cancel_marker(&fixture.root, CANCEL_RUN_ID, THREAD).unwrap();
        cancel.preserve_cancel(CANCEL_RUN_ID).unwrap();
        drop(cancel);
        assert!(fixture
            .begin(LiveBatch::Recover, Some(CANCEL_RUN_ID))
            .is_ok());

        // 第二次 cancel 开始即重建根并让旧 marker 失效；随后该批失败
        // （模拟：不 finalize），不得留下任何有效 marker。
        let cancel = fixture.begin(LiveBatch::Cancel, None).unwrap();
        assert!(!cancel_marker_path(&fixture.root).exists());
        fixture.seed_rollout(THREAD, "{}\n");
        drop(cancel);
        let error = fixture
            .begin(LiveBatch::Recover, Some(CANCEL_RUN_ID))
            .unwrap_err();
        assert!(error.contains("cancel marker"), "{error}");

        // 没有 rollout 时 finalize 直接失败，也不写 marker。
        let cancel = fixture.begin(LiveBatch::Cancel, None).unwrap();
        let error = finalize_cancel_marker(&fixture.root, CANCEL_RUN_ID, THREAD).unwrap_err();
        assert!(error.contains("rollout"), "{error}");
        assert!(!cancel_marker_path(&fixture.root).exists());
        drop(cancel);
        assert!(fixture
            .begin(LiveBatch::Recover, Some(CANCEL_RUN_ID))
            .is_err());
    }

    #[test]
    fn mismatched_or_stale_markers_are_rejected_before_serving() {
        let mut fixture = HandoffFixture::new();
        let mut cancel = fixture.begin(LiveBatch::Cancel, None).unwrap();
        let rollout = fixture.seed_rollout(THREAD, "{\"turn\":1}\n");
        finalize_cancel_marker(&fixture.root, CANCEL_RUN_ID, THREAD).unwrap();
        cancel.preserve_cancel(CANCEL_RUN_ID).unwrap();
        drop(cancel);

        // 授权 mismatch：recover 的 cancel run id 与 marker 不逐字相同。
        let error = fixture
            .begin(LiveBatch::Recover, Some(OTHER_RUN_ID))
            .unwrap_err();
        assert!(error.contains("does not match"), "{error}");

        // 陈旧：marker 写出后 rollout 又变化，当前哈希与 marker 不一致。
        std::fs::write(&rollout, "{\"turn\":1,\"more\":true}\n").unwrap();
        let error = fixture
            .begin(LiveBatch::Recover, Some(CANCEL_RUN_ID))
            .unwrap_err();
        assert!(error.contains("stale marker"), "{error}");

        // marker 指向的 thread id 在根内找不到唯一 rollout。
        std::fs::remove_file(&rollout).unwrap();
        let error = fixture
            .begin(LiveBatch::Recover, Some(CANCEL_RUN_ID))
            .unwrap_err();
        assert!(error.contains("exactly one rollout"), "{error}");
    }

    #[test]
    fn corrupt_markers_are_rejected_before_serving() {
        let mut fixture = HandoffFixture::new();
        let cancel = fixture.begin(LiveBatch::Cancel, None).unwrap();
        fixture.seed_rollout(THREAD, "{}\n");
        let marker_path = cancel_marker_path(&fixture.root);
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&marker_path)
            .unwrap();
        let hash = "a".repeat(64);
        let cases = [
            "not json".to_string(),
            format!(
                r#"{{"cancel_run_id":"{CANCEL_RUN_ID}","thread_id":"{THREAD}","rollout_sha256":"{hash}","extra":1}}"#
            ),
            format!(r#"{{"cancel_run_id":"{CANCEL_RUN_ID}","thread_id":"{THREAD}"}}"#),
            format!(
                r#"{{"cancel_run_id":"{CANCEL_RUN_ID}","thread_id":"not-a-uuid","rollout_sha256":"{hash}"}}"#
            ),
            format!(
                r#"{{"cancel_run_id":"{CANCEL_RUN_ID}","thread_id":"{THREAD}","rollout_sha256":"{}"}}"#,
                "A".repeat(64)
            ),
            format!(
                r#"{{"cancel_run_id":"bad run","thread_id":"{THREAD}","rollout_sha256":"{hash}"}}"#
            ),
        ];
        for content in cases {
            std::fs::write(&marker_path, &content).unwrap();
            assert!(
                read_cancel_marker(&fixture.root, CANCEL_RUN_ID).is_err(),
                "{content} must be rejected"
            );
        }
        // marker 路径不是普通文件。
        std::fs::remove_file(&marker_path).unwrap();
        std::fs::create_dir_all(&marker_path).unwrap();
        assert!(read_cancel_marker(&fixture.root, CANCEL_RUN_ID).is_err());
        std::fs::remove_dir(&marker_path).unwrap();

        // 形状合法但引用另一 thread 的 marker：本根没有它的 rollout。
        write_cancel_marker(&fixture.root, CANCEL_RUN_ID, OTHER_THREAD, &hash).unwrap();
        let error = resolve_recover_handoff(&fixture.root, CANCEL_RUN_ID).unwrap_err();
        drop(cancel);
        assert!(error.contains("exactly one rollout"), "{error}");
    }

    #[test]
    fn handoff_lock_rejects_concurrent_cancel_and_recover() {
        let mut fixture = HandoffFixture::new();
        let cancel = fixture.begin(LiveBatch::Cancel, None).unwrap();
        // 第二个 cancel 与并发的 recover 都在发送前被同一把锁拒绝。
        let error = fixture.begin(LiveBatch::Cancel, None).unwrap_err();
        assert!(error.contains("live handoff lock"), "{error}");
        let error = fixture
            .begin(LiveBatch::Recover, Some(CANCEL_RUN_ID))
            .unwrap_err();
        assert!(error.contains("live handoff lock"), "{error}");
        // Drop 释放锁后可重新抢占。
        drop(cancel);
        let again = fixture.begin(LiveBatch::Cancel, None).unwrap();
        assert!(again.root().unwrap().is_some());
    }

    #[test]
    fn cancel_preserves_preexisting_handoff_directory() {
        let mut fixture = HandoffFixture::new();
        std::fs::create_dir(&fixture.root).unwrap();
        let legacy_root = fixture.root.clone();
        let canary = legacy_root.join("canary");
        std::fs::write(&canary, b"preexisting directory").unwrap();

        let cancel = fixture.begin(LiveBatch::Cancel, None).unwrap();
        assert_eq!(std::fs::read(&canary).unwrap(), b"preexisting directory");
        assert_ne!(cancel.root().unwrap(), Some(legacy_root.as_path()));
    }

    #[test]
    fn cancel_preserves_fixed_files_links_and_stale_runs() {
        let temp = tempfile::tempdir().unwrap();
        let old_root = temp.path().join("kaya-codex-p0-live-cancel");
        fs::write(&old_root, b"unrelated file").unwrap();
        let canceled = begin_handoff_at(temp.path(), LiveBatch::Cancel, None).unwrap();
        let stale_path = canceled.root().unwrap().unwrap().to_path_buf();
        let stale_canary = stale_path.join("canary");
        fs::write(&stale_canary, b"abandoned run").unwrap();
        // 模拟进程崩溃后，内核释放锁，但没有运行目录的所有权守卫。
        let LiveHandoff { owned, _lock, .. } = canceled;
        std::mem::forget(owned);
        drop(_lock);
        assert_eq!(fs::read(&old_root).unwrap(), b"unrelated file");

        fs::remove_file(&old_root).unwrap();
        std::os::unix::fs::symlink(&stale_path, &old_root).unwrap();
        let new_run = begin_handoff_at(temp.path(), LiveBatch::Cancel, None).unwrap();
        let new_path = new_run.root().unwrap().unwrap().to_path_buf();
        assert_ne!(new_path, stale_path);
        drop(new_run);
        assert!(!new_path.exists());
        assert_eq!(fs::read_link(&old_root).unwrap(), stale_path);
        assert_eq!(fs::read(&stale_canary).unwrap(), b"abandoned run");
    }

    #[test]
    fn handoff_rejects_replaced_run_and_does_not_delete_it() {
        let temp = tempfile::tempdir().unwrap();
        let handoff = begin_handoff_at(temp.path(), LiveBatch::Cancel, None).unwrap();
        let root = handoff.root().unwrap().unwrap().to_path_buf();
        let moved = root.with_extension("moved");
        fs::rename(&root, &moved).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let canary = root.join("canary");
        fs::write(&canary, b"replacement directory").unwrap();
        assert!(handoff.root().is_err());
        drop(handoff);
        assert_eq!(fs::read(&canary).unwrap(), b"replacement directory");
        assert!(begin_handoff_at(temp.path(), LiveBatch::Recover, Some(CANCEL_RUN_ID)).is_err());
    }

    #[test]
    fn handoff_rejects_lock_replacement_before_launch() {
        use std::io::Write as _;

        let temp = tempfile::tempdir().unwrap();
        let handoff = begin_handoff_at(temp.path(), LiveBatch::Cancel, None).unwrap();
        let root = handoff.root().unwrap().unwrap().to_path_buf();
        let lock_path = root.parent().unwrap().join("handoff.lock");
        fs::rename(&lock_path, lock_path.with_extension("original")).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)
            .unwrap()
            .write_all(b"new lock inode")
            .unwrap();
        assert!(handoff.root().is_err());
        drop(handoff);
        assert_eq!(fs::read(&lock_path).unwrap(), b"new lock inode");
    }

    #[test]
    fn handoff_rejects_foreign_coordinator_and_locator_without_writes() {
        let temp = tempfile::tempdir().unwrap();
        let coordinator = temp.path().join(LIVE_HANDOFF_COORDINATOR);
        let outside = tempfile::tempdir().unwrap();
        let outside_canary = outside.path().join("canary");
        fs::write(&outside_canary, b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), &coordinator).unwrap();
        assert!(begin_handoff_at(temp.path(), LiveBatch::Cancel, None).is_err());
        assert_eq!(fs::read(&outside_canary).unwrap(), b"outside");

        fs::remove_file(&coordinator).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&coordinator)
            .unwrap();
        let locator = coordinator.join(LIVE_CANCEL_LOCATOR);
        std::os::unix::fs::symlink(&outside_canary, &locator).unwrap();
        assert!(begin_handoff_at(temp.path(), LiveBatch::Cancel, None).is_err());
        assert_eq!(fs::read_link(&locator).unwrap(), outside_canary);
        assert_eq!(fs::read(&outside_canary).unwrap(), b"outside");
    }

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "authorized Codex P0 live batch only (one batch per invocation): requires KAYA_LIVE_AGENT_TESTS=1 + KAYA_CODEX_P0_LIVE=1 + KAYA_CODEX_P0_PRIVATE=1 + CODEX_P0_PRIVATE_BIN + KAYA_CODEX_P0_LIVE_BATCH={main|cancel|recover|stream_failure|stream_truncated} + KAYA_CODEX_P0_LIVE_RUN_ID + KAYA_CODEX_P0_LIVE_CANCEL_RUN_ID (recover only) + KAYA_CODEX_P0_LIVE_{PROVIDER_ID,MODEL_ID,ALIAS,SCOPE_ID,REVISION,BASE_URL,ARTIFACT_SHA256,CODE_REF,LIMIT_TURNS,LIMIT_REQUESTS,LIMIT_INPUT,LIMIT_OUTPUT,LIMIT_COST_MICROUSD,PRICE_INPUT_MICROUSD,PRICE_OUTPUT_MICROUSD}"]
    async fn live_model_cases_authorized_batch() {
        // 1) 三个 opt-in 与五项上限（与 kaya-core 同一道门）。
        let flags: std::collections::BTreeMap<String, String> = [
            "KAYA_LIVE_AGENT_TESTS",
            "KAYA_CODEX_P0_LIVE",
            "KAYA_CODEX_P0_PRIVATE",
            "CODEX_P0_PRIVATE_BIN",
            LIVE_BATCH_ENV,
            LIVE_RUN_ID_ENV,
            LIVE_CANCEL_RUN_ID_ENV,
        ]
        .into_iter()
        .filter_map(|key| {
            std::env::var(key)
                .ok()
                .map(|value| (key.to_string(), value))
        })
        .collect();
        // Task 4C R5/R6：授权批次、run id 与（recover 的）cancel run id 在
        // **任何** keychain/装配/发送之前强制选择；缺失或未知值 fail-closed
        // （零发送），每次调用只跑一批。
        let selection = select_live_batch(&flags)
            .unwrap_or_else(|error| panic!("authorized live batch rejected: {}", error.code()));
        let (batch, run_id) = (selection.batch, selection.run_id);
        let limits = ProbeLimits {
            logical_turns: env_required("KAYA_CODEX_P0_LIVE_LIMIT_TURNS")
                .parse()
                .unwrap(),
            upstream_requests: env_required("KAYA_CODEX_P0_LIVE_LIMIT_REQUESTS")
                .parse()
                .unwrap(),
            input_tokens: env_required("KAYA_CODEX_P0_LIVE_LIMIT_INPUT")
                .parse()
                .unwrap(),
            output_tokens: env_required("KAYA_CODEX_P0_LIVE_LIMIT_OUTPUT")
                .parse()
                .unwrap(),
            cost_microusd: env_required("KAYA_CODEX_P0_LIVE_LIMIT_COST_MICROUSD")
                .parse()
                .unwrap(),
        };
        assert_eq!(
            kaya_core::codex_qualification::live::evaluate_live_gate(&flags, &limits),
            Ok(true),
            "all three opt-ins and five enforceable limits are required"
        );
        // I6：cancel/recover 的交接准备（共用锁、旧 marker 失效、marker 与
        // rollout 哈希核验）也在 keychain 之前完成；失败即零 keychain、
        // 零装配、零发送。
        let mut handoff = begin_live_handoff(batch, selection.cancel_run_id.as_deref())
            .unwrap_or_else(|reason| {
                panic!(
                    "live batch {} handoff rejected before serving: {reason}",
                    batch.name()
                )
            });
        // 2) N2：经既有只读路径取得真实 provider/model 行（库文件路径可用
        //    KAYA_CODEX_P0_LIVE_LIBRARY 覆盖，缺省 ~/.kaya/model-library.json；
        //    只读、非敏感、零凭据），批准期望值与库行逐字一致才可装配。
        //    发送期 bearer 解析（本函数体内才发生真实 keychain 读取；
        //    注册态与 CI 永不执行到这里）。
        let library_path = std::env::var("KAYA_CODEX_P0_LIVE_LIBRARY").map_or_else(
            |_| crate::model_library::store_path().expect("model library path"),
            std::path::PathBuf::from,
        );
        let provider_id = env_required("KAYA_CODEX_P0_LIVE_PROVIDER_ID");
        let model_id = env_required("KAYA_CODEX_P0_LIVE_MODEL_ID");
        let library = super::seam::load_library_row(&library_path, &provider_id, &model_id)
            .expect("library row must load and match the approved provider/model");
        let approval = LiveRouteApproval {
            provider_id,
            model_id,
            protocol: Protocol::OpenAiResponses,
            alias: env_required("KAYA_CODEX_P0_LIVE_ALIAS"),
            revision: env_required("KAYA_CODEX_P0_LIVE_REVISION"),
            base_url: env_required("KAYA_CODEX_P0_LIVE_BASE_URL"),
            scope_id: env_required("KAYA_CODEX_P0_LIVE_SCOPE_ID"),
        };
        let bearer = resolve_live_bearer(&approval.provider_id).expect("bearer resolution");
        let price = kaya_core::codex_qualification::live::LiveUnitPrice {
            input_microusd: env_required("KAYA_CODEX_P0_LIVE_PRICE_INPUT_MICROUSD")
                .parse()
                .unwrap(),
            output_microusd: env_required("KAYA_CODEX_P0_LIVE_PRICE_OUTPUT_MICROUSD")
                .parse()
                .unwrap(),
        };
        let code_ref = env_required("KAYA_CODEX_P0_LIVE_CODE_REF");
        let artifact = env_required("KAYA_CODEX_P0_LIVE_ARTIFACT_SHA256");
        let binary = std::path::PathBuf::from(env_required("CODEX_P0_PRIVATE_BIN"));
        // Task 4C：DeepSeek 公开路由改走 positive compact/image（真实
        // `thread/compact/start` 与合法 inline image 都被私有 artifact 接受；
        // 负向分支不是本 route 的事实）。批次能力由 `LiveBatch::caps` 给出。
        // Task 4C R1/R5/R6：真实 artifact 的 `turn/interrupt` 会中止上游流 →
        // cancel 恒以 Unknown 封批，因此 12 case 拆为 5 个**独立授权**批次；
        // 每次调用只执行 `KAYA_CODEX_P0_LIVE_BATCH` 选中的一个批次：
        //   main（8 case 子集）/ cancel / recover（读取 cancel 的 success
        //   marker 与 rollout 哈希）/ stream_failure / stream_truncated。
        let (run_res, shutdown_res) = run_live_batch(
            &approval,
            &library,
            &bearer,
            &binary,
            &artifact,
            &code_ref,
            &run_id,
            limits,
            price,
            batch.caps(),
            batch.live_cases(),
            &handoff,
        )
        .await;
        // Task 4C R5/R6 + Task 5A + #33 + #43：仅当 run_model_cases_with_handoff（含
        // session.close）与 serving.shutdown 全部成功、逐行验收通过且 cancel 交接线程唯一
        // 匹配 rollout 后，才允许输出正式 `EVIDENCE` 行或写入 cancel marker。
        let cancellation = run_res
            .as_ref()
            .ok()
            .and_then(|outcome| outcome.cancel_evidence);
        let serialized_outcome: Result<
            (Vec<serde_json::Value>, Option<String>),
            kaya_core::codex_qualification::ProbeError,
        > = run_res.map(|outcome| {
            let rows = outcome
                .rows
                .iter()
                .map(|row| serde_json::to_value(row).expect("evidence row serializes"))
                .collect();
            (rows, outcome.cancel_thread_id)
        });
        let mut console = batch_console_for_result(
            batch,
            &run_id,
            serialized_outcome
                .as_ref()
                .map(|(rows, cancel_thread)| (rows.as_slice(), cancel_thread.as_deref()))
                .map_err(|err| *err),
            shutdown_res,
            handoff.root().expect("live handoff root identity"),
        );
        if console.failure.is_none() {
            handoff
                .preserve_cancel(&run_id)
                .expect("cancel handoff confirmation");
        }
        console.record_cancellation(cancellation);
        let mut out = std::io::stderr();
        if let Err(reason) = write_batch_console(&console, &mut out) {
            panic!("{reason}");
        }
        drop(handoff);
    }

    #[test]
    fn failed_batch_shutdown_or_reclaim_blocks_evidence_pass_and_cancel_marker() {
        let fixture = HandoffFixture::new();
        std::fs::create_dir_all(&fixture.root).expect("fixture root");
        let _rollout = fixture.seed_rollout(THREAD, "synthetic-rollout\n");
        let pass_rows = vec![row_with_counts(
            "model_cancel",
            CANCEL_RUN_ID,
            "PASS",
            "ok",
            [0, 1, 0, 0, 0],
        )];

        // 1) serving.shutdown() 失败：即使业务行全部 PASS，仍严禁输出 EVIDENCE 或写 cancel marker。
        let console_shutdown = batch_console_for_result(
            LiveBatch::Cancel,
            CANCEL_RUN_ID,
            Ok((pass_rows.as_slice(), Some(THREAD))),
            Err(kaya_core::codex_qualification::ProbeError::FixtureStop),
            Some(&fixture.root),
        );
        assert!(
            console_shutdown.evidence.is_empty(),
            "failed shutdown must emit zero EVIDENCE PASS lines"
        );
        assert!(console_shutdown.failure.is_some());
        let mut buf = Vec::new();
        assert!(write_batch_console(&console_shutdown, &mut buf).is_err());
        let text = String::from_utf8(buf).unwrap();
        assert!(!text.contains("EVIDENCE"));
        assert!(
            !cancel_marker_path(&fixture.root).exists(),
            "failed shutdown must never create cancel marker"
        );

        // 2) run_model_cases / session.close() 失败（ReclaimUnconfirmed）：同样零 EVIDENCE、零 marker。
        let console_reclaim = batch_console_for_result(
            LiveBatch::Cancel,
            CANCEL_RUN_ID,
            Err(kaya_core::codex_qualification::ProbeError::ReclaimUnconfirmed),
            Ok(()),
            Some(&fixture.root),
        );
        assert!(console_reclaim.evidence.is_empty());
        assert!(console_reclaim.failure.is_some());
        assert!(!cancel_marker_path(&fixture.root).exists());

        // 3) 对照：两者均 Ok 且行验收通过且 cancel_thread_id 唯一匹配时，才输出 EVIDENCE 并创建 cancel marker。
        let console_ok = batch_console_for_result(
            LiveBatch::Cancel,
            CANCEL_RUN_ID,
            Ok((pass_rows.as_slice(), Some(THREAD))),
            Ok(()),
            Some(&fixture.root),
        );
        assert!(console_ok.failure.is_none());
        assert_eq!(console_ok.evidence.len(), 2);
        assert!(cancel_marker_path(&fixture.root).exists());
    }

    // ── #43：cancel marker 必须严格绑定到经验证的 canceled thread ──────────

    #[test]
    fn cancel_marker_binds_strictly_to_verified_canceled_thread_only() {
        // 1) 根内同时存在 THREAD 与字典序更大的 OTHER_THREAD：必须严格绑定到 THREAD，
        //    绝不能按字典序 pop() 误绑定到 OTHER_THREAD。
        let mut fixture = HandoffFixture::new();
        let cancel = fixture.begin(LiveBatch::Cancel, None).unwrap();
        let expected_rollout = fixture.seed_rollout(THREAD, "{\"turn\":\"canceled\"}\n");
        let _other_rollout = fixture.seed_rollout(OTHER_THREAD, "{\"turn\":\"background\"}\n");
        let pass_rows = vec![row_with_counts(
            "model_cancel",
            CANCEL_RUN_ID,
            "PASS",
            "ok",
            [0, 1, 0, 0, 0],
        )];
        let console = batch_console_for_result(
            LiveBatch::Cancel,
            CANCEL_RUN_ID,
            Ok((pass_rows.as_slice(), Some(THREAD))),
            Ok(()),
            Some(&fixture.root),
        );
        assert!(console.failure.is_none());
        assert_eq!(console.evidence.len(), 2);
        let marker = read_cancel_marker(&fixture.root, CANCEL_RUN_ID).unwrap();
        assert_eq!(marker.thread_id, THREAD);
        assert_eq!(
            marker.rollout_sha256,
            sha256_file(&expected_rollout).unwrap()
        );
        drop(cancel);

        // 2) 根内仅有 OTHER_THREAD，不存在 expected THREAD：fail-closed，零 marker、零 EVIDENCE、不回显 thread_id。
        let mut fixture2 = HandoffFixture::new();
        let cancel2 = fixture2.begin(LiveBatch::Cancel, None).unwrap();
        fixture2.seed_rollout(OTHER_THREAD, "{\"turn\":\"other\"}\n");
        let err = resolve_cancel_rollout(&fixture2.root, THREAD).unwrap_err();
        assert_eq!(err, "cancel_rollout_missing");
        assert!(!err.contains(THREAD) && !err.contains(OTHER_THREAD));
        let console_missing = batch_console_lines(
            LiveBatch::Cancel,
            CANCEL_RUN_ID,
            &pass_rows,
            Some(&fixture2.root),
            Some(THREAD),
        );
        assert!(console_missing.evidence.is_empty());
        assert!(console_missing.failure.is_some());
        assert!(!cancel_marker_path(&fixture2.root).exists());
        let mut buf = Vec::new();
        let reason = write_batch_console(&console_missing, &mut buf).unwrap_err();
        let text = String::from_utf8(buf).unwrap();
        assert!(!text.contains("EVIDENCE "));
        assert!(!text.contains(THREAD) && !reason.contains(THREAD));
        drop(cancel2);

        // 3) 同一 expected THREAD 存在两份重复 rollout：fail-closed（cancel_rollout_ambiguous），零 marker、零 EVIDENCE。
        let mut fixture3 = HandoffFixture::new();
        let cancel3 = fixture3.begin(LiveBatch::Cancel, None).unwrap();
        fixture3.seed_rollout(THREAD, "{\"copy\":1}\n");
        let second_dir = fixture3.root.join("sessions/2026/11/25");
        std::fs::create_dir_all(&second_dir).unwrap();
        std::fs::write(
            second_dir.join(format!("rollout-2026-11-25T00-00-00-{THREAD}.jsonl")),
            "{\"copy\":2}\n",
        )
        .unwrap();
        let err_dup = resolve_cancel_rollout(&fixture3.root, THREAD).unwrap_err();
        assert_eq!(err_dup, "cancel_rollout_ambiguous");
        assert!(!err_dup.contains(THREAD));
        let console_dup = batch_console_lines(
            LiveBatch::Cancel,
            CANCEL_RUN_ID,
            &pass_rows,
            Some(&fixture3.root),
            Some(THREAD),
        );
        assert!(console_dup.evidence.is_empty());
        assert!(console_dup.failure.is_some());
        assert!(!cancel_marker_path(&fixture3.root).exists());
        drop(cancel3);

        // 4) cancel_thread_id == None 或格式非法：fail-closed，零 marker、零 EVIDENCE，绝不回显原始值。
        let mut fixture4 = HandoffFixture::new();
        let cancel4 = fixture4.begin(LiveBatch::Cancel, None).unwrap();
        fixture4.seed_rollout(THREAD, "{}\n");
        let console_none = batch_console_lines(
            LiveBatch::Cancel,
            CANCEL_RUN_ID,
            &pass_rows,
            Some(&fixture4.root),
            None,
        );
        assert!(console_none.evidence.is_empty());
        assert_eq!(
            console_none.failure.as_deref(),
            Some("live batch cancel failed: cancel_thread_id_missing")
        );
        assert!(!cancel_marker_path(&fixture4.root).exists());

        let hostile_thread = "TOP-SECRET-MALFORMED-THREAD";
        let err_bad = resolve_cancel_rollout(&fixture4.root, hostile_thread).unwrap_err();
        assert_eq!(err_bad, "cancel_thread_id_invalid");
        assert!(!err_bad.contains(hostile_thread));
        let console_bad = batch_console_lines(
            LiveBatch::Cancel,
            CANCEL_RUN_ID,
            &pass_rows,
            Some(&fixture4.root),
            Some(hostile_thread),
        );
        assert!(console_bad.evidence.is_empty());
        assert_eq!(
            console_bad.failure.as_deref(),
            Some("live batch cancel failed: cancel_thread_id_invalid")
        );
        let mut buf = Vec::new();
        let reason = write_batch_console(&console_bad, &mut buf).unwrap_err();
        let text = String::from_utf8(buf).unwrap();
        assert!(!text.contains(hostile_thread) && !reason.contains(hostile_thread));
        assert!(!text.contains("EVIDENCE "));
        assert!(!cancel_marker_path(&fixture4.root).exists());
        drop(cancel4);

        // 5) 符号链接伪造的 rollout 文件必须被 symlink_metadata 忽略，不得通过匹配。
        #[cfg(unix)]
        {
            let mut fixture5 = HandoffFixture::new();
            let cancel5 = fixture5.begin(LiveBatch::Cancel, None).unwrap();
            let outside = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(outside.path(), "{\"symlinked\":true}\n").unwrap();
            let dir = fixture5.root.join("sessions/2026/11/24");
            std::fs::create_dir_all(&dir).unwrap();
            let link = dir.join(format!("rollout-2026-11-24T00-00-00-{THREAD}.jsonl"));
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            let err_sym = resolve_cancel_rollout(&fixture5.root, THREAD).unwrap_err();
            assert_eq!(err_sym, "cancel_rollout_missing");
            assert!(!cancel_marker_path(&fixture5.root).exists());
            drop(cancel5);
        }
    }

    #[test]
    fn write_batch_console_propagates_write_and_flush_errors_with_distinct_fixed_codes() {
        struct FailingWriter {
            fail_on_write: bool,
            fail_on_flush: bool,
        }

        impl std::io::Write for FailingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.fail_on_write {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "sensitive internal write path /tmp/secret",
                    ))
                } else {
                    Ok(buf.len())
                }
            }

            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail_on_flush {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "sensitive internal flush path /tmp/secret",
                    ))
                } else {
                    Ok(())
                }
            }
        }

        let main_rows: Vec<_> = LiveBatch::Main
            .cases()
            .iter()
            .map(|case| row_with_counts(case, RUN_ID, "PASS", "ok", [1, 1, 10, 2, 12]))
            .collect();
        let main_console = batch_console_lines(LiveBatch::Main, RUN_ID, &main_rows, None, None);
        assert!(main_console.failure.is_none());

        let write_err = write_batch_console(
            &main_console,
            &mut FailingWriter {
                fail_on_write: true,
                fail_on_flush: false,
            },
        )
        .unwrap_err();
        assert_eq!(
            write_err,
            "live batch console write failed: evidence_write_failed"
        );
        assert!(!write_err.contains("secret"));

        let flush_err = write_batch_console(
            &main_console,
            &mut FailingWriter {
                fail_on_write: false,
                fail_on_flush: true,
            },
        )
        .unwrap_err();
        assert_eq!(flush_err, write_err);

        let mut fixture = HandoffFixture::new();
        let handoff = fixture.begin(LiveBatch::Cancel, None).unwrap();
        fixture.seed_rollout(THREAD, "{}\n");
        let cancel_rows = [row_with_counts(
            "model_cancel",
            RUN_ID,
            "PASS",
            "ok",
            [0, 1, 0, 0, 0],
        )];
        let cancel_console = batch_console_lines(
            LiveBatch::Cancel,
            RUN_ID,
            &cancel_rows,
            Some(&fixture.root),
            Some(THREAD),
        );
        assert!(cancel_console.failure.is_none());
        assert!(cancel_marker_path(&fixture.root).exists());

        let cancel_write_err = write_batch_console(
            &cancel_console,
            &mut FailingWriter {
                fail_on_write: true,
                fail_on_flush: false,
            },
        )
        .unwrap_err();
        assert_eq!(
            cancel_write_err,
            "live batch console write failed: evidence_write_failed_after_cancel_marker"
        );
        assert_ne!(cancel_write_err, write_err);

        let cancel_flush_err = write_batch_console(
            &cancel_console,
            &mut FailingWriter {
                fail_on_write: false,
                fail_on_flush: true,
            },
        )
        .unwrap_err();
        assert_eq!(cancel_flush_err, cancel_write_err);

        let failed_console = BatchConsole::fixed_failure(LiveBatch::Main, "not_pass");
        let diag_err = write_batch_console(
            &failed_console,
            &mut FailingWriter {
                fail_on_write: false,
                fail_on_flush: true,
            },
        )
        .unwrap_err();
        assert_eq!(
            diag_err,
            "live batch main failed: not_pass: diagnostic_write_failed"
        );
        drop(handoff);
    }
}
