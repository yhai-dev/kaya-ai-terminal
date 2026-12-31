//! 托管安装在用户点击时解析官方稳定标签。已安装的 Codex 启动时不访问 registry。
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::{Client, StatusCode};
use serde_json::Value;

pub(super) const DOWNLOAD_FAILED: &str = "codex_release_download_failed";
pub(super) const INTEGRITY_FAILED: &str = "codex_release_integrity_failed";
const PACKAGE: &str = "https://registry.npmjs.org/@openai%2fcodex";
const MAX_MANIFEST: usize = 1024 * 1024;
const MAX_ARCHIVE: u64 = 512 * 1024 * 1024;

// https://registry.npmjs.org/-/npm/v1/keys 的 ECDSA P-256 公钥，独立于下载响应。
// 密钥轮换时核验新密钥后在此更新。未识别签名不能用作归档信任根。
const KEY_ID: &str = "SHA256:DhQ8wR5APBvFHLF/+Tc+AYvPOdTpcIDqOhxsBHRwC7U";
const PUBLIC_KEY: &str = "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEY6Ya7W++7aUPzvMTrezH6Ycx3c+HOKYCcNGybJZSCJq/fd7Qa8uuAKtdIkUQtQiEKERhAmE5lMMJhP8OkDOa2g==";

pub(super) struct Release {
    pub version: String,
    pub url: String,
    pub sha512: [u8; 64],
}

fn stable_version(raw: &str) -> Result<&str, &'static str> {
    let version = semver::Version::parse(raw).map_err(|_| INTEGRITY_FAILED)?;
    if !version.pre.is_empty() || !version.build.is_empty() {
        return Err(INTEGRITY_FAILED);
    }
    Ok(raw)
}

impl Release {
    pub(super) async fn latest(client: &Client) -> Result<Self, &'static str> {
        let latest = manifest(client, "latest").await?;
        let version = stable_version(latest["version"].as_str().ok_or(INTEGRITY_FAILED)?)?;
        let platform = format!("{version}-darwin-arm64");
        if latest["name"] != "@openai/codex"
            || latest["optionalDependencies"]["@openai/codex-darwin-arm64"]
                != format!("npm:@openai/codex@{platform}")
        {
            return Err(INTEGRITY_FAILED);
        }
        Self::from_metadata(version, &manifest(client, &platform).await?)
    }

    pub(super) fn from_metadata(version: &str, package: &Value) -> Result<Self, &'static str> {
        let platform = format!("{}-darwin-arm64", stable_version(version)?);
        if package["name"] != "@openai/codex" || package["version"] != platform {
            return Err(INTEGRITY_FAILED);
        }
        let dist = &package["dist"];
        let integrity = dist["integrity"].as_str().ok_or(INTEGRITY_FAILED)?;
        let sha512 = STANDARD
            .decode(integrity.strip_prefix("sha512-").ok_or(INTEGRITY_FAILED)?)
            .map_err(|_| INTEGRITY_FAILED)?
            .try_into()
            .map_err(|_| INTEGRITY_FAILED)?;
        // npm registry 签名覆盖包名、完整平台版本与 SRI。下载 URL 始终在本地构造。
        let message = format!("@openai/codex@{platform}:{integrity}");
        let der = STANDARD.decode(PUBLIC_KEY).map_err(|_| INTEGRITY_FAILED)?;
        let point = der.last_chunk::<65>().ok_or(INTEGRITY_FAILED)?;
        let key = ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_ASN1,
            point,
        );
        let signatures = dist["signatures"].as_array().ok_or(INTEGRITY_FAILED)?;
        if !signatures.iter().any(|entry| {
            entry["keyid"] == KEY_ID
                && entry["sig"]
                    .as_str()
                    .and_then(|s| STANDARD.decode(s).ok())
                    .is_some_and(|signature| key.verify(message.as_bytes(), &signature).is_ok())
        }) {
            return Err(INTEGRITY_FAILED);
        }
        Ok(Self {
            version: version.to_owned(),
            url: format!("https://registry.npmjs.org/@openai/codex/-/codex-{platform}.tgz"),
            sha512,
        })
    }

    // registry 可对整包使用分块传输。单字节 Range 取得续传边界，完整性独立由签名摘要确认。
    pub(super) async fn archive_size(&self, client: &Client) -> Result<u64, &'static str> {
        let response = client
            .get(&self.url)
            .header(reqwest::header::RANGE, "bytes=0-0")
            .send()
            .await
            .map_err(|_| DOWNLOAD_FAILED)?;
        if response.status() != StatusCode::PARTIAL_CONTENT {
            return Err(DOWNLOAD_FAILED);
        }
        response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("bytes 0-0/"))
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| (1..=MAX_ARCHIVE).contains(n))
            .ok_or(INTEGRITY_FAILED)
    }
}

async fn manifest(client: &Client, tag: &str) -> Result<Value, &'static str> {
    let mut response = client
        .get(format!("{PACKAGE}/{tag}"))
        .send()
        .await
        .map_err(|_| DOWNLOAD_FAILED)?;
    if response.status() != StatusCode::OK {
        return Err(DOWNLOAD_FAILED);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| DOWNLOAD_FAILED)? {
        if bytes.len() + chunk.len() > MAX_MANIFEST {
            return Err(INTEGRITY_FAILED);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| INTEGRITY_FAILED)
}
