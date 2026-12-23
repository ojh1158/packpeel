//! 봇 설정: 환경 변수(+ 권한 600인 .env)에서만 읽는다.
use std::collections::HashSet;
use std::env;
use std::os::unix::fs::PermissionsExt;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("BOT_TOKEN 이 없습니다. .env 또는 환경 변수에 설정하세요")]
    MissingToken,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bot_token: String,
    pub allowed_user_ids: HashSet<u64>,
    pub tgs_fps: u32,
    pub convert_timeout_secs: u64,
    pub download_concurrency: usize,
    pub convert_concurrency: usize,
    pub zip_split_bytes: u64,
    pub max_file_bytes: u64,
    pub allow_delete_webhook: bool,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let _ = dotenvy::dotenv();
        if let Ok(meta) = std::fs::metadata(".env") {
            let mode = meta.permissions().mode();
            if mode & 0o077 != 0 {
                eprintln!(
                    ".env 권한이 600이 아닙니다 ({:o}). chmod 600 .env 로 고치세요",
                    mode & 0o777
                );
            }
        }
        let bot_token = env::var("BOT_TOKEN").unwrap_or_default().trim().to_string();
        if bot_token.is_empty() {
            return Err(ConfigError::MissingToken);
        }
        Ok(Self {
            bot_token,
            allowed_user_ids: parse_allowed_ids(&env::var("ALLOWED_USER_IDS").unwrap_or_default()),
            tgs_fps: get_u64("TGS_FPS", 30) as u32,
            convert_timeout_secs: get_u64("CONVERT_TIMEOUT", 60),
            download_concurrency: get_u64("DOWNLOAD_CONCURRENCY", 8).max(1) as usize,
            convert_concurrency: get_u64(
                "CONVERT_CONCURRENCY",
                std::thread::available_parallelism()
                    .map(|n| n.get() as u64)
                    .unwrap_or(4),
            )
            .max(1) as usize,
            zip_split_bytes: get_u64("ZIP_SPLIT_BYTES", 45 * 1024 * 1024),
            max_file_bytes: get_u64("MAX_FILE_BYTES", 20 * 1024 * 1024),
            allow_delete_webhook: get_bool("ALLOW_DELETE_WEBHOOK"),
        })
    }
}

fn get_u64(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn get_bool(name: &str) -> bool {
    matches!(
        env::var(name)
            .unwrap_or_default()
            .trim()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "y"
    )
}

pub fn parse_allowed_ids(raw: &str) -> HashSet<u64> {
    raw.replace(',', " ")
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect()
}
