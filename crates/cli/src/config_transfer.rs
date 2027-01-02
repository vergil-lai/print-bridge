use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use print_bridge_core::{
    config::{AgentConfig, MIN_REMOTE_POLL_INTERVAL_SECONDS},
    ip_whitelist::validate_allowed_ip_entry,
};
use rand::{rngs::SysRng, TryRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io, path::Path};
use thiserror::Error;
use url::Url;
use zeroize::Zeroize;

const ENCRYPTED_FORMAT: &str = "printbridge-config-encrypted";
const PAYLOAD_FORMAT: &str = "printbridge-config";
const TRANSFER_VERSION: u16 = 1;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const ARGON2_MEMORY_KIB: u32 = 19_456;
const ARGON2_ITERATIONS: u32 = 2;
const ARGON2_PARALLELISM: u32 = 1;
const GCM_TAG_BYTES: u8 = 16;

/// 导出配置时各配置项是否包含在文件中的选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportConfigOptions {
    #[serde(default)]
    pub profiles: bool,
    #[serde(default)]
    pub heartbeat: bool,
    #[serde(default)]
    pub heartbeat_token: bool,
    pub service_port: bool,
    pub allowed_origins: bool,
    pub allowed_ips: bool,
    pub remote_enabled: bool,
    pub remote_endpoint_url: bool,
    pub remote_bearer_token: bool,
    pub remote_poll_interval_seconds: bool,
    pub remote_max_report_retries: bool,
}

impl ExportConfigOptions {
    /// 返回包含所有可导出配置项的默认选项。
    pub fn all() -> Self {
        Self {
            heartbeat: true,
            heartbeat_token: true,
            service_port: true,
            allowed_origins: true,
            allowed_ips: true,
            remote_enabled: true,
            remote_endpoint_url: true,
            remote_bearer_token: true,
            remote_poll_interval_seconds: true,
            profiles: true,
            remote_max_report_retries: true,
        }
    }
}

/// 加密配置文件在磁盘上的外层结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedConfigFile {
    pub format: String,
    pub version: u16,
    pub crypto: CryptoMetadata,
    pub payload: String,
}

/// 加密配置文件使用的 KDF 和加密算法参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CryptoMetadata {
    pub kdf: String,
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
    pub cipher: String,
    pub tag_bytes: u8,
    pub salt: String,
    pub nonce: String,
}

/// 加密前的 PrintBridge 配置迁移载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigTransferPayload {
    pub format: String,
    pub version: u16,
    pub config: PartialTransferConfig,
}

/// 配置迁移载荷中按模块拆分的可选配置。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PartialTransferConfig {
    // 单独解码各项，保留其余有效方案。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<PartialServiceTransferConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security: Option<PartialSecurityTransferConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<PartialRemoteTransferConfig>,
}

/// 配置迁移载荷中的本地服务设置。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PartialServiceTransferConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// 配置迁移载荷中的安全白名单设置。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PartialSecurityTransferConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_origins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_ips: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PartialHeartbeat {
    pub enabled: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub endpoint_url: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub bearer_token: Option<Option<String>>,
    pub interval_seconds: Option<u64>,
    pub include_printers: Option<bool>,
    pub include_virtual_printers: Option<bool>,
}

/// 配置迁移载荷中的远程任务设置。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PartialRemoteTransferConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat: Option<PartialHeartbeat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub endpoint_url: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "double_option"
    )]
    pub bearer_token: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_interval_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_report_retries: Option<u32>,
}

/// 导入配置前展示给前端的差异预览。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreview {
    pub file_hash: String,
    pub items: Vec<ImportPreviewItem>,
    #[serde(default)]
    pub profiles: Vec<ProfilePreview>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilePreview {
    pub id: String,
    pub name: String,
    pub printer_name: String,
    pub action: String,
    pub error: Option<String>,
}

/// 导入预览中的单个配置项变化。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreviewItem {
    pub key: String,
    pub label: String,
    pub current: String,
    pub next: String,
}

/// 配置导入导出过程中的错误。
#[derive(Debug, Error)]
pub enum ConfigTransferError {
    #[error("不是有效的 PrintBridge 配置文件")]
    InvalidFile,
    #[error("密码错误或文件损坏")]
    InvalidPasswordOrPayload,
    #[error("配置导出失败")]
    Serialize,
    #[error("{0}")]
    InvalidField(String),
}

impl From<io::Error> for ConfigTransferError {
    fn from(error: io::Error) -> Self {
        ConfigTransferError::InvalidField(error.to_string())
    }
}

/// 把加密配置文件写入指定路径。
pub fn write_encrypted_file(
    path: &Path,
    file: &EncryptedConfigFile,
) -> Result<(), ConfigTransferError> {
    let content = serde_json::to_string_pretty(file).map_err(|_| ConfigTransferError::Serialize)?;
    fs::write(path, content)?;
    Ok(())
}

/// 从指定路径读取加密配置文件。
pub fn read_encrypted_file(path: &Path) -> Result<EncryptedConfigFile, ConfigTransferError> {
    let (file, _) = read_encrypted_file_with_hash(path)?;
    Ok(file)
}

/// 读取加密配置文件，并返回文件内容哈希用于导入确认。
pub fn read_encrypted_file_with_hash(
    path: &Path,
) -> Result<(EncryptedConfigFile, String), ConfigTransferError> {
    let content = fs::read_to_string(path).map_err(|_| ConfigTransferError::InvalidFile)?;
    let hash = sha256_hex(content.as_bytes());
    let file = serde_json::from_str::<EncryptedConfigFile>(&content)
        .map_err(|_| ConfigTransferError::InvalidFile)?;
    Ok((file, hash))
}

/// 生成固定 64 位的小写十六进制 SHA-256 摘要。
pub fn sha256_hex(content: &[u8]) -> String {
    let digest = Sha256::digest(content);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut out, "{byte:02x}").expect("writing to String should not fail");
    }
    out
}

mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    /// 序列化可区分“未选择”和“选择为空值”的嵌套 Option。
    pub fn serialize<S, T>(value: &Option<Option<T>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        match value {
            Some(Some(inner)) => serializer.serialize_some(inner),
            Some(None) | None => serializer.serialize_none(),
        }
    }

    /// 反序列化可区分“未选择”和“选择为空值”的嵌套 Option。
    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        Option::<T>::deserialize(deserializer).map(Some)
    }
}

/// 根据导出选项从完整配置构建迁移载荷。
pub fn build_transfer_payload(
    config: &AgentConfig,
    options: &ExportConfigOptions,
) -> ConfigTransferPayload {
    let service = options
        .service_port
        .then_some(PartialServiceTransferConfig {
            port: Some(config.service.port),
        });

    let security =
        (options.allowed_origins || options.allowed_ips).then(|| PartialSecurityTransferConfig {
            allowed_origins: options
                .allowed_origins
                .then(|| config.security.allowed_origins.clone()),
            allowed_ips: options
                .allowed_ips
                .then(|| config.security.allowed_ips.clone()),
        });

    let remote = build_remote_transfer(config, options);

    ConfigTransferPayload {
        format: PAYLOAD_FORMAT.to_string(),
        version: TRANSFER_VERSION,
        config: PartialTransferConfig {
            profiles: if options.profiles {
                config
                    .printing
                    .profiles
                    .iter()
                    .map(|p| serde_json::json!(p))
                    .collect()
            } else {
                vec![]
            },
            service,
            security,
            remote,
        },
    }
}

fn build_remote_transfer(
    config: &AgentConfig,
    options: &ExportConfigOptions,
) -> Option<PartialRemoteTransferConfig> {
    let h = &config.remote.heartbeat;
    let remote = PartialRemoteTransferConfig {
        heartbeat: options.heartbeat.then(|| PartialHeartbeat {
            enabled: Some(h.enabled),
            endpoint_url: Some(h.endpoint_url.clone()),
            bearer_token: options.heartbeat_token.then(|| h.bearer_token.clone()),
            interval_seconds: Some(h.interval_seconds),
            include_printers: Some(h.include_printers),
            include_virtual_printers: Some(h.include_virtual_printers),
        }),
        enabled: options.remote_enabled.then_some(config.remote.enabled),
        endpoint_url: options
            .remote_endpoint_url
            .then(|| config.remote.endpoint_url.clone()),
        bearer_token: options
            .remote_bearer_token
            .then(|| config.remote.bearer_token.clone()),
        poll_interval_seconds: options
            .remote_poll_interval_seconds
            .then_some(config.remote.poll_interval_seconds),
        max_report_retries: options
            .remote_max_report_retries
            .then_some(config.remote.max_report_retries),
    };

    if remote.heartbeat.is_some()
        || remote.enabled.is_some()
        || remote.endpoint_url.is_some()
        || remote.bearer_token.is_some()
        || remote.poll_interval_seconds.is_some()
        || remote.max_report_retries.is_some()
    {
        Some(remote)
    } else {
        None
    }
}

/// 使用密码把配置迁移载荷加密为可保存文件。
pub fn encrypt_payload(
    payload: &ConfigTransferPayload,
    password: &str,
) -> Result<EncryptedConfigFile, ConfigTransferError> {
    let mut salt = [0u8; SALT_LEN];
    let mut nonce = [0u8; NONCE_LEN];
    SysRng
        .try_fill_bytes(&mut salt)
        .and_then(|_| SysRng.try_fill_bytes(&mut nonce))
        .map_err(|_| ConfigTransferError::Serialize)?;

    let mut key = derive_key(password, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&key).map_err(|_| ConfigTransferError::Serialize)?;
    let plaintext = serde_json::to_vec(payload).map_err(|_| ConfigTransferError::Serialize)?;
    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce), plaintext.as_ref())
        .map_err(|_| ConfigTransferError::Serialize)?;
    key.zeroize();

    Ok(EncryptedConfigFile {
        format: ENCRYPTED_FORMAT.to_string(),
        version: TRANSFER_VERSION,
        crypto: CryptoMetadata {
            kdf: "argon2id13".to_string(),
            memory_kib: ARGON2_MEMORY_KIB,
            iterations: ARGON2_ITERATIONS,
            parallelism: ARGON2_PARALLELISM,
            cipher: "aes-256-gcm".to_string(),
            tag_bytes: GCM_TAG_BYTES,
            salt: BASE64.encode(salt),
            nonce: BASE64.encode(nonce),
        },
        payload: BASE64.encode(ciphertext),
    })
}

/// 使用密码解密配置文件并校验载荷格式。
pub fn decrypt_payload(
    file: &EncryptedConfigFile,
    password: &str,
) -> Result<ConfigTransferPayload, ConfigTransferError> {
    validate_envelope(file)?;
    let salt = decode_fixed::<SALT_LEN>(&file.crypto.salt)?;
    let nonce = decode_fixed::<NONCE_LEN>(&file.crypto.nonce)?;
    let ciphertext = BASE64
        .decode(&file.payload)
        .map_err(|_| ConfigTransferError::InvalidPasswordOrPayload)?;

    let mut key = derive_key(password, &salt)?;
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|_| ConfigTransferError::InvalidPasswordOrPayload)?;
    let plaintext = cipher
        .decrypt(&Nonce::from(nonce), ciphertext.as_ref())
        .map_err(|_| ConfigTransferError::InvalidPasswordOrPayload)?;
    key.zeroize();

    let payload = serde_json::from_slice::<ConfigTransferPayload>(&plaintext)
        .map_err(|_| ConfigTransferError::InvalidPasswordOrPayload)?;
    validate_payload(&payload)?;
    Ok(payload)
}

/// 把导入载荷合并到当前配置，并校验字段合法性。
pub fn merge_payload(
    current: &AgentConfig,
    payload: &ConfigTransferPayload,
) -> Result<AgentConfig, ConfigTransferError> {
    plan_import(current, payload, false).map(|v| v.0)
}

/// 对文件中的重复项全部跳过，避免依赖文件顺序。未出现的本地方案保持原样。
fn merge_profiles(
    next: &mut AgentConfig,
    rows: &[serde_json::Value],
    replace: bool,
) -> Vec<ProfilePreview> {
    use print_bridge_core::profiles::PrintProfile;
    use std::collections::HashMap;
    let mut ids = HashMap::new();
    let mut names = HashMap::new();
    let mut items: Vec<_> = rows
        .iter()
        .map(|row| {
            let field = |k: &str| row[k].as_str().unwrap_or("").to_owned();
            let id = field("id");
            let name = field("name").trim().to_owned();
            *ids.entry(id.to_ascii_lowercase()).or_insert(0) += 1;
            *names.entry(name.clone()).or_insert(0) += 1;
            ProfilePreview {
                id,
                name,
                printer_name: field("printer_name"),
                action: "skip".into(),
                error: None,
            }
        })
        .collect();
    let profiles = &mut next.printing.profiles;
    let existing: HashMap<_, _> = profiles
        .iter()
        .enumerate()
        .map(|(i, p)| (p.id.to_ascii_lowercase(), i))
        .collect();
    let owners: HashMap<_, _> = profiles
        .iter()
        .enumerate()
        .map(|(i, p)| (p.name.clone(), i))
        .collect();
    for (row, item) in rows.iter().zip(&mut items) {
        let id = item.id.to_ascii_lowercase();
        let index = existing.get(&id);
        let result = (|| -> Result<(), String> {
            let mut p: PrintProfile =
                serde_json::from_value(row.clone()).map_err(|e| e.to_string())?;
            p.name.clone_from(&item.name);
            p.validate()?;
            if ids[&id] > 1 {
                return Err("Duplicate ID".into());
            }
            if names[&p.name] > 1 || owners.get(&p.name).is_some_and(|i| Some(i) != index) {
                return Err("Duplicate name".into());
            }
            if let Some(&i) = index {
                if !replace {
                    p.printer_name.clone_from(&profiles[i].printer_name);
                }
                item.printer_name.clone_from(&p.printer_name);
                item.action = "update".into();
                profiles[i] = p;
            } else {
                item.action = "add".into();
                profiles.push(p);
            }
            Ok(())
        })();
        item.error = result.err();
    }
    items
}

/// 预览和实际导入共用同一个合并结果。
pub fn plan_import(
    current: &AgentConfig,
    payload: &ConfigTransferPayload,
    replace: bool,
) -> Result<(AgentConfig, ImportPreview), ConfigTransferError> {
    let mut next = merge_settings(current, payload)?;
    let profiles = merge_profiles(&mut next, &payload.config.profiles, replace);
    let mut preview = preview_settings(current, payload, &next);
    preview.profiles = profiles;
    Ok((next, preview))
}

/// 合并原有设置分组。
fn merge_settings(
    current: &AgentConfig,
    payload: &ConfigTransferPayload,
) -> Result<AgentConfig, ConfigTransferError> {
    validate_payload(payload)?;
    let mut next = current.clone();

    if let Some(service) = &payload.config.service {
        if let Some(port) = service.port {
            if port == 0 {
                return Err(ConfigTransferError::InvalidField(
                    "本地端口必须大于 0".to_string(),
                ));
            }
            next.service.port = port;
        }
    }

    if let Some(security) = &payload.config.security {
        if let Some(allowed_origins) = &security.allowed_origins {
            for origin in allowed_origins {
                print_bridge_core::protocol::validate_origin(origin).map_err(|_| {
                    ConfigTransferError::InvalidField(format!("Origin 无效: {origin}"))
                })?;
            }
            next.security.allowed_origins = allowed_origins.clone();
        }
        if let Some(allowed_ips) = &security.allowed_ips {
            for entry in allowed_ips {
                validate_allowed_ip_entry(entry).map_err(ConfigTransferError::InvalidField)?;
            }
            next.security.allowed_ips = allowed_ips.clone();
        }
    }

    if let Some(remote) = &payload.config.remote {
        if let Some(enabled) = remote.enabled {
            next.remote.enabled = enabled;
        }

        if let Some(endpoint_url) = &remote.endpoint_url {
            next.remote.endpoint_url = normalize_endpoint_url(endpoint_url.as_deref())?;
            if next.remote.endpoint_url != current.remote.endpoint_url {
                next.remote.bearer_token = None;
            }
        }

        if let Some(bearer_token) = &remote.bearer_token {
            if let Some(token) = bearer_token
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                next.remote.bearer_token = Some(token.to_string());
            }
        }

        if let Some(patch) = &remote.heartbeat {
            let h = &mut next.remote.heartbeat;
            if let Some(url) = &patch.endpoint_url {
                let url = normalize_endpoint_url(url.as_deref())?;
                if h.endpoint_url != url {
                    h.bearer_token = None;
                }
                h.endpoint_url = url;
            }
            if let Some(token) = &patch.bearer_token {
                h.bearer_token = token.clone();
            }
            if let Some(v) = patch.enabled {
                h.enabled = v;
            }
            if let Some(v) = patch.interval_seconds {
                h.interval_seconds = v;
            }
            if let Some(v) = patch.include_printers {
                h.include_printers = v;
            }
            if let Some(v) = patch.include_virtual_printers {
                h.include_virtual_printers = v;
            }
        }
        if let Some(seconds) = remote.poll_interval_seconds {
            if seconds < MIN_REMOTE_POLL_INTERVAL_SECONDS {
                return Err(ConfigTransferError::InvalidField(format!(
                    "轮询时间必须大于等于 {MIN_REMOTE_POLL_INTERVAL_SECONDS} 秒"
                )));
            }
            next.remote.poll_interval_seconds = seconds;
        }

        if let Some(retries) = remote.max_report_retries {
            if retries == 0 {
                return Err(ConfigTransferError::InvalidField(
                    "上报重试次数必须大于等于 1".to_string(),
                ));
            }
            next.remote.max_report_retries = retries;
        }
    }

    // Only the saving Agent can bind a generated identity to anonymous task history.
    let mut draft = next.remote.clone();
    if draft.heartbeat.enabled && draft.heartbeat != current.remote.heartbeat {
        draft.ensure_device_id();
    }
    draft
        .validate_heartbeat_change(&current.remote)
        .map_err(|e| ConfigTransferError::InvalidField(e.into()))?;
    Ok(next.normalized())
}

/// 生成导入载荷对当前配置的变更预览。
pub fn preview_payload(
    current: &AgentConfig,
    payload: &ConfigTransferPayload,
) -> Result<ImportPreview, ConfigTransferError> {
    plan_import(current, payload, false).map(|v| v.1)
}

/// 构建原有分组的差异。
fn preview_settings(
    current: &AgentConfig,
    payload: &ConfigTransferPayload,
    next: &AgentConfig,
) -> ImportPreview {
    let mut items = Vec::new();

    if payload
        .config
        .service
        .as_ref()
        .is_some_and(|service| service.port.is_some())
    {
        items.push(preview_item(
            "service.port",
            "本地端口",
            current.service.port.to_string(),
            next.service.port.to_string(),
        ));
    }

    if payload
        .config
        .security
        .as_ref()
        .is_some_and(|security| security.allowed_origins.is_some())
    {
        items.push(preview_item(
            "security.allowed_origins",
            "网站白名单",
            format!("{} 项", current.security.allowed_origins.len()),
            format!("{} 项", next.security.allowed_origins.len()),
        ));
    }

    if payload
        .config
        .security
        .as_ref()
        .is_some_and(|security| security.allowed_ips.is_some())
    {
        items.push(preview_item(
            "security.allowed_ips",
            "IP 白名单",
            format!("{} 项", current.security.allowed_ips.len()),
            format!("{} 项", next.security.allowed_ips.len()),
        ));
    }

    if let Some(remote) = &payload.config.remote {
        if let Some(patch) = &remote.heartbeat {
            let summary = |c: &AgentConfig| {
                let h = c.remote.clone().redacted().heartbeat;
                format!(
                    "{} · {} · {} · 打印机 {} · 虚拟 {} · Token {}",
                    display_bool(h.enabled),
                    h.endpoint_url.as_deref().unwrap_or("继承任务接口"),
                    display_seconds(h.interval_seconds),
                    display_bool(h.include_printers),
                    display_bool(h.include_virtual_printers),
                    display_token_current(c.remote.heartbeat.bearer_token.as_deref())
                )
            };
            let mut after = summary(next);
            if patch.bearer_token.is_some() && next.remote.heartbeat.bearer_token.is_some() {
                after.push_str("（将覆盖）");
            }
            items.push(preview_item(
                "remote.heartbeat",
                "设备心跳",
                summary(current),
                after,
            ));
        }
        if remote.enabled.is_some() {
            items.push(preview_item(
                "remote.enabled",
                "远程任务开关",
                display_bool(current.remote.enabled),
                display_bool(next.remote.enabled),
            ));
        }

        if remote.endpoint_url.is_some() {
            items.push(preview_item(
                "remote.endpoint_url",
                "远程任务 URL",
                display_optional_string(current.remote.clone().redacted().endpoint_url.as_deref()),
                display_optional_string(next.remote.clone().redacted().endpoint_url.as_deref()),
            ));
        }

        if remote.bearer_token.is_some() || current.remote.bearer_token != next.remote.bearer_token
        {
            items.push(preview_item(
                "remote.bearer_token",
                "远程任务 Authorization Token",
                display_token_current(current.remote.bearer_token.as_deref()),
                if current.remote.bearer_token.is_some() && next.remote.bearer_token.is_none() {
                    "清空".into()
                } else {
                    display_token_next(remote.bearer_token.as_ref())
                },
            ));
        }

        if remote.poll_interval_seconds.is_some() {
            items.push(preview_item(
                "remote.poll_interval_seconds",
                "轮询时间",
                display_seconds(current.remote.poll_interval_seconds),
                display_seconds(next.remote.poll_interval_seconds),
            ));
        }

        if remote.max_report_retries.is_some() {
            items.push(preview_item(
                "remote.max_report_retries",
                "上报重试次数",
                current.remote.max_report_retries.to_string(),
                next.remote.max_report_retries.to_string(),
            ));
        }
    }

    ImportPreview {
        file_hash: String::new(),
        items,
        profiles: vec![],
    }
}

fn normalize_endpoint_url(value: Option<&str>) -> Result<Option<String>, ConfigTransferError> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let url = Url::parse(value)
        .map_err(|_| ConfigTransferError::InvalidField("远程任务 URL 无效".to_string()))?;

    match url.scheme() {
        "http" | "https" => Ok(Some(value.to_string())),
        _ => Err(ConfigTransferError::InvalidField(
            "远程任务 URL 只支持 http 或 https".to_string(),
        )),
    }
}

fn preview_item(
    key: &str,
    label: &str,
    current: impl Into<String>,
    next: impl Into<String>,
) -> ImportPreviewItem {
    ImportPreviewItem {
        key: key.to_string(),
        label: label.to_string(),
        current: current.into(),
        next: next.into(),
    }
}

fn display_bool(value: bool) -> String {
    if value {
        "开启".to_string()
    } else {
        "关闭".to_string()
    }
}

fn display_optional_string(value: Option<&str>) -> String {
    value.unwrap_or("未设置").to_string()
}

fn display_token_current(value: Option<&str>) -> String {
    if value.is_some_and(|token| !token.trim().is_empty()) {
        "已设置".to_string()
    } else {
        "未设置".to_string()
    }
}

fn display_token_next(value: Option<&Option<String>>) -> String {
    if value
        .and_then(|token| token.as_deref())
        .is_some_and(|token| !token.trim().is_empty())
    {
        "将覆盖".to_string()
    } else {
        "保留当前".to_string()
    }
}

fn display_seconds(value: u64) -> String {
    format!("{value} 秒")
}

fn derive_key(password: &str, salt: &[u8]) -> Result<[u8; KEY_LEN], ConfigTransferError> {
    let params = Params::new(
        ARGON2_MEMORY_KIB,
        ARGON2_ITERATIONS,
        ARGON2_PARALLELISM,
        None,
    )
    .map_err(|_| ConfigTransferError::Serialize)?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; KEY_LEN];
    argon2
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|_| ConfigTransferError::InvalidPasswordOrPayload)?;
    Ok(key)
}

fn decode_fixed<const N: usize>(value: &str) -> Result<[u8; N], ConfigTransferError> {
    let bytes = BASE64
        .decode(value)
        .map_err(|_| ConfigTransferError::InvalidPasswordOrPayload)?;
    bytes
        .try_into()
        .map_err(|_| ConfigTransferError::InvalidPasswordOrPayload)
}

fn validate_envelope(file: &EncryptedConfigFile) -> Result<(), ConfigTransferError> {
    if file.format != ENCRYPTED_FORMAT
        || file.version != TRANSFER_VERSION
        || file.crypto.kdf != "argon2id13"
        || file.crypto.memory_kib != ARGON2_MEMORY_KIB
        || file.crypto.iterations != ARGON2_ITERATIONS
        || file.crypto.parallelism != ARGON2_PARALLELISM
        || file.crypto.cipher != "aes-256-gcm"
        || file.crypto.tag_bytes != GCM_TAG_BYTES
    {
        return Err(ConfigTransferError::InvalidFile);
    }
    Ok(())
}

fn validate_payload(payload: &ConfigTransferPayload) -> Result<(), ConfigTransferError> {
    if payload.format != PAYLOAD_FORMAT || payload.version != TRANSFER_VERSION {
        return Err(ConfigTransferError::InvalidFile);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use print_bridge_core::config::{AgentConfig, RemoteConfig, UiLanguage};

    #[test]
    fn profiles_only_merge_checks_conflicts_and_preserves_local_bindings() {
        use serde_json::json;
        let mut local = sample_config();
        let profile = |id: &str, name: &str| json!({"id":id,"name":name,"printer_name":"Local","paper":{"width_mm":60,"height_mm":40}});
        local.printing.profiles =
            serde_json::from_value(json!([profile("label", "标签"), profile("stay", "保留")]))
                .unwrap();
        let mut options = ExportConfigOptions::all();
        let mut flags = json!(options);
        for (k, v) in flags.as_object_mut().unwrap() {
            *v = json!(k == "profiles");
        }
        options = serde_json::from_value(flags).unwrap();
        let mut payload = build_transfer_payload(&local, &options);
        let config = json!(payload.config);
        assert_eq!(config.as_object().unwrap().len(), 1);
        assert_eq!(config["profiles"][0]["color_mode"], "default");
        let mut update = profile("LABEL", "总部");
        update["printer_name"] = json!("HQ");
        update["color_mode"] = json!("color");
        payload.config.profiles = vec![
            update,
            profile("new", " 新增 "),
            profile("another", "保留"),
            profile("bad!", "X"),
            profile("dupe", "A"),
            profile("DUPE", "B"),
            profile("a", "Same"),
            profile("b", " Same "),
            json!({}),
        ];
        let encrypted = encrypt_payload(&payload, "pass").unwrap();
        let payload = decrypt_payload(&encrypted, "pass").unwrap();
        let (merged, preview) = plan_import(&local, &payload, false).unwrap();
        assert_eq!(preview.profiles[0].action, "update");
        assert_eq!(preview.profiles[0].printer_name, "Local");
        assert_eq!(preview.profiles[1].action, "add");
        assert!(preview.profiles[2..]
            .iter()
            .all(|r| r.action == "skip" && r.error.is_some()));
        assert_eq!(merged.printing.profiles.len(), 3);
        assert_eq!(merged.printing.profiles[0].printer_name, "Local");
        assert_eq!(json!(merged.printing.profiles[0].color_mode), "color");
        assert_eq!(merged.printing.profiles[2].name, "新增");
        let (merged, preview) = plan_import(&local, &payload, true).unwrap();
        assert_eq!(merged.printing.profiles[0].printer_name, "HQ");
        assert_eq!(preview.profiles[0].printer_name, "HQ");
        let mut old = payload;
        old.config.profiles.clear();
        assert_eq!(
            merge_payload(&local, &old).unwrap().printing.profiles,
            local.printing.profiles
        );
    }

    fn sample_config() -> AgentConfig {
        let mut config = AgentConfig::default();
        config.service.port = 19090;
        config.security.allowed_origins = vec!["https://example.com".to_string()];
        config.security.allowed_ips = vec!["127.0.0.1".to_string(), "192.168.1.0/24".to_string()];
        config.remote = RemoteConfig {
            heartbeat: Default::default(),
            enabled: true,
            endpoint_url: Some("https://api.example.com/tasks".to_string()),
            bearer_token: Some("secret-token".to_string()),
            device_id: Some("device-1".to_string()),
            device_name: Some("Front Desk".to_string()),
            poll_interval_seconds: 15,
            max_report_retries: 5,
            history_retention_days: 3,
        };
        config
    }

    #[test]
    fn build_payload_only_includes_selected_fields() {
        let config = sample_config();
        let options = ExportConfigOptions {
            heartbeat: false,
            heartbeat_token: false,
            service_port: true,
            allowed_origins: false,
            allowed_ips: true,
            remote_enabled: true,
            remote_endpoint_url: false,
            remote_bearer_token: false,
            remote_poll_interval_seconds: true,
            profiles: false,
            remote_max_report_retries: false,
        };

        let payload = build_transfer_payload(&config, &options);

        assert_eq!(payload.format, "printbridge-config");
        assert_eq!(payload.version, 1);
        assert_eq!(payload.config.service.unwrap().port, Some(19090));
        let security = payload.config.security.unwrap();
        assert_eq!(security.allowed_origins, None);
        assert_eq!(
            security.allowed_ips,
            Some(vec!["127.0.0.1".to_string(), "192.168.1.0/24".to_string()])
        );
        let remote = payload.config.remote.unwrap();
        assert_eq!(remote.enabled, Some(true));
        assert_eq!(remote.poll_interval_seconds, Some(15));
        assert_eq!(remote.endpoint_url, None);
        assert_eq!(remote.bearer_token, None);
        assert_eq!(remote.max_report_retries, None);
    }

    #[test]
    fn build_payload_does_not_export_ui_language() {
        let mut config = sample_config();
        config.app.language = UiLanguage::En;

        let payload = build_transfer_payload(&config, &ExportConfigOptions::all());
        let json = serde_json::to_string(&payload).unwrap();

        assert!(!json.contains("language"));
        assert!(!json.contains("app"));
    }

    #[test]
    fn encrypted_payload_roundtrips_with_non_empty_password() {
        let payload = build_transfer_payload(&sample_config(), &ExportConfigOptions::all());

        let encrypted = encrypt_payload(&payload, "passw0rd").unwrap();
        let decrypted = decrypt_payload(&encrypted, "passw0rd").unwrap();

        assert_eq!(decrypted, payload);
        assert_eq!(encrypted.format, "printbridge-config-encrypted");
        assert_eq!(encrypted.version, 1);
        assert_eq!(encrypted.crypto.kdf, "argon2id13");
        assert_eq!(encrypted.crypto.memory_kib, 19_456);
        assert_eq!(encrypted.crypto.iterations, 2);
        assert_eq!(encrypted.crypto.parallelism, 1);
        assert_eq!(encrypted.crypto.cipher, "aes-256-gcm");
        assert_eq!(encrypted.crypto.tag_bytes, 16);
    }

    #[test]
    fn encrypted_payload_roundtrips_with_empty_password() {
        let payload = build_transfer_payload(&sample_config(), &ExportConfigOptions::all());

        let encrypted = encrypt_payload(&payload, "").unwrap();
        let decrypted = decrypt_payload(&encrypted, "").unwrap();

        assert_eq!(decrypted, payload);
    }

    #[test]
    fn encrypted_config_file_writes_and_reads_json() {
        let path = std::env::temp_dir().join(format!(
            "printbridge-config-transfer-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let payload = build_transfer_payload(&sample_config(), &ExportConfigOptions::all());
        let encrypted = encrypt_payload(&payload, "").unwrap();
        write_encrypted_file(&path, &encrypted).unwrap();
        let read = read_encrypted_file(&path).unwrap();

        assert_eq!(read, encrypted);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn encrypted_config_file_hash_changes_with_content() {
        let path = std::env::temp_dir().join(format!(
            "printbridge-config-transfer-hash-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let payload = build_transfer_payload(&sample_config(), &ExportConfigOptions::all());
        let first = encrypt_payload(&payload, "first").unwrap();
        write_encrypted_file(&path, &first).unwrap();
        let (_, first_hash) = read_encrypted_file_with_hash(&path).unwrap();

        let second = encrypt_payload(&payload, "second").unwrap();
        write_encrypted_file(&path, &second).unwrap();
        let (_, second_hash) = read_encrypted_file_with_hash(&path).unwrap();

        assert_ne!(first_hash, second_hash);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn decrypt_rejects_wrong_password() {
        let payload = build_transfer_payload(&sample_config(), &ExportConfigOptions::all());
        let encrypted = encrypt_payload(&payload, "right").unwrap();

        let error = decrypt_payload(&encrypted, "wrong").unwrap_err();

        assert!(matches!(
            error,
            ConfigTransferError::InvalidPasswordOrPayload
        ));
    }

    #[test]
    fn decrypts_php_compatible_test_vector() {
        let encrypted = EncryptedConfigFile {
            format: "printbridge-config-encrypted".to_string(),
            version: 1,
            crypto: CryptoMetadata {
                kdf: "argon2id13".to_string(),
                memory_kib: 19_456,
                iterations: 2,
                parallelism: 1,
                cipher: "aes-256-gcm".to_string(),
                tag_bytes: 16,
                salt: "AAECAwQFBgcICQoLDA0ODw==".to_string(),
                nonce: "EBESExQVFhcYGRob".to_string(),
            },
            payload: "OTX3vkYug76bv335qmWdp85pbgu85QfwarlnqhxGoV0U+4sRez0dlwWy+5eIe597KLRqdHg7XJVbjLds/mXROcLHLhTJrJJ+DWpB2Xc6BX2sKii+bziOsb8akhUwxqo=".to_string(),
        };

        let payload = decrypt_payload(&encrypted, "test-password").unwrap();

        assert_eq!(payload.format, "printbridge-config");
        assert_eq!(payload.version, 1);
        assert_eq!(payload.config.service.unwrap().port, Some(17890));
    }

    #[test]
    fn merge_payload_preserves_token_when_missing_null_or_empty() {
        let mut current = sample_config();
        current.remote.bearer_token = Some("existing-token".to_string());

        let mut payload = build_transfer_payload(&current, &ExportConfigOptions::all());
        payload.config.remote.as_mut().unwrap().bearer_token = None;
        let merged = merge_payload(&current, &payload).unwrap();
        assert_eq!(
            merged.remote.bearer_token.as_deref(),
            Some("existing-token")
        );

        payload.config.remote.as_mut().unwrap().bearer_token = Some(None);
        let merged = merge_payload(&current, &payload).unwrap();
        assert_eq!(
            merged.remote.bearer_token.as_deref(),
            Some("existing-token")
        );

        payload.config.remote.as_mut().unwrap().bearer_token = Some(Some(String::new()));
        let merged = merge_payload(&current, &payload).unwrap();
        assert_eq!(
            merged.remote.bearer_token.as_deref(),
            Some("existing-token")
        );
    }

    #[test]
    fn merge_payload_overwrites_token_when_non_empty() {
        let mut current = sample_config();
        current.remote.bearer_token = Some("existing-token".to_string());
        let mut payload = build_transfer_payload(&current, &ExportConfigOptions::all());
        payload.config.remote.as_mut().unwrap().bearer_token = Some(Some("new-token".to_string()));

        let merged = merge_payload(&current, &payload).unwrap();

        assert_eq!(merged.remote.bearer_token.as_deref(), Some("new-token"));
    }

    #[test]
    fn merge_payload_clears_endpoint_url_when_imported_null() {
        let mut current = sample_config();
        current.remote.endpoint_url = Some("https://old.example.com/tasks".to_string());
        let payload = serde_json::from_str::<ConfigTransferPayload>(
            r#"{"format":"printbridge-config","version":1,"config":{"remote":{"endpoint_url":null}}}"#,
        )
        .unwrap();

        assert_eq!(
            payload.config.remote.as_ref().unwrap().endpoint_url,
            Some(None)
        );

        let merged = merge_payload(&current, &payload).unwrap();

        assert_eq!(merged.remote.endpoint_url, None);
    }

    #[test]
    fn merge_payload_replaces_allowed_origins_as_list() {
        let mut current = sample_config();
        current.security.allowed_origins = vec!["https://old.example.com".to_string()];
        let mut payload = build_transfer_payload(&current, &ExportConfigOptions::all());
        payload.config.security.as_mut().unwrap().allowed_origins =
            Some(vec!["https://new.example.com".to_string()]);

        let merged = merge_payload(&current, &payload).unwrap();

        assert_eq!(
            merged.security.allowed_origins,
            vec!["https://new.example.com".to_string()]
        );
    }

    #[test]
    fn merge_payload_replaces_allowed_ips_and_restores_loopback() {
        let current = sample_config();
        let mut payload = build_transfer_payload(&current, &ExportConfigOptions::all());
        payload.config.security.as_mut().unwrap().allowed_ips =
            Some(vec!["10.0.0.0/24".to_string()]);

        let merged = merge_payload(&current, &payload).unwrap();

        assert_eq!(
            merged.security.allowed_ips,
            vec!["127.0.0.1".to_string(), "10.0.0.0/24".to_string()]
        );
    }

    #[test]
    fn merge_payload_rejects_invalid_allowed_ips() {
        let current = sample_config();
        let mut payload = build_transfer_payload(&current, &ExportConfigOptions::all());
        payload.config.security.as_mut().unwrap().allowed_ips = Some(vec!["0.0.0.0".to_string()]);

        assert!(matches!(
            merge_payload(&current, &payload).unwrap_err(),
            ConfigTransferError::InvalidField(_)
        ));
    }

    #[test]
    fn merge_payload_rejects_invalid_values() {
        let current = sample_config();

        let mut invalid_origin = build_transfer_payload(&current, &ExportConfigOptions::all());
        invalid_origin
            .config
            .security
            .as_mut()
            .unwrap()
            .allowed_origins = Some(vec!["not-a-url".to_string()]);
        assert!(matches!(
            merge_payload(&current, &invalid_origin).unwrap_err(),
            ConfigTransferError::InvalidField(_)
        ));

        let mut invalid_poll = build_transfer_payload(&current, &ExportConfigOptions::all());
        invalid_poll
            .config
            .remote
            .as_mut()
            .unwrap()
            .poll_interval_seconds = Some(MIN_REMOTE_POLL_INTERVAL_SECONDS - 1);
        assert!(matches!(
            merge_payload(&current, &invalid_poll).unwrap_err(),
            ConfigTransferError::InvalidField(_)
        ));
    }

    #[test]
    fn heartbeat_url_only_import_revokes_secret_and_keeps_local_id() {
        let mut current = sample_config();
        current.remote.heartbeat.endpoint_url = Some("https://a.test/?secret=old".into());
        current.remote.heartbeat.bearer_token = Some("OLD_TOKEN".into());
        let payload=serde_json::from_value(serde_json::json!({"format":"printbridge-config","version":1,"config":{"remote":{"heartbeat":{"endpoint_url":"https://b.test/?secret=new","enabled":true}}}})).unwrap();
        let next = merge_payload(&current, &payload).unwrap();
        assert_eq!(next.remote.device_id, current.remote.device_id);
        assert!(next.remote.heartbeat.bearer_token.is_none());
        let preview = serde_json::to_string(&preview_payload(&current, &payload).unwrap()).unwrap();
        assert!(!preview.contains("secret=") && !preview.contains("OLD_TOKEN"));
    }

    #[test]
    fn preview_payload_hides_token_value() {
        let current = sample_config();
        let payload = build_transfer_payload(&current, &ExportConfigOptions::all());

        let preview = preview_payload(&current, &payload).unwrap();

        let token = preview
            .items
            .iter()
            .find(|item| item.key == "remote.bearer_token")
            .unwrap();
        assert_eq!(token.current, "已设置");
        assert_eq!(token.next, "将覆盖");
    }
}
