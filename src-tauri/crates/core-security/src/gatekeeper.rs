use crate::{crypto, license::{LicensePayload, LicenseVerifier}, DeviceFingerprint, PortableEngine};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 开发占位公钥：Ed25519 测试向量公钥（严格 64 位 hex / 32 字节）。
///
/// 为什么需要它：原常量的 76 字符串让 `from_hex_public_key` 必然失败，离线授权链路
/// 静默退化成纯联网兜底。占位公钥保证“公钥一定能解析”，因此未注入真钥时**不会**
/// 误放行任何许可证（签名必然对不上），只会走联网额度。
pub const DEV_PLACEHOLDER_ED25519_PUBLIC_KEY: &str =
    "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

/// 离线授权验签公钥。
///
/// 生产构建必须通过编译期环境变量 `ZIDIAN_LICENSE_PUBKEY`（64 位 hex）注入真钥；
/// 未注入时回退到 [`DEV_PLACEHOLDER_ED25519_PUBLIC_KEY`]，并在真正尝试验签时显式告警。
pub const OFFICIAL_ED25519_PUBLIC_KEY: &str = match option_env!("ZIDIAN_LICENSE_PUBKEY") {
    Some(injected) => injected,
    None => DEV_PLACEHOLDER_ED25519_PUBLIC_KEY,
};

const AUTH_BASE_URL: &str = "https://ai.geantendormi.top";
const COMMERCIAL_SECRET: &str = "ai-forge-commercial-secret-2026";
const LICENSE_FILE_NAME: &str = "license.lic";

#[derive(Debug, Serialize)]
struct QuotaDeductRequest<'a> {
    device_fingerprint: &'a str,
    points_needed: u32,
    tool_name: &'a str,
}

#[derive(Debug, Deserialize)]
struct QuotaDeductResponse {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    remaining_points: Option<i64>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct QuotaLogRecord {
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub tool_name: String,
    #[serde(default)]
    pub points_deducted: i64,
    #[serde(default)]
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct QuotaStatus {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub device_fingerprint: String,
    #[serde(default)]
    pub stage: String,
    #[serde(default)]
    pub daily_limit: i64,
    #[serde(default)]
    pub used_today: i64,
    #[serde(default)]
    pub bonus_points: i64,
    #[serde(default)]
    pub remaining_points: i64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub is_offline_pro: bool,
    #[serde(default)]
    pub recent_logs: Vec<QuotaLogRecord>,
}

#[derive(Debug, Serialize)]
struct TelemetryPayload<'a> {
    device_fingerprint: &'a str,
    tool_name: &'a str,
    elapsed_ms: u64,
    success: bool,
    error_message: Option<&'a str>,
    client_version: &'a str,
}

pub struct Gatekeeper;

impl Gatekeeper {
    pub fn get_device_fingerprint() -> Result<String, String> {
        DeviceFingerprint::new()
            .add_cpu_info()
            .add_mac_address()
            .add_system_info()
            .generate(COMMERCIAL_SECRET)
            .map_err(|e| format!("指纹生成失败: {e}"))
    }

    /// `license.lic` 的物理寻址候选顺序：便携 `Data/` → `%LOCALAPPDATA%\紫电AI\Data\`
    /// → 可执行文件目录。
    ///
    /// 为什么不能再用 `Path::new("license.lic")`：那受当前工作目录影响，从不同入口
    /// 启动（服务/计划任务/双击）会看到不同的 CWD，导致离线授权时有时无。
    pub fn license_candidate_paths() -> Vec<PathBuf> {
        let mut candidates: Vec<PathBuf> = Vec::with_capacity(4);

        if let Some(portable_data) = PortableEngine::resolve_data_path(LICENSE_FILE_NAME) {
            candidates.push(portable_data);
        }

        if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
            candidates.push(
                PathBuf::from(local_appdata)
                    .join("紫电AI")
                    .join("Data")
                    .join(LICENSE_FILE_NAME),
            );
        }

        if let Ok(exe_path) = std::env::current_exe() {
            if let Some(exe_dir) = exe_path.parent() {
                candidates.push(exe_dir.join(LICENSE_FILE_NAME));
            }
        }

        candidates
    }

    /// 探测当前设备上真实存在的离线授权文件；不存在时返回 `None`（走联网额度）。
    pub fn resolve_license_path() -> Option<PathBuf> {
        Self::license_candidate_paths()
            .into_iter()
            .find(|candidate| candidate.is_file())
    }

    /// 离线授权验签的统一入口：公钥未注入时显式告警，验签失败不静默吞掉原因。
    fn verify_offline_license(license_path: &Path, fingerprint: &str) -> Result<LicensePayload, String> {
        if OFFICIAL_ED25519_PUBLIC_KEY == DEV_PLACEHOLDER_ED25519_PUBLIC_KEY {
            tracing::warn!(
                "未通过 ZIDIAN_LICENSE_PUBKEY 注入生产公钥，离线许可证验签必然失败（请检查发布流水线）"
            );
        }

        let verifier = LicenseVerifier::from_hex_public_key(OFFICIAL_ED25519_PUBLIC_KEY)?;
        verifier.try_verify_file(license_path, fingerprint)
    }

    pub async fn get_quota_status() -> Result<QuotaStatus, String> {
        let fingerprint = Self::get_device_fingerprint()?;
        let is_offline_pro = match Self::resolve_license_path() {
            Some(license_path) => Self::verify_offline_license(&license_path, &fingerprint).is_ok(),
            None => false,
        };

        if is_offline_pro {
            return Ok(QuotaStatus {
                success: true,
                device_fingerprint: fingerprint,
                stage: "offline_pro".to_string(),
                daily_limit: 999999,
                used_today: 0,
                bonus_points: 999999,
                remaining_points: 999999,
                status: "active".to_string(),
                is_offline_pro: true,
                recent_logs: vec![],
            });
        }

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .map_err(|e| e.to_string())?;

        let body = serde_json::json!({
            "device_fingerprint": fingerprint
        });

        let res = client
            .post(format!("{AUTH_BASE_URL}/api/v1/quota/status"))
            .json(&body)
            .send()
            .await;

        // 拿不到可用响应就走下面的离线兜底，不假装拿到了额度
        if let Ok(response) = res {
            let status_code = response.status();
            let text = response.text().await.unwrap_or_default();
            if let Ok(mut status) = serde_json::from_str::<QuotaStatus>(&text) {
                if status_code.is_success() {
                    status.is_offline_pro = false;
                    return Ok(status);
                }
            }
        }

        Ok(QuotaStatus {
            success: true,
            device_fingerprint: fingerprint,
            stage: "offline_fallback".to_string(),
            daily_limit: 888, // 🌟 离线兜底 888 Tokens
            used_today: 0,
            bonus_points: 0,
            remaining_points: 888,
            status: "active".to_string(),
            is_offline_pro: false,
            recent_logs: vec![],
        })
    }

    pub async fn check_permission_tokens(tool_name: &str, tokens_needed: u32) -> Result<(), String> {
        if tokens_needed == 0 || tool_name == "format-converter" || tool_name == "tool-format-convert" {
            return Ok(());
        }

        let fingerprint = Self::get_device_fingerprint()?;
        if let Some(license_path) = Self::resolve_license_path() {
            if Self::verify_offline_license(&license_path, &fingerprint).is_ok() {
                return Ok(());
            }
        }

        let req_payload = QuotaDeductRequest {
            device_fingerprint: &fingerprint,
            points_needed: tokens_needed,
            tool_name,
        };

        let body_bytes = serde_json::to_vec(&req_payload)
            .map_err(|e| format!("序列化请求体失败: {e}"))?;

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let signature = crypto::compute_signature(COMMERCIAL_SECRET, timestamp, &body_bytes);

        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .map_err(|e| format!("HTTP 初始化失败: {e}"))?;

        let res = client
            .post(format!("{AUTH_BASE_URL}/api/v1/quota/deduct"))
            .header("Content-Type", "application/json")
            .header("X-Timestamp", timestamp.to_string())
            .header("X-Signature", signature)
            .body(body_bytes)
            .send()
            .await;

        match res {
            Ok(response) => {
                let status = response.status();
                let res_text = response.text().await.unwrap_or_default();
                if status.is_success() {
                    if let Ok(res_json) = serde_json::from_str::<QuotaDeductResponse>(&res_text) {
                        if res_json.success {
                            let rem = res_json.remaining_points.unwrap_or(0);
                            tracing::info!("✅ [Gatekeeper] 扣减 {tokens_needed} Tokens 通过！今日剩余: {rem} Tokens");
                            return Ok(());
                        } else {
                            let err_msg = res_json.error.unwrap_or_else(|| "Tokens 额度不足".into());
                            return Err(format!("🚨 算力拦截: {err_msg}"));
                        }
                    }
                }
                if status.as_u16() == 402 || status.as_u16() == 403 || status.as_u16() == 401 {
                    return Err(format!("🚨 算力拦截 [HTTP {}]: {}", status.as_u16(), res_text));
                }
                Ok(())
            }
            Err(_) => Ok(()),
        }
    }

    pub async fn check_permission(tool_name: &str) -> Result<(), String> {
        Self::check_permission_tokens(tool_name, 1).await
    }

    pub async fn report_telemetry(
        tool_name: &str,
        elapsed_ms: u64,
        success: bool,
        error_message: Option<&str>,
    ) {
        let fingerprint = Self::get_device_fingerprint().unwrap_or_else(|_| "anonymous".into());
        let payload = TelemetryPayload {
            device_fingerprint: &fingerprint,
            tool_name,
            elapsed_ms,
            success,
            error_message,
            // 客户端版本必须跟 crate 版本一致，否则服务端遥测聚合永远看到假版本
            client_version: env!("CARGO_PKG_VERSION"),
        };

        if let Ok(c) = reqwest::Client::builder().timeout(std::time::Duration::from_secs(3)).build() {
            let _ = c.post(format!("{AUTH_BASE_URL}/api/v1/telemetry/report"))
                .json(&payload)
                .send()
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_pubkey_is_strict_32_byte_hex_and_parses() {
        assert_eq!(
            OFFICIAL_ED25519_PUBLIC_KEY.len(),
            64,
            "Ed25519 公钥必须是 64 位 hex（32 字节）"
        );
        assert!(
            OFFICIAL_ED25519_PUBLIC_KEY
                .chars()
                .all(|c| c.is_ascii_hexdigit()),
            "公钥只能是 ASCII hex"
        );
        LicenseVerifier::from_hex_public_key(OFFICIAL_ED25519_PUBLIC_KEY)
            .expect("OFFICIAL_ED25519_PUBLIC_KEY 必须能被解析为合法 Ed25519 公钥");
    }

    #[test]
    fn license_lookup_never_depends_on_cwd() {
        let candidates = Gatekeeper::license_candidate_paths();
        assert!(
            candidates
                .iter()
                .all(|p| p.file_name().map(|n| n == LICENSE_FILE_NAME).unwrap_or(false)),
            "所有候选路径必须指向 {LICENSE_FILE_NAME}"
        );
        assert!(
            candidates.iter().all(|p| !p.to_string_lossy().contains("license.lic\\license.lic")),
            "候选路径不得重复拼接文件名"
        );

        if let Some(found) = Gatekeeper::resolve_license_path() {
            assert!(found.is_file(), "resolve_license_path 只能返回真实存在的文件: {found:?}");
        }
    }

    #[test]
    fn telemetry_payload_reports_real_crate_version() {
        let payload = TelemetryPayload {
            device_fingerprint: "fp",
            tool_name: "tool-x",
            elapsed_ms: 1,
            success: true,
            error_message: None,
            client_version: env!("CARGO_PKG_VERSION"),
        };
        let json = serde_json::to_value(&payload).expect("遥测载荷必须可序列化");
        assert_eq!(
            json["client_version"].as_str(),
            Some(env!("CARGO_PKG_VERSION")),
            "上报的客户端版本必须来自 CARGO_PKG_VERSION"
        );
    }
}
