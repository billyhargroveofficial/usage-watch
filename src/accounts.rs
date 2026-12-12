use crate::models::{AccountConfig, ProviderKind};
use anyhow::Result;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
struct T3Settings {
    #[serde(rename = "providerInstances", default)]
    provider_instances: BTreeMap<String, T3ProviderInstance>,
}

#[derive(Debug, Deserialize)]
struct T3ProviderInstance {
    driver: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    enabled: Option<bool>,
    config: Option<T3ProviderConfig>,
}

#[derive(Debug, Deserialize)]
struct T3ProviderConfig {
    #[serde(rename = "binaryPath")]
    binary_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CustomAccountsFile {
    #[serde(default)]
    accounts: Vec<CustomAccountEntry>,
}

#[derive(Debug, Deserialize)]
struct CustomAccountEntry {
    id: String,
    provider: ProviderKind,
    display_name: String,
    data_dir: Option<PathBuf>,
    codex_home: Option<PathBuf>,
    agy_profile_dir: Option<PathBuf>,
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn state_dir() -> PathBuf {
    home_dir().join(".local/share/usage-watch")
}

pub fn agy_profiles_root() -> PathBuf {
    state_dir().join("agy-profiles")
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let out = hasher.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        use std::fmt::Write;
        let _ = write!(&mut s, "{:02x}", b);
    }
    s
}

/// Detect the last authenticated email from an Antigravity ACP/CLI log directory
/// (reads only local log lines "OAuth: authenticated successfully as <email>", never secrets).
pub fn detect_last_agy_email(log_dir: &Path) -> Option<String> {
    let entries = fs::read_dir(log_dir).ok()?;
    let mut logs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("log") {
                return None;
            }
            let mtime = e.metadata().ok()?.modified().ok()?;
            Some((mtime, p))
        })
        .collect();
    logs.sort_by(|a, b| b.0.cmp(&a.0));

    let marker = "OAuth: authenticated successfully as ";
    for (_, path) in logs.into_iter().take(6) {
        let file = match fs::File::open(&path) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let reader = BufReader::new(file);
        let mut last_email = None;
        for line in reader.lines().map_while(Result::ok) {
            if let Some(idx) = line.find(marker) {
                let email = line[idx + marker.len()..].trim();
                if !email.is_empty() && email.contains('@') {
                    last_email = Some(email.to_string());
                }
            }
        }
        if last_email.is_some() {
            return last_email;
        }
    }
    None
}

/// Check if a T3 Code Antigravity instance has its own per-profile `antigravity-oauth-token` file.
pub fn t3_oauth_token_path(acc: &AccountConfig) -> Option<PathBuf> {
    if acc.provider != ProviderKind::Antigravity || !acc.from_t3 {
        return None;
    }
    let p = acc.data_dir.join("antigravity-oauth-token");
    if p.is_file() {
        Some(p)
    } else {
        None
    }
}

/// Check if an isolated AGY profile directory already has a saved file token (from `usage-watch login <id>`).
pub fn isolated_agy_profile_has_auth(profile_dir: &Path) -> bool {
    if !profile_dir.exists() {
        return false;
    }
    // Check marker written by `usage-watch login` OR any auth/token file created by `agy` under antigravity-cli
    let marker = profile_dir.join(".usage-watch-logged-in");
    if marker.exists() {
        return true;
    }
    let cli_dir = profile_dir.join("antigravity-cli");
    if !cli_dir.exists() {
        return false;
    }
    // If agy logged in with AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1, it creates a token file or onboarding+log with OAuth success
    let log_dir = cli_dir.join("log");
    if detect_last_agy_email(&log_dir).is_some() {
        return true;
    }
    false
}

/// Discover all T3 Code Antigravity & Codex accounts + standalone CLI accounts + optional custom accounts.
pub fn discover_accounts() -> Result<Vec<AccountConfig>> {
    let home = home_dir();
    let t3_userdata = home.join(".t3/userdata");
    let t3_settings_path = t3_userdata.join("settings.json");
    let profiles_root = agy_profiles_root();

    let mut accounts: Vec<AccountConfig> = Vec::new();
    let mut seen_ids: HashMap<String, usize> = HashMap::new();

    // 1. Discover from T3 Code settings.json
    if let Ok(raw) = fs::read_to_string(&t3_settings_path) {
        if let Ok(settings) = serde_json::from_str::<T3Settings>(&raw) {
            for (instance_id, inst) in settings.provider_instances {
                let driver = inst.driver.as_deref().unwrap_or("");
                let enabled = inst.enabled.unwrap_or(true);
                let display_name = inst
                    .display_name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| instance_id.clone());
                let binary_path = inst
                    .config
                    .and_then(|c| c.binary_path)
                    .filter(|s| !s.trim().is_empty())
                    .map(PathBuf::from);

                match driver {
                    "antigravity" => {
                        let hash = sha256_hex(&instance_id);
                        let provider_dir = t3_userdata
                            .join("providers/antigravity")
                            .join(&hash);
                        let acp_dir = provider_dir.join("antigravity-acp");
                        let log_dir = acp_dir.join("log");
                        let detected_email = detect_last_agy_email(&log_dir);
                        let profile_dir = profiles_root.join(&instance_id);
                        let is_primary = instance_id == "antigravity";

                        let idx = accounts.len();
                        seen_ids.insert(instance_id.clone(), idx);
                        accounts.push(AccountConfig {
                            id: instance_id,
                            provider: ProviderKind::Antigravity,
                            display_name,
                            enabled,
                            from_t3: true,
                            data_dir: acp_dir,
                            extra_scan_dirs: Vec::new(),
                            agy_profile_dir: Some(profile_dir),
                            use_default_agy_auth: is_primary,
                            codex_home: None,
                            binary_path,
                            detected_email,
                            warning: None,
                        });
                    }
                    "codex" => {
                        let codex_home = if instance_id == "codex" {
                            home.join(".codex")
                        } else {
                            let hash = sha256_hex(&instance_id);
                            let t3_dir = t3_userdata.join("providers/codex").join(&hash);
                            if t3_dir.exists() {
                                t3_dir
                            } else {
                                home.join(".codex")
                            }
                        };
                        let idx = accounts.len();
                        seen_ids.insert(instance_id.clone(), idx);
                        accounts.push(AccountConfig {
                            id: instance_id,
                            provider: ProviderKind::Codex,
                            display_name,
                            enabled,
                            from_t3: true,
                            data_dir: codex_home.clone(),
                            extra_scan_dirs: Vec::new(),
                            agy_profile_dir: None,
                            use_default_agy_auth: false,
                            codex_home: Some(codex_home),
                            binary_path,
                            detected_email: None,
                            warning: None,
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    // 2. Ensure default Codex account (~/.codex) is always present even if omitted from T3 providerInstances
    if !seen_ids.contains_key("codex") {
        let codex_home = home.join(".codex");
        if codex_home.exists() {
            let idx = accounts.len();
            seen_ids.insert("codex".to_string(), idx);
            accounts.push(AccountConfig {
                id: "codex".to_string(),
                provider: ProviderKind::Codex,
                display_name: "Codex".to_string(),
                enabled: true,
                from_t3: true,
                data_dir: codex_home.clone(),
                extra_scan_dirs: Vec::new(),
                agy_profile_dir: None,
                use_default_agy_auth: false,
                codex_home: Some(codex_home),
                binary_path: None,
                detected_email: None,
                warning: None,
            });
        }
    }

    // 3. Standalone Antigravity CLI / IDE transcripts (~/.gemini/antigravity-cli & ~/.gemini/antigravity)
    // Tracked separately from T3 Code accounts so token totals stay clean and attributable!
    let gemini_cli = home.join(".gemini/antigravity-cli");
    let gemini_ide = home.join(".gemini/antigravity");
    if gemini_cli.exists() || gemini_ide.exists() {
        let detected_email = detect_last_agy_email(&gemini_cli.join("log"));
        let mut extra = Vec::new();
        if gemini_ide.exists() {
            extra.push(gemini_ide);
        }
        let idx = accounts.len();
        seen_ids.insert("antigravity_standalone".to_string(), idx);
        accounts.push(AccountConfig {
            id: "antigravity_standalone".to_string(),
            provider: ProviderKind::Antigravity,
            display_name: "agy-cli/IDE (вне T3)".to_string(),
            enabled: true,
            from_t3: false,
            data_dir: gemini_cli,
            extra_scan_dirs: extra,
            agy_profile_dir: None,
            use_default_agy_auth: false, // primary T3 "antigravity" already polls default agy quota
            codex_home: None,
            binary_path: None,
            detected_email,
            warning: None,
        });
    }

    // 4. Optional user-defined extra accounts (~/.config/usage-watch/accounts.json)
    let custom_path = home.join(".config/usage-watch/accounts.json");
    if let Ok(raw) = fs::read_to_string(&custom_path) {
        if let Ok(custom) = serde_json::from_str::<CustomAccountsFile>(&raw) {
            for entry in custom.accounts {
                if seen_ids.contains_key(&entry.id) {
                    continue;
                }
                let data_dir = entry
                    .data_dir
                    .or_else(|| entry.codex_home.clone())
                    .unwrap_or_else(|| profiles_root.join(&entry.id));
                let agy_profile_dir = if entry.provider == ProviderKind::Antigravity {
                    Some(
                        entry
                            .agy_profile_dir
                            .unwrap_or_else(|| profiles_root.join(&entry.id)),
                    )
                } else {
                    None
                };
                accounts.push(AccountConfig {
                    id: entry.id,
                    provider: entry.provider,
                    display_name: entry.display_name,
                    enabled: true,
                    from_t3: false,
                    data_dir,
                    extra_scan_dirs: Vec::new(),
                    agy_profile_dir,
                    use_default_agy_auth: false,
                    codex_home: entry.codex_home,
                    binary_path: None,
                    detected_email: None,
                    warning: None,
                });
            }
        }
    }

    // 5. Annotate warnings if multiple T3 Antigravity instances are sharing the same Keychain email
    let mut email_counts: HashMap<String, Vec<String>> = HashMap::new();
    for acc in &accounts {
        if acc.provider == ProviderKind::Antigravity && acc.from_t3 {
            if let Some(ref em) = acc.detected_email {
                email_counts
                    .entry(em.clone())
                    .or_default()
                    .push(acc.id.clone());
            }
        }
    }
    for acc in &mut accounts {
        if acc.provider == ProviderKind::Antigravity && acc.from_t3 && !acc.use_default_agy_auth {
            let has_t3_file_token = t3_oauth_token_path(acc).is_some();
            let has_isolated = acc
                .agy_profile_dir
                .as_deref()
                .map(isolated_agy_profile_has_auth)
                .unwrap_or(false);
            if !has_t3_file_token && !has_isolated {
                let shared_note = acc
                    .detected_email
                    .as_ref()
                    .and_then(|em| email_counts.get(em))
                    .filter(|ids| ids.len() > 1)
                    .map(|_| {
                        format!(
                            "В T3 Code этот инстанс ходит под тем же Keychain ({}) — для отдельной квоты выполни: usage-watch login {}",
                            acc.detected_email.as_deref().unwrap_or("?"),
                            acc.id
                        )
                    })
                    .unwrap_or_else(|| {
                        format!(
                            "Отдельная квота не привязана — выполни: usage-watch login {}",
                            acc.id
                        )
                    });
                acc.warning = Some(shared_note);
            }
        }
    }

    // Sort cleanly: T3 Antigravity first (primary first), then standalone Antigravity, then Codex
    accounts.sort_by(|a, b| {
        let rank = |x: &AccountConfig| match (x.provider, x.from_t3, x.use_default_agy_auth) {
            (ProviderKind::Antigravity, true, true) => 0,
            (ProviderKind::Antigravity, true, false) => 1,
            (ProviderKind::Antigravity, false, _) => 2,
            (ProviderKind::Codex, true, _) => 3,
            (ProviderKind::Codex, false, _) => 4,
        };
        rank(a).cmp(&rank(b)).then_with(|| a.id.cmp(&b.id))
    });

    Ok(accounts)
}
