use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub device: DeviceConfig,
    pub server: ServerConfig,
    pub local_control: LocalControlConfig,
    pub storage: StorageConfig,
    pub collector: CollectorConfig,
    #[serde(default)]
    pub privacy: PrivacyConfig,
    #[serde(default)]
    pub rules: Vec<AutoTagRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceConfig {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub base_url: String,
    pub auth_token: String,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_sec: u64,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_sec: u64,
    #[serde(default = "default_sync_interval")]
    pub sync_interval_sec: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalControlConfig {
    #[serde(default = "default_local_listen")]
    pub listen: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    pub data_dir: String,
    pub db_path: String,
    pub assets_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectorConfig {
    #[serde(default = "default_min_window_ms")]
    pub min_window_duration_ms: i64,
    #[serde(default = "default_idle_threshold")]
    pub idle_threshold_sec: u64,
    #[serde(default = "default_screenshot_interval")]
    pub screenshot_interval_sec: u64,
    #[serde(default = "default_metrics_interval")]
    pub metrics_interval_sec: u64,
    #[serde(default = "default_true")]
    pub enable_screenshots: bool,
    #[serde(default = "default_true")]
    pub enable_hourly_webcam: bool,
    #[serde(default = "default_true")]
    pub enable_metrics: bool,
    #[serde(default = "default_dhash_threshold")]
    pub dhash_dedup_threshold: u32,
    #[serde(default = "default_true")]
    pub enable_tray: bool,
    #[serde(default = "default_true")]
    pub enable_away_prompt: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PrivacyConfig {
    #[serde(default)]
    pub redact_processes: Vec<String>,
    #[serde(default)]
    pub redact_title_patterns: Vec<String>,
    #[serde(default)]
    pub skip_screenshot_processes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoTagRule {
    pub name: String,
    #[serde(default)]
    pub process: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub document_contains: Option<String>,
    #[serde(default)]
    pub title_regex: Option<String>,
    #[serde(default)]
    pub in_meeting: Option<bool>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

fn default_connect_timeout() -> u64 { 5 }
fn default_request_timeout() -> u64 { 30 }
fn default_sync_interval() -> u64 { 30 }
fn default_local_listen() -> String { "127.0.0.1:8781".to_string() }
fn default_min_window_ms() -> i64 { 500 }
fn default_idle_threshold() -> u64 { 300 }
fn default_screenshot_interval() -> u64 { 180 }
fn default_metrics_interval() -> u64 { 10 }
fn default_true() -> bool { true }
fn default_dhash_threshold() -> u32 { 3 }

impl Config {
    pub fn load_file<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let raw = fs::read_to_string(path.as_ref())
            .map_err(|e| format!("read config {:?}: {}", path.as_ref(), e))?;
        toml::from_str(&raw).map_err(|e| format!("parse config toml: {}", e))
    }
}
