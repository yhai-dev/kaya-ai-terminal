use super::*;

#[test]
fn resolve_origin_handles_override_and_fallback() {
    const PROD: &str = "https://www.yunhouai.com";
    for bad in [
        None,
        Some(""),
        Some("   "),
        Some("https://"),
        Some("http://"),
        Some("https:///"),
        Some("ftp://staging.example.test"),
        Some("staging.example.test"),
        Some("https://staging.example.test/subpath"),
        Some("https://staging.example.test?a=1"),
        Some("https://staging.example.test#frag"),
        Some("https://user:pass@staging.example.test"),
        Some("https://staging. example.test"),
    ] {
        assert_eq!(resolve_origin(bad, PROD), PROD, "bad={bad:?}");
    }
    assert_eq!(
        resolve_origin(Some("https://staging.example.test"), PROD),
        "https://staging.example.test"
    );
    assert_eq!(
        resolve_origin(Some("  https://staging.example.test///  "), PROD),
        "https://staging.example.test"
    );
    assert_eq!(
        resolve_origin(Some("http://127.0.0.1:8080/"), PROD),
        "http://127.0.0.1:8080"
    );
}

#[test]
fn staging_oauth_bridge_configured_rejects_unconfigured_and_all_prod_hosts() {
    for (u, w) in [
        (None, None),
        (Some("https://staging-api.example.test"), None),
        (None, Some("https://staging-web.example.test")),
        (Some(""), Some("https://staging-web.example.test")),
        (
            Some("https://staging-api.example.test/path"),
            Some("https://staging-web.example.test"),
        ),
    ] {
        assert!(
            !staging_oauth_bridge_configured_with(u, w),
            "pair=({u:?},{w:?})"
        );
    }
    // 同区与跨区生产域名均必须统一拒绝（含大小写、尾斜杠、显式端口、http、FQDN 尾点）
    for prod in [
        "https://www.yunhouai.com",
        "https://www.yunhouai.com/",
        "HTTPS://WWW.YUNHOUAI.COM:443",
        "http://yunhouai.com",
        "https://www.yunhouai.com.",
        "https://yhai.dev",
        "https://yhai.dev/",
        "HTTPS://YHAI.DEV:443",
        "http://www.yhai.dev",
        "https://yhai.dev.",
        "https://api.yhai.dev",
    ] {
        assert!(
            !staging_oauth_bridge_configured_with(
                Some("https://staging-api.example.test"),
                Some(prod)
            ),
            "web={prod}"
        );
        assert!(
            !staging_oauth_bridge_configured_with(
                Some(prod),
                Some("https://staging-web.example.test")
            ),
            "users={prod}"
        );
    }
    assert!(staging_oauth_bridge_configured_with(
        Some("https://staging-api.example.test/"),
        Some("https://staging-web.example.test/")
    ));
    assert!(staging_oauth_bridge_configured_with(
        Some("http://127.0.0.1:4001"),
        Some("http://127.0.0.1:4000")
    ));
}

#[test]
fn canonical_origin_normalizes_case_default_port_trailing_slash_and_dot() {
    assert_eq!(
        canonical_origin("HTTPS://WWW.YUNHOUAI.COM:443/").as_deref(),
        Some("https://www.yunhouai.com")
    );
    assert_eq!(
        canonical_origin("  https://Staging.Example.Test./  ").as_deref(),
        Some("https://staging.example.test")
    );
    assert_eq!(
        canonical_origin("http://127.0.0.1:80/").as_deref(),
        Some("http://127.0.0.1")
    );
    assert_eq!(
        canonical_origin("http://127.0.0.1:4001/").as_deref(),
        Some("http://127.0.0.1:4001")
    );
    assert_eq!(canonical_origin("https://staging.example.test/path"), None);
    assert_eq!(canonical_origin(""), None);
}
