use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Antigravity,
    Codex,
}

impl ProviderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderKind::Antigravity => "antigravity",
            ProviderKind::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountConfig {
    /// Stable identifier (e.g. "antigravity", "antigravity_work", "antigravity_standalone", "codex")
    pub id: String,
    pub provider: ProviderKind,
    pub display_name: String,
    pub enabled: bool,
    /// True if discovered from ~/.t3/userdata/settings.json
    pub from_t3: bool,
    /// Path where local transcripts/sessions live for this account
    pub data_dir: PathBuf,
    /// Extra roots for scanning transcripts (e.g. antigravity-cli + antigravity IDE)
    pub extra_scan_dirs: Vec<PathBuf>,
    /// Isolated AGY profile directory (used with ANTIGRAVITY_GEMINI_DIR + AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1)
    pub agy_profile_dir: Option<PathBuf>,
    /// If true, uses default ~/.gemini + macOS Keychain via `agy -p "/usage"` (for primary Antigravity account)
    pub use_default_agy_auth: bool,
    /// CODEX_HOME directory for Codex accounts
    pub codex_home: Option<PathBuf>,
    /// Optional binary path from T3 Code settings (e.g. ~/.npm-global/bin/codex or ~/.local/bin/agy)
    pub binary_path: Option<PathBuf>,
    /// Last authenticated email observed from local logs / CLI
    pub detected_email: Option<String>,
    /// Optional note / warning (e.g., shared keychain detected in T3 logs)
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaBucket {
    pub bucket_id: String,
    pub group_name: String,
    pub label: String,
    pub window: String, // "5h", "weekly", "10080m", etc.
    pub remaining_pct: f64,
    pub used_pct: f64,
    pub reset_at: Option<DateTime<Utc>>,
    pub window_minutes: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaResult {
    /// "agy_print", "agy_print_isolated", "codex_app_server", "codex_rollout", "needs_login", "shared_keychain", "error"
    pub source: String,
    pub email: Option<String>,
    pub plan_type: Option<String>,
    pub credits_balance: Option<f64>,
    pub buckets: Vec<QuotaBucket>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenMetrics {
    pub steps: u64,
    pub input_uncached: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub total_tokens: u64,
    pub est_cost_usd: f64,
}

impl TokenMetrics {
    pub fn add_assign(&mut self, other: &TokenMetrics) {
        self.steps += other.steps;
        self.input_uncached += other.input_uncached;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        self.output += other.output;
        self.reasoning += other.reasoning;
        self.total_tokens += other.total_tokens;
        self.est_cost_usd += other.est_cost_usd;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenEvent {
    pub ts: DateTime<Utc>,
    pub model: String,
    pub input_uncached: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowBreakdown {
    pub label: String,
    pub since: Option<DateTime<Utc>>,
    pub totals: TokenMetrics,
    pub by_model: BTreeMap<String, TokenMetrics>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSnapshot {
    pub polled_at: DateTime<Utc>,
    pub account_id: String,
    pub provider: ProviderKind,
    pub display_name: String,
    pub from_t3: bool,
    pub email: Option<String>,
    pub warning: Option<String>,
    pub quota: QuotaResult,
    pub tokens_current_window: Option<WindowBreakdown>,
    pub tokens_5h_window: Option<WindowBreakdown>,
    pub tokens_today_local: WindowBreakdown,
    pub tokens_last_24h: WindowBreakdown,
    pub tokens_last_7d: WindowBreakdown,
    pub tokens_all_time: WindowBreakdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollReport {
    pub polled_at: DateTime<Utc>,
    pub host: String,
    pub accounts: Vec<AccountSnapshot>,
}
