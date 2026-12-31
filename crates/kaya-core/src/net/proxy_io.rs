use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use uuid::Uuid;

use super::proxy::{AppProxyConfig, LegacyBypassCompat};

/// 每次写入使用独立临时名，避免并发或崩溃残留互相 truncate。
fn proxy_config_tmp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", Uuid::new_v4()));
    path.with_file_name(name)
}

struct TempFileCleanup(PathBuf);

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn write_proxy_atomic_0600(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = proxy_config_tmp_path(path);
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let cleanup = TempFileCleanup(tmp.clone());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = file.metadata()?;
        if metadata.permissions().mode() & 0o777 != 0o600 {
            let mut permissions = metadata.permissions();
            permissions.set_mode(0o600);
            fs::set_permissions(&tmp, permissions)?;
        }
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        fs::File::open(parent)?.sync_all()?;
    }
    std::mem::forget(cleanup);
    Ok(())
}

/// 非敏感代理配置固定存放在用户目录下；认证密码不经过此文件。
pub fn proxy_config_path(home: &Path) -> PathBuf {
    home.join(".kaya").join("proxy.json")
}

/// 严格读取代理配置：仅文件不存在时使用默认值，其他错误必须显式上抛。
///
/// 运行态兼容加载（2026-11-04，#172）：旧版可能已把 URL / 端口 / 路径 /
/// 下划线 / 非 ASCII 等非法条目写进 bypass。加载期整份拒绝会让代理运行态
/// 变成 Unavailable —— 除显式 direct_scopes 外的所有出口一起断网，一条
/// 历史遗留条目升级即断网。因此这里逐条忽略非法条目、保留合法条目，
/// 绝不把非法条目解释成更宽的直连例外；盘上用户配置不被改写。
pub fn load_proxy_config_at(path: &Path) -> Result<AppProxyConfig, String> {
    load_proxy_config_with_compat_at(path).map(|(config, _)| config)
}

/// 同 [`load_proxy_config_at`]，额外返回被忽略的非法条目数。
///
/// 报告只带数量（零内容）：内网主机名本身敏感，日志与错误里不得出现。
pub fn load_proxy_config_with_compat_at(
    path: &Path,
) -> Result<(AppProxyConfig, LegacyBypassCompat), String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((AppProxyConfig::default(), LegacyBypassCompat::default()));
        }
        Err(error) => {
            return Err(format!("读取代理配置 {} 失败: {error}", path.display()));
        }
    };
    let config: AppProxyConfig = serde_json::from_slice(&bytes)
        .map_err(|error| format!("解析代理配置 {} 失败: {error}", path.display()))?;
    Ok(config.runtime_compat())
}

/// 校验后原子整写非敏感配置；AppProxyConfig 本身不包含密码字段。
pub fn save_proxy_config_at(path: &Path, config: &AppProxyConfig) -> Result<(), String> {
    config
        .validate()
        .map_err(|error| format!("代理配置无效: {error}"))?;
    let bytes = serde_json::to_vec_pretty(config)
        .map_err(|error| format!("序列化代理配置失败: {error}"))?;
    write_proxy_atomic_0600(path, &bytes)
        .map_err(|error| format!("写入代理配置 {} 失败: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use serde_json::Value;
    use tempfile::tempdir;

    use super::{
        load_proxy_config_at, load_proxy_config_with_compat_at, proxy_config_path,
        proxy_config_tmp_path, save_proxy_config_at,
    };
    use crate::net::proxy::{AppProxyConfig, ProxyEndpointConfig, ProxyProtocol, ProxyScope};

    fn valid_socks5_config() -> AppProxyConfig {
        AppProxyConfig {
            enabled: true,
            protocol: ProxyProtocol::Socks5,
            host: "proxy.internal".into(),
            port: 1080,
            auth_enabled: true,
            username: "alice".into(),
            bypass: vec!["localhost".into(), ".internal.example".into()],
            direct_scopes: vec![ProxyScope::Usage],
            ..AppProxyConfig::default()
        }
    }

    /// 旧盘可能含非法 legacy bypass 条目(URL / 端口 / 路径 / 下划线 / IDN)。
    ///
    /// 2026-11-04(#172):加载期整份拒绝会让代理运行态变成 Unavailable ——
    /// 除显式 direct_scopes 外的所有出口一起断网,一条历史遗留条目升级即
    /// 断网。运行态必须逐条忽略非法条目、保留合法条目,且绝不把非法条目
    /// 解释成更宽的直连例外。
    #[test]
    fn legacy_invalid_bypass_entries_are_ignored_and_valid_ones_kept() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("proxy.json");
        // 旧版可能写入的形态:URL / 端口 / 路径 / 下划线 / 非 ASCII(IDN)。
        let legacy = serde_json::json!({
            "enabled": true,
            "protocol": "http",
            "host": "proxy.internal",
            "port": 8080,
            "bypass": [
                "https://example.com",
                "example.com:443",
                "example.com/path",
                "my_host.internal",
                "例え.テスト",
                ".internal.example"
            ],
            "direct_scopes": [],
            "per_protocol": false,
            "http": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""},
            "https": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""},
            "socks5": {"enabled": false, "host": "", "port": 8080, "auth_enabled": false, "username": ""}
        });
        fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
        let on_disk = fs::read(&path).unwrap();

        let (config, compat) = load_proxy_config_with_compat_at(&path).unwrap();

        assert_eq!(compat.ignored, 5, "非法条目必须逐条计数后忽略");
        assert_eq!(config.bypass, vec![".internal.example".to_string()]);
        // 合法条目仍生效。
        assert!(
            crate::net::proxy::host_bypasses_proxy("host.internal.example", &config),
            "合法 bypass 条目必须仍生效"
        );
        // 非法条目不得被解释成更宽的直连例外。
        for host in [
            "example.com",
            "service.example.com",
            "my_host.internal",
            "例え.テスト",
        ] {
            assert!(
                !crate::net::proxy::host_bypasses_proxy(host, &config),
                "{host} 不得被当作直连例外"
            );
        }
        // 盘上用户配置不被改写。
        assert_eq!(fs::read(&path).unwrap(), on_disk);
    }

    #[test]
    fn proxy_config_path_is_under_kaya_directory() {
        let home = Path::new("/tmp/example-home");
        assert_eq!(
            proxy_config_path(home),
            home.join(".kaya").join("proxy.json")
        );
    }

    #[test]
    fn missing_file_returns_default_config() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("missing.json");

        assert_eq!(
            load_proxy_config_at(&path).unwrap(),
            AppProxyConfig::default()
        );
    }

    #[test]
    fn complete_socks5_config_roundtrips_without_password_field() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("proxy.json");
        let config = valid_socks5_config();

        save_proxy_config_at(&path, &config).unwrap();

        assert_eq!(load_proxy_config_at(&path).unwrap(), config);
        let json: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let object = json.as_object().unwrap();
        assert_eq!(object.len(), 12);
        for key in [
            "enabled",
            "protocol",
            "host",
            "port",
            "auth_enabled",
            "username",
            "bypass",
            "direct_scopes",
            "per_protocol",
            "http",
            "https",
            "socks5",
        ] {
            assert!(object.contains_key(key), "缺少字段 {key}");
        }
        assert!(!object.contains_key("password"));
        assert_eq!(object["protocol"], "socks5");
    }

    #[test]
    fn per_protocol_endpoints_roundtrip_without_credentials() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("proxy.json");
        let config = AppProxyConfig {
            enabled: true,
            bypass: vec![".internal".into()],
            direct_scopes: vec![ProxyScope::Usage],
            per_protocol: true,
            http: ProxyEndpointConfig {
                enabled: true,
                host: "http.internal".into(),
                port: 8080,
                auth_enabled: true,
                username: "http-user".into(),
            },
            https: ProxyEndpointConfig {
                enabled: true,
                host: "https.internal".into(),
                port: 8443,
                auth_enabled: false,
                username: String::new(),
            },
            socks5: ProxyEndpointConfig {
                enabled: true,
                host: "socks.internal".into(),
                port: 1080,
                auth_enabled: true,
                username: "socks-user".into(),
            },
            ..AppProxyConfig::default()
        };

        save_proxy_config_at(&path, &config).unwrap();

        assert_eq!(load_proxy_config_at(&path).unwrap(), config);
        let json: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["per_protocol"], true);
        assert_eq!(json["http"]["host"], "http.internal");
        assert_eq!(json["https"]["port"], 8443);
        assert_eq!(json["socks5"]["username"], "socks-user");
        let serialized = json.to_string();
        assert!(!serialized.contains("password"));
    }

    #[test]
    fn empty_and_partial_json_use_defaults() {
        let dir = tempdir().unwrap();
        let empty_path = dir.path().join("empty.json");
        fs::write(&empty_path, "{}").unwrap();
        assert_eq!(
            load_proxy_config_at(&empty_path).unwrap(),
            AppProxyConfig::default()
        );

        let partial_path = dir.path().join("partial.json");
        fs::write(&partial_path, r#"{"host":"proxy.internal"}"#).unwrap();
        assert_eq!(
            load_proxy_config_at(&partial_path).unwrap(),
            AppProxyConfig {
                host: "proxy.internal".into(),
                ..AppProxyConfig::default()
            }
        );
    }

    #[test]
    fn unknown_fields_and_corrupt_json_return_errors() {
        let dir = tempdir().unwrap();
        for (name, contents) in [
            ("unknown.json", r#"{"unexpected":true}"#),
            ("corrupt.json", "{not-json"),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, contents).unwrap();
            let error = load_proxy_config_at(&path).unwrap_err();
            assert!(error.contains("代理配置"), "错误缺少上下文: {error}");
        }
    }

    #[test]
    fn invalid_config_is_not_saved() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("proxy.json");
        let config = AppProxyConfig {
            enabled: true,
            ..AppProxyConfig::default()
        };

        let error = save_proxy_config_at(&path, &config).unwrap_err();

        assert!(error.contains("代理配置"), "错误缺少上下文: {error}");
        assert!(!path.exists());
        assert!(!path.with_file_name("proxy.json.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_has_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let path = dir.path().join("proxy.json");
        save_proxy_config_at(&path, &valid_socks5_config()).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn repeated_save_replaces_value_without_tmp_residue() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("proxy.json");
        let mut config = valid_socks5_config();
        save_proxy_config_at(&path, &config).unwrap();

        config.host = "second.internal".into();
        config.port = 1081;
        config.bypass = vec!["example.test".into()];
        save_proxy_config_at(&path, &config).unwrap();

        assert_eq!(load_proxy_config_at(&path).unwrap(), config);
        assert!(!path.with_file_name("proxy.json.tmp").exists());
    }

    #[test]
    fn temporary_proxy_paths_are_unique_and_stay_beside_target() {
        let path = Path::new("/tmp/example-home/.kaya/proxy.json");
        let first = proxy_config_tmp_path(path);
        let second = proxy_config_tmp_path(path);

        assert_ne!(first, second);
        assert_eq!(first.parent(), path.parent());
        assert_eq!(second.parent(), path.parent());
        for tmp in [first, second] {
            let name = tmp.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("proxy.json."));
            assert!(name.ends_with(".tmp"));
        }
    }

    #[test]
    fn failed_rename_cleans_temporary_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("proxy.json");
        fs::create_dir(&path).unwrap();

        save_proxy_config_at(&path, &valid_socks5_config()).unwrap_err();

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "临时文件残留: {leftovers:?}");
    }

    #[test]
    fn read_error_does_not_fall_back_to_default() {
        let dir = tempdir().unwrap();
        let error = load_proxy_config_at(dir.path()).unwrap_err();

        assert!(error.contains("代理配置"), "错误缺少上下文: {error}");
    }
}
