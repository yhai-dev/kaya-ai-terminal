use super::*;
use crate::auth_region::staging_oauth_bridge_configured_with;

static TEST_STAGING_USERS_BASE: parking_lot::Mutex<Option<String>> = parking_lot::Mutex::new(None);
static TEST_RAW_AUTH_STORE: parking_lot::Mutex<
    Option<std::collections::HashMap<(u8, bool), String>>,
> = parking_lot::Mutex::new(None);

pub(super) fn test_staging_users_base() -> Option<String> {
    TEST_STAGING_USERS_BASE.lock().clone()
}

pub(super) fn has_test_raw_store() -> bool {
    TEST_RAW_AUTH_STORE.lock().is_some()
}

pub(super) fn try_raw_load(
    region: Region,
    staging: bool,
) -> Option<Result<Option<String>, String>> {
    TEST_RAW_AUTH_STORE
        .lock()
        .as_ref()
        .map(|m| Ok(m.get(&(region.as_u8(), staging)).cloned()))
}

pub(super) fn try_raw_store(
    region: Region,
    staging: bool,
    value: &str,
) -> Option<Result<(), String>> {
    TEST_RAW_AUTH_STORE.lock().as_mut().map(|m| {
        m.insert((region.as_u8(), staging), value.to_string());
        Ok(())
    })
}

pub(super) fn try_raw_clear(region: Region, staging: bool) -> Option<Result<(), String>> {
    TEST_RAW_AUTH_STORE.lock().as_mut().map(|m| {
        m.remove(&(region.as_u8(), staging));
        Ok(())
    })
}

pub(super) fn try_raw_clear_if_matches(
    region: Region,
    staging: bool,
    expected: &str,
) -> Option<Result<bool, String>> {
    TEST_RAW_AUTH_STORE.lock().as_mut().map(|m| {
        let key = (region.as_u8(), staging);
        if m.get(&key).map(String::as_str) == Some(expected) {
            m.remove(&key);
            Ok(true)
        } else {
            Ok(false)
        }
    })
}

fn assert_oauth_state_untouched(st: &AuthState) {
    assert!(!st.staging.load(Ordering::Relaxed));
    assert!(st.pending_login_since.lock().is_none());
    assert!(st.pending_login_provider.lock().is_none());
    assert_eq!(st.builtin_environment_epoch.load(Ordering::SeqCst), 0);
}

#[test]
fn oauth_launch_preconditions_enforces_region_and_staging_bridge_isolation() {
    assert!(check_oauth_launch_preconditions(
        Region::Cn,
        Region::Intl,
        false,
        false,
        "auth_start_github"
    )
    .unwrap_err()
    .contains("intl-only"));
    assert!(check_oauth_launch_preconditions(
        Region::Cn,
        Region::Cn,
        false,
        false,
        "auth_start_wechat"
    )
    .is_ok());
    assert!(check_oauth_launch_preconditions(
        Region::Intl,
        Region::Intl,
        false,
        false,
        "auth_start_github"
    )
    .is_ok());
    let cn_err =
        check_oauth_launch_preconditions(Region::Cn, Region::Cn, true, false, "auth_start_wechat")
            .unwrap_err();
    assert!(
        cn_err.contains("staging_oauth_unconfigured")
            && cn_err.contains("KAYA_STAGING_USERS_BASE")
            && cn_err.contains("kaya-dev://"),
        "{cn_err}"
    );
    let intl_err = check_oauth_launch_preconditions(
        Region::Intl,
        Region::Intl,
        true,
        false,
        "auth_start_google",
    )
    .unwrap_err();
    assert!(
        intl_err.contains("staging_oauth_unconfigured")
            && intl_err.contains("KAYA_STAGING_INTL_WEBSITE_BASE")
            && intl_err.contains("kaya-intl-dev://"),
        "{intl_err}"
    );
    assert!(check_oauth_launch_preconditions(
        Region::Cn,
        Region::Cn,
        true,
        true,
        "auth_start_wechat"
    )
    .is_ok());
    assert!(check_oauth_launch_preconditions(
        Region::Intl,
        Region::Intl,
        true,
        true,
        "auth_start_google"
    )
    .is_ok());
}

#[tokio::test]
async fn unconfigured_staging_oauth_commands_fail_closed_before_state_mutation() {
    if !staging_oauth_bridge_configured(Region::Cn) {
        let app = tauri::test::mock_app();
        app.manage(AuthState::new(false));
        let err = auth_start_wechat(
            app.handle().clone(),
            AuthStartWechatArgs { staging: true },
            app.state::<AuthState>(),
        )
        .await
        .expect_err("unconfigured cn staging wechat oauth must fail closed");
        assert!(err.contains("staging_oauth_unconfigured"), "err: {err}");
        assert_oauth_state_untouched(&app.state::<AuthState>());
    }
    if !staging_oauth_bridge_configured(Region::Intl) {
        for is_google in [false, true] {
            let app = tauri::test::mock_app();
            let st_init = AuthState::new(false);
            st_init
                .region
                .store(Region::Intl.as_u8(), Ordering::Relaxed);
            app.manage(st_init);
            let res = if is_google {
                auth_start_google(
                    app.handle().clone(),
                    AuthStartWechatArgs { staging: true },
                    app.state::<AuthState>(),
                )
                .await
            } else {
                auth_start_github(
                    app.handle().clone(),
                    AuthStartWechatArgs { staging: true },
                    app.state::<AuthState>(),
                )
                .await
            };
            let err = res.expect_err("unconfigured intl staging oauth must fail closed");
            assert!(err.contains("staging_oauth_unconfigured"), "err: {err}");
            assert_oauth_state_untouched(&app.state::<AuthState>());
        }
    }
}

#[tokio::test]
async fn cross_region_prod_bridge_misconfig_rejects_before_state_mutation_and_open_url() {
    let cases = [
        (
            Region::Cn,
            "auth_start_wechat",
            "wechat",
            build_wechat_redirect_url(true),
            "https://yhai.dev",
        ),
        (
            Region::Intl,
            "auth_start_github",
            "github",
            build_github_redirect_url(true),
            "https://www.yunhouai.com",
        ),
        (
            Region::Intl,
            "auth_start_google",
            "google",
            build_google_redirect_url(true),
            "https://www.yunhouai.com",
        ),
    ];
    for (region, cmd, provider, url, cross_prod_web) in cases {
        let configured = staging_oauth_bridge_configured_with(
            Some("https://staging-api.example.test"),
            Some(cross_prod_web),
        );
        assert!(
            !configured,
            "cross-region prod host {cross_prod_web} must be rejected"
        );
        let app = tauri::test::mock_app();
        let st_init = AuthState::new(false);
        st_init.region.store(region.as_u8(), Ordering::Relaxed);
        app.manage(st_init);
        let err = start_oauth_flow_with_bridge_configured(
            app.handle(),
            AuthStartWechatArgs { staging: true },
            &app.state::<AuthState>(),
            region,
            cmd,
            provider,
            url,
            configured,
        )
        .expect_err("cross-region prod bridge misconfig must fail closed");
        assert!(err.contains("staging_oauth_unconfigured"), "err: {err}");
        assert_oauth_state_untouched(&app.state::<AuthState>());
    }
}

#[test]
fn persisted_refresh_token_origin_binding_roundtrips_and_blocks_cross_origin_or_unverified() {
    // Production (staging = false) keeps exact raw token format for backward compatibility.
    let prod_encoded =
        encode_persisted_refresh_token(false, "https://www.yunhouai.com", "rt_prod_raw").unwrap();
    assert_eq!(prod_encoded, "rt_prod_raw");
    assert_eq!(
        decode_persisted_refresh_token(false, "https://www.yunhouai.com", &prod_encoded).as_deref(),
        Some("rt_prod_raw")
    );

    // Staging (staging = true) binds refresh token to canonicalized origin.
    let bound_prod =
        encode_persisted_refresh_token(true, "HTTPS://WWW.YUNHOUAI.COM:443/", "rt_dev_prod")
            .unwrap();
    assert!(bound_prod.starts_with(STAGING_ORIGIN_RT_PREFIX));
    assert_eq!(
        decode_persisted_refresh_token(true, "https://www.yunhouai.com", &bound_prod).as_deref(),
        Some("rt_dev_prod")
    );
    assert_eq!(
        decode_persisted_refresh_token(true, "https://staging.example.test", &bound_prod),
        None,
        "cross-origin read must fail closed"
    );
    assert!(is_foreign_origin_persisted_token(
        &bound_prod,
        "https://staging.example.test"
    ));
    assert!(!is_foreign_origin_persisted_token(
        &bound_prod,
        "https://www.yunhouai.com"
    ));

    // Legacy un-enveloped raw token (origin unconfirmable) must be refused in staging mode.
    assert_eq!(
        decode_persisted_refresh_token(true, "https://staging.example.test", "rt_legacy_raw"),
        None
    );
    assert_eq!(
        decode_persisted_refresh_token(true, "https://www.yunhouai.com", "rt_legacy_raw"),
        None
    );
    assert!(!is_foreign_origin_persisted_token(
        "rt_legacy_raw",
        "https://staging.example.test"
    ));
    // Malformed envelope or empty rt must fail closed.
    assert_eq!(
        decode_persisted_refresh_token(
            true,
            "https://staging.example.test",
            "kaya-origin-rt-v1:{\"origin\":\"https://staging.example.test\",\"rt\":\"\"}"
        ),
        None
    );
}

#[cfg(not(feature = "mock-auth"))]
#[tokio::test]
async fn staging_origin_switch_bidirectional_blocks_replay_preserves_credential_and_allows_same_origin(
) {
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    struct TestAuthOriginStoreGuard;
    impl TestAuthOriginStoreGuard {
        fn install() -> Self {
            *TEST_RAW_AUTH_STORE.lock() = Some(std::collections::HashMap::new());
            *TEST_STAGING_USERS_BASE.lock() = None;
            Self
        }
        fn set_origin(&self, origin: &str) {
            *TEST_STAGING_USERS_BASE.lock() = Some(origin.to_string());
        }
        fn raw_load(&self, region: Region, staging: bool) -> Option<String> {
            TEST_RAW_AUTH_STORE
                .lock()
                .as_ref()
                .and_then(|m| m.get(&(region.as_u8(), staging)).cloned())
        }
        fn raw_store(&self, region: Region, staging: bool, raw: &str) {
            if let Some(m) = TEST_RAW_AUTH_STORE.lock().as_mut() {
                m.insert((region.as_u8(), staging), raw.to_string());
            }
        }
    }
    impl Drop for TestAuthOriginStoreGuard {
        fn drop(&mut self) {
            *TEST_STAGING_USERS_BASE.lock() = None;
            *TEST_RAW_AUTH_STORE.lock() = None;
        }
    }

    let _proxy = crate::test_support::ProxyRuntimeTestGuard::direct();
    let _lock = crate::HOME_LOCK.lock();
    let _home = crate::app_log_tauri::HomeGuard::new();
    let guard = TestAuthOriginStoreGuard::install();

    let prod_server = MockServer::start().await;
    let staging_server = MockServer::start().await;
    let prod_origin = prod_server.uri();
    let staging_origin = staging_server.uri();

    let ok_refresh_body = |new_rt: &str, uid: &str| {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "code": 0,
            "data": {
                "access_token": "at_new",
                "refresh_token": new_rt,
                "user": { "id": uid, "nickname": "dev" },
                "subscription": {
                    "plan_id": "monthly",
                    "has_access": true,
                    "expires_at": "2099-01-01T00:00:00Z"
                }
            }
        }))
    };

    // ─── Direction 1: prod-fallback credential -> rebuild with staging origin ───
    guard.set_origin(&prod_origin);
    store_tokens(Region::Cn, true, "rt_prod_1").unwrap();
    let saved_prod_raw = guard
        .raw_load(Region::Cn, true)
        .expect("prod-bound staging token must be stored");

    Mock::given(method("POST"))
        .and(path("/auth/refresh"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&staging_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/logout"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&staging_server)
        .await;

    guard.set_origin(&staging_origin);
    let app = tauri::test::mock_app();
    app.manage(AuthState::new(true));
    assert!(refresh_once(app.handle(), "boot").await);
    assert!(
        staging_server.received_requests().await.unwrap().is_empty(),
        "must send zero refresh tokens to staging_server when stored credential belongs to prod_origin"
    );
    assert_eq!(
        guard.raw_load(Region::Cn, true),
        Some(saved_prod_raw.clone()),
        "cross-origin boot refresh must not delete prod_origin credential"
    );
    // Logout under staging_origin must also send zero requests and preserve prod_origin credential.
    auth_logout(app.handle().clone(), app.state::<AuthState>())
        .await
        .unwrap();
    assert!(
        staging_server.received_requests().await.unwrap().is_empty(),
        "logout on staging_origin must not send foreign token"
    );
    assert_eq!(
        guard.raw_load(Region::Cn, true),
        Some(saved_prod_raw),
        "logout on staging_origin must not delete prod_origin credential"
    );

    // Same-origin refresh back on prod_origin succeeds and rotates token.
    guard.set_origin(&prod_origin);
    Mock::given(method("POST"))
        .and(path("/auth/refresh"))
        .respond_with(ok_refresh_body("rt_prod_2", "usr_prod"))
        .mount(&prod_server)
        .await;
    assert!(refresh_once(app.handle(), "boot").await);
    assert_eq!(prod_server.received_requests().await.unwrap().len(), 1);
    assert_eq!(load_refresh_token(Region::Cn, true).unwrap(), "rt_prod_2");
    assert_eq!(
        app.state::<AuthState>()
            .snapshot
            .read()
            .await
            .as_ref()
            .map(|s| s.user_id.as_str()),
        Some("usr_prod")
    );

    // ─── Direction 2: staging-override credential -> rebuild back to prod origin ───
    let prod_server_2 = MockServer::start().await;
    let staging_server_2 = MockServer::start().await;
    let prod_origin_2 = prod_server_2.uri();
    let staging_origin_2 = staging_server_2.uri();

    guard.set_origin(&staging_origin_2);
    store_tokens(Region::Cn, true, "rt_stg_1").unwrap();
    let saved_stg_raw = guard
        .raw_load(Region::Cn, true)
        .expect("staging-bound token must be stored");

    Mock::given(method("POST"))
        .and(path("/auth/refresh"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&prod_server_2)
        .await;

    guard.set_origin(&prod_origin_2);
    let app2 = tauri::test::mock_app();
    app2.manage(AuthState::new(true));
    assert!(refresh_once(app2.handle(), "boot").await);
    assert!(
        prod_server_2.received_requests().await.unwrap().is_empty(),
        "must send zero refresh tokens to prod_server_2 when stored credential belongs to staging_origin_2"
    );
    assert_eq!(
        guard.raw_load(Region::Cn, true),
        Some(saved_stg_raw),
        "reverse cross-origin boot refresh must not delete staging credential"
    );

    // Same-origin refresh on staging_origin_2 succeeds and rotates token.
    guard.set_origin(&staging_origin_2);
    Mock::given(method("POST"))
        .and(path("/auth/refresh"))
        .respond_with(ok_refresh_body("rt_stg_2", "usr_stg"))
        .mount(&staging_server_2)
        .await;
    assert!(refresh_once(app2.handle(), "boot").await);
    assert_eq!(staging_server_2.received_requests().await.unwrap().len(), 1);
    assert_eq!(load_refresh_token(Region::Cn, true).unwrap(), "rt_stg_2");

    // Same-origin 401 still clears the dead token cleanly.
    let dead_server = MockServer::start().await;
    let dead_origin = dead_server.uri();
    guard.set_origin(&dead_origin);
    store_tokens(Region::Cn, true, "rt_dead").unwrap();
    Mock::given(method("POST"))
        .and(path("/auth/refresh"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&dead_server)
        .await;
    let app_dead = tauri::test::mock_app();
    app_dead.manage(AuthState::new(true));
    assert!(refresh_once(app_dead.handle(), "boot").await);
    assert_eq!(dead_server.received_requests().await.unwrap().len(), 1);
    assert_eq!(
        guard.raw_load(Region::Cn, true),
        None,
        "same-origin 401 must clear dead staging token"
    );

    // ─── Direction 3: unconfirmable legacy raw token -> zero replay, preserved ───
    let legacy_server = MockServer::start().await;
    let legacy_origin = legacy_server.uri();
    guard.set_origin(&legacy_origin);
    guard.raw_store(Region::Cn, true, "rt_legacy_unscoped");
    Mock::given(method("POST"))
        .and(path("/auth/refresh"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&legacy_server)
        .await;
    let app3 = tauri::test::mock_app();
    app3.manage(AuthState::new(true));
    assert!(refresh_once(app3.handle(), "boot").await);
    assert!(
        legacy_server.received_requests().await.unwrap().is_empty(),
        "legacy un-enveloped dev token must never be auto-replayed"
    );
    assert_eq!(
        guard.raw_load(Region::Cn, true).as_deref(),
        Some("rt_legacy_unscoped")
    );

    // ─── Direction 4: production (staging = false) keeps raw storage format ───
    store_tokens(Region::Cn, false, "rt_prod_raw").unwrap();
    assert_eq!(
        guard.raw_load(Region::Cn, false).as_deref(),
        Some("rt_prod_raw")
    );
    assert_eq!(
        load_refresh_token(Region::Cn, false).unwrap(),
        "rt_prod_raw"
    );
}
