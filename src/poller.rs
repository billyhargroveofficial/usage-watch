use crate::accounts::{
    detect_last_agy_email, home_dir, isolated_agy_profile_has_auth, state_dir, t3_oauth_token_path,
};
use crate::models::{AccountConfig, ProviderKind, QuotaBucket, QuotaResult};
use crate::scanner::latest_codex_rollout_rate_limits;
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub fn resolve_agy_bin(override_path: Option<&Path>) -> PathBuf {
    if let Ok(p) = std::env::var("USAGE_WATCH_AGY_BIN") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    if let Some(p) = override_path {
        if p.exists() {
            return p.to_path_buf();
        }
    }
    let home = home_dir();
    for pb in [
        home.join(".local/bin/agy"),
        PathBuf::from("/opt/homebrew/bin/agy"),
        PathBuf::from("/usr/local/bin/agy"),
        PathBuf::from("/usr/bin/agy"),
    ] {
        if pb.exists() {
            return pb;
        }
    }
    PathBuf::from("agy")
}

pub fn resolve_codex_bin(override_path: Option<&Path>) -> PathBuf {
    if let Ok(p) = std::env::var("USAGE_WATCH_CODEX_BIN") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    if let Some(p) = override_path {
        if p.exists() {
            return p.to_path_buf();
        }
    }
    let home = home_dir();
    for pb in [
        home.join(".local/bin/codex"),
        home.join(".npm-global/bin/codex"),
        PathBuf::from("/opt/homebrew/bin/codex"),
        PathBuf::from("/usr/local/bin/codex"),
        PathBuf::from("/usr/bin/codex"),
    ] {
        if pb.exists() {
            return pb;
        }
    }
    PathBuf::from("codex")
}

pub fn poll_account_quota(acc: &AccountConfig) -> QuotaResult {
    match acc.provider {
        ProviderKind::Antigravity => poll_antigravity(acc),
        ProviderKind::Codex => poll_codex(acc),
    }
}

fn build_clean_agy_cmd(agy_bin: &Path) -> Command {
    let mut cmd = Command::new(agy_bin);
    // Strip any inherited T3/Antigravity session vars so agy runs cleanly in its intended profile
    for k in [
        "ANTIGRAVITY_LS_ADDRESS",
        "ANTIGRAVITY_CSRF_TOKEN",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_AGENT",
        "ANTIGRAVITY_AGENTAPI_EXE",
        "ANTIGRAVITY_TRAJECTORY_ID",
        "ANTIGRAVITY_CONVERSATION_ID",
        "ANTIGRAVITY_SOURCE_METADATA",
        "ANTIGRAVITY_GEMINI_DIR",
        "GEMINI_HOME",
        "AGY_ACP_FORCE_FILE_STORAGE",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
    ] {
        cmd.env_remove(k);
    }
    cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    cmd
}

/// Prepare a private HOME staging dir containing a copy (0600) of the T3 profile's `antigravity-oauth-token`
/// so `agy -p "/usage"` reads that exact profile without touching macOS Keychain or T3's own `usage-home`.
fn stage_t3_agy_home(acc_id: &str, src_token: &Path) -> Result<PathBuf> {
    let home = state_dir().join("agy-homes").join(acc_id);
    let cli_dir = home.join(".gemini").join("antigravity-cli");
    std::fs::create_dir_all(&cli_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::set_permissions(&cli_dir, std::fs::Permissions::from_mode(0o700));
    }
    let dst_token = cli_dir.join("antigravity-oauth-token");
    std::fs::copy(src_token, &dst_token)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dst_token, std::fs::Permissions::from_mode(0o600));
    }
    Ok(home)
}

/// Poll Antigravity quota strictly via official `agy -p "/usage" --output-format json`.
/// Zero direct API calls.
fn poll_antigravity(acc: &AccountConfig) -> QuotaResult {
    // Priority 1: Per-profile T3 Code `antigravity-oauth-token` file (exact per-account isolation, ignores Keychain)
    let t3_token = t3_oauth_token_path(acc);
    // Priority 2: Isolated file-token profile created via `usage-watch login`
    let isolated_profile = if t3_token.is_none() {
        acc.agy_profile_dir
            .as_deref()
            .filter(|p| isolated_agy_profile_has_auth(p))
    } else {
        None
    };

    if t3_token.is_none() && isolated_profile.is_none() && !acc.use_default_agy_auth {
        if !acc.from_t3 && acc.id == "antigravity_standalone" {
            return QuotaResult {
                source: "shared_with_primary".to_string(),
                email: acc.detected_email.clone(),
                plan_type: None,
                credits_balance: None,
                buckets: Vec::new(),
                note: Some("Квота общая с основным аккаунтом (antigravity), токены считаются отдельно".to_string()),
            };
        }
        return QuotaResult {
            source: "needs_login".to_string(),
            email: acc.detected_email.clone(),
            plan_type: None,
            credits_balance: None,
            buckets: Vec::new(),
            note: Some(format!(
                "Для отдельной квоты через agy -p выполни: usage-watch login {}",
                acc.id
            )),
        };
    }

    let agy_bin = resolve_agy_bin(acc.binary_path.as_deref());
    let mut cmd = build_clean_agy_cmd(&agy_bin);
    // Prevent background daemon from ever popping open a browser window if auth expires
    cmd.env("BROWSER", "/usr/bin/true");

    let mut staged_t3_home: Option<PathBuf> = None;
    let source_name = if let Some(ref tok_path) = t3_token {
        match stage_t3_agy_home(&acc.id, tok_path) {
            Ok(staged_home) => {
                cmd.env("HOME", &staged_home);
                cmd.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
                cmd.env("SSH_CONNECTION", "127.0.0.1 0 127.0.0.1 0");
                staged_t3_home = Some(staged_home);
                "agy_print_t3_token"
            }
            Err(e) => {
                return QuotaResult {
                    source: "error".to_string(),
                    email: acc.detected_email.clone(),
                    plan_type: None,
                    credits_balance: None,
                    buckets: Vec::new(),
                    note: Some(format!("Не удалось подготовить профиль токена T3: {}", e)),
                };
            }
        }
    } else if let Some(profile_dir) = isolated_profile {
        cmd.env("ANTIGRAVITY_GEMINI_DIR", profile_dir);
        cmd.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
        "agy_print_isolated"
    } else {
        "agy_print"
    };

    cmd.args(["-p", "/usage", "--output-format", "json", "--print-timeout", "20s"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return QuotaResult {
                source: "error".to_string(),
                email: acc.detected_email.clone(),
                plan_type: None,
                credits_balance: None,
                buckets: Vec::new(),
                note: Some(format!("Не удалось запустить agy -p: {}", e)),
            };
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let (tx, rx) = mpsc::channel::<(bool, String)>();
    if let Some(mut out) = stdout {
        let tx_out = tx.clone();
        thread::spawn(move || {
            let mut buf = String::new();
            let _ = out.read_to_string(&mut buf);
            let _ = tx_out.send((true, buf));
        });
    }
    if let Some(mut err) = stderr {
        let tx_err = tx.clone();
        thread::spawn(move || {
            let mut buf = String::new();
            let _ = err.read_to_string(&mut buf);
            let _ = tx_err.send((false, buf));
        });
    }
    drop(tx);

    let deadline = Instant::now() + Duration::from_secs(22);
    let mut exited_ok = false;
    let mut timed_out = false;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exited_ok = status.success();
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(80));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }

    let mut stdout_str = String::new();
    let mut stderr_str = String::new();
    while let Ok((is_out, s)) = rx.recv_timeout(Duration::from_millis(500)) {
        if is_out {
            stdout_str = s;
        } else {
            stderr_str = s;
        }
    }

    let combined = format!("{}\n{}", stdout_str, stderr_str);
    if combined.contains("Authentication required") || combined.contains("not logged into") {
        return QuotaResult {
            source: "needs_login".to_string(),
            email: acc.detected_email.clone(),
            plan_type: None,
            credits_balance: None,
            buckets: Vec::new(),
            note: Some(format!(
                "Требуется авторизация agy — выполни: usage-watch login {}",
                acc.id
            )),
        };
    }

    if timed_out {
        return QuotaResult {
            source: "error".to_string(),
            email: acc.detected_email.clone(),
            plan_type: None,
            credits_balance: None,
            buckets: Vec::new(),
            note: Some("Таймаут agy -p \"/usage\" (возможно ждёт OAuth логин)".to_string()),
        };
    }

    let email = if let Some(ref staged_home) = staged_t3_home {
        detect_last_agy_email(&staged_home.join(".gemini/antigravity-cli/log"))
            .or_else(|| acc.detected_email.clone())
    } else if let Some(profile_dir) = isolated_profile {
        detect_last_agy_email(&profile_dir.join("antigravity-cli/log"))
            .or_else(|| acc.detected_email.clone())
    } else {
        detect_last_agy_email(&home_dir().join(".gemini/antigravity-cli/log"))
            .or_else(|| acc.detected_email.clone())
    };

    match parse_agy_usage_json(&stdout_str) {
        Ok(buckets) => QuotaResult {
            source: source_name.to_string(),
            email,
            plan_type: None,
            credits_balance: None,
            buckets,
            note: None,
        },
        Err(e) => QuotaResult {
            source: "error".to_string(),
            email,
            plan_type: None,
            credits_balance: None,
            buckets: Vec::new(),
            note: Some(format!(
                "Ошибка разбора вывода agy -p (exit_ok={}): {}",
                exited_ok, e
            )),
        },
    }
}

fn parse_agy_usage_json(raw: &str) -> Result<Vec<QuotaBucket>> {
    // Find JSON object in stdout (in case agy emitted any log line before JSON)
    let start = raw
        .find('{')
        .ok_or_else(|| anyhow!("JSON не найден в выводе agy -p"))?;
    let v: Value = serde_json::from_str(&raw[start..])
        .context("Невалидный JSON от agy -p \"/usage\"")?;

    let groups = v
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("groups"))
        .and_then(|g| g.as_array())
        .ok_or_else(|| anyhow!("Отсутствует command.data.groups в ответе agy -p"))?;

    let mut buckets = Vec::new();
    for g in groups {
        let group_name = g
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("Unknown")
            .to_string();
        let Some(arr) = g.get("buckets").and_then(|b| b.as_array()) else {
            continue;
        };
        for b in arr {
            let bucket_id = b
                .get("id")
                .and_then(|x| x.as_str())
                .unwrap_or("unknown")
                .to_string();
            let label = b
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or(&bucket_id)
                .to_string();
            let window = b
                .get("window")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let rem_frac = b
                .get("remaining_fraction")
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0);
            let remaining_pct = (rem_frac * 100.0).clamp(0.0, 100.0);
            let used_pct = (100.0 - remaining_pct).clamp(0.0, 100.0);

            let reset_at = b
                .get("reset_time")
                .and_then(|x| x.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc))
                .filter(|dt| dt.timestamp() > 0);

            let window_minutes = match window.as_str() {
                "5h" => Some(300),
                "weekly" => Some(10080),
                _ => None,
            };

            buckets.push(QuotaBucket {
                bucket_id,
                group_name: group_name.clone(),
                label,
                window,
                remaining_pct,
                used_pct,
                reset_at,
                window_minutes,
            });
        }
    }

    Ok(buckets)
}

/// Interactive login helper using official `agy -p "/usage"` in an isolated directory
/// with `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`, without touching the main macOS Keychain.
pub fn run_agy_login(acc: &AccountConfig) -> Result<()> {
    if acc.provider != ProviderKind::Antigravity {
        return Err(anyhow!(
            "Команда login предназначена для Antigravity-аккаунтов (для Codex используй `CODEX_HOME=... codex login`)"
        ));
    }
    let profile_dir = acc
        .agy_profile_dir
        .as_ref()
        .ok_or_else(|| anyhow!("У аккаунта {} нет изолированного профиля", acc.id))?;
    std::fs::create_dir_all(profile_dir)?;

    let agy_bin = resolve_agy_bin(acc.binary_path.as_deref());
    println!(
        "Запуск официальной авторизации `agy` для аккаунта `{}` ({})",
        acc.id, acc.display_name
    );
    println!("Изолированный каталог: {}", profile_dir.display());
    println!("Основной macOS Keychain затронут НЕ будет (AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1).\n");

    let mut cmd = build_clean_agy_cmd(&agy_bin);
    cmd.env("ANTIGRAVITY_GEMINI_DIR", profile_dir);
    cmd.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1");
    cmd.args(["-p", "/usage", "--output-format", "json"]);
    cmd.stdin(Stdio::inherit());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::inherit());

    let output = cmd.output().context("Не удалось запустить agy")?;
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if output.status.success() {
        if let Ok(buckets) = parse_agy_usage_json(&stdout_str) {
            let marker = profile_dir.join(".usage-watch-logged-in");
            let email = detect_last_agy_email(&profile_dir.join("antigravity-cli/log"))
                .unwrap_or_else(|| "unknown".to_string());
            let _ = std::fs::write(&marker, format!("{}\n", email));
            println!(
                "\nГотово! Аккаунт `{}` авторизован как {}. Найдено бакетов квоты: {}.",
                acc.id,
                email,
                buckets.len()
            );
            for b in buckets {
                println!(
                    "  - {} ({}): {:.2}% осталось",
                    b.group_name, b.bucket_id, b.remaining_pct
                );
            }
            return Ok(());
        }
    }

    Err(anyhow!(
        "Авторизация не завершилась получением квоты (exit={}). Вывод:\n{}",
        output.status,
        stdout_str
    ))
}

/// Poll Codex quota strictly via official `codex app-server --listen stdio://` JSON-RPC
/// (fallback: latest local rollout JSONL `rate_limits`). Zero direct HTTP calls.
fn poll_codex(acc: &AccountConfig) -> QuotaResult {
    let codex_home = acc
        .codex_home
        .clone()
        .unwrap_or_else(|| home_dir().join(".codex"));

    match poll_codex_app_server(&codex_home, acc.binary_path.as_deref()) {
        Ok(res) => res,
        Err(err) => {
            // Fallback to local rollout files (still 100% local, zero API)
            if let Some((ts, rl)) = latest_codex_rollout_rate_limits(&codex_home) {
                let (plan_type, credits_balance, buckets) = parse_codex_rate_limits_obj(&rl);
                return QuotaResult {
                    source: "codex_rollout".to_string(),
                    email: acc.detected_email.clone(),
                    plan_type,
                    credits_balance,
                    buckets,
                    note: Some(format!(
                        "Из локального rollout-лога от {} (app-server fallback: {})",
                        ts.format("%Y-%m-%d %H:%M UTC"),
                        err
                    )),
                };
            }
            QuotaResult {
                source: "error".to_string(),
                email: acc.detected_email.clone(),
                plan_type: None,
                credits_balance: None,
                buckets: Vec::new(),
                note: Some(format!("Ошибка codex app-server: {}", err)),
            }
        }
    }
}

fn poll_codex_app_server(codex_home: &Path, binary_path: Option<&Path>) -> Result<QuotaResult> {
    let codex_bin = resolve_codex_bin(binary_path);
    let mut cmd = Command::new(&codex_bin);
    cmd.env("CODEX_HOME", codex_home)
        .args(["app-server", "--listen", "stdio://"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().context("Не удалось запустить codex app-server")?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("Нет stdin у codex app-server"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Нет stdout у codex app-server"))?;

    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": { "name": "usage-watch", "version": "0.1.0" },
                "capabilities": { "experimentalApi": true }
            }
        }),
        json!({
            "jsonrpc": "2.0",
            "method": "initialized"
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "account/read",
            "params": {}
        }),
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "account/rateLimits/read",
            "params": {}
        }),
    ];

    for req in &requests {
        writeln!(stdin, "{}", req)?;
    }
    stdin.flush()?;

    let (tx, rx) = mpsc::channel::<Value>();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut account_resp: Option<Value> = None;
    let mut limits_resp: Option<Value> = None;

    while Instant::now() < deadline && (account_resp.is_none() || limits_resp.is_none()) {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem.min(Duration::from_millis(400))) {
            Ok(v) => match v.get("id").and_then(|x| x.as_i64()) {
                Some(2) => account_resp = Some(v),
                Some(3) => limits_resp = Some(v),
                _ => {}
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

    let email = account_resp
        .as_ref()
        .and_then(|v| v.get("result"))
        .and_then(|r| r.get("account"))
        .and_then(|a| a.get("email"))
        .and_then(|e| e.as_str())
        .map(|s| s.to_string());

    let account_plan = account_resp
        .as_ref()
        .and_then(|v| v.get("result"))
        .and_then(|r| r.get("account"))
        .and_then(|a| a.get("planType"))
        .and_then(|e| e.as_str())
        .map(|s| s.to_string());

    let limits_result = limits_resp
        .as_ref()
        .and_then(|v| v.get("result"))
        .ok_or_else(|| anyhow!("Нет ответа account/rateLimits/read от codex app-server"))?;

    let primary_rl = limits_result
        .get("rateLimits")
        .ok_or_else(|| anyhow!("Поле rateLimits отсутствует"))?;

    let (rl_plan, credits_balance, mut buckets) = parse_codex_rate_limits_obj(primary_rl);

    // Also inspect rateLimitsByLimitId for any additional model-specific buckets
    if let Some(by_id) = limits_result
        .get("rateLimitsByLimitId")
        .and_then(|x| x.as_object())
    {
        for (limit_id, obj) in by_id {
            if limit_id == "codex" {
                continue;
            }
            let (_, _, extra_buckets) = parse_codex_rate_limits_obj(obj);
            buckets.extend(extra_buckets);
        }
    }

    Ok(QuotaResult {
        source: "codex_app_server".to_string(),
        email,
        plan_type: rl_plan.or(account_plan),
        credits_balance,
        buckets,
        note: None,
    })
}

fn parse_codex_rate_limits_obj(rl: &Value) -> (Option<String>, Option<f64>, Vec<QuotaBucket>) {
    let limit_id = rl
        .get("limitId")
        .or_else(|| rl.get("limit_id"))
        .and_then(|x| x.as_str())
        .unwrap_or("codex");
    let group_name = rl
        .get("limitName")
        .or_else(|| rl.get("limit_name"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("Codex ({})", limit_id));

    let plan_type = rl
        .get("planType")
        .or_else(|| rl.get("plan_type"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());

    let credits_balance = rl
        .get("credits")
        .and_then(|c| c.get("balance"))
        .and_then(|b| {
            b.as_f64()
                .or_else(|| b.as_str().and_then(|s| s.parse::<f64>().ok()))
        });

    let mut buckets = Vec::new();
    for (slot_key, slot_label) in [("primary", "Primary Limit"), ("secondary", "Secondary Limit")] {
        let Some(slot) = rl.get(slot_key).filter(|x| !x.is_null()) else {
            continue;
        };
        let used_pct = slot
            .get("usedPercent")
            .or_else(|| slot.get("used_percent"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0)
            .clamp(0.0, 100.0);
        let remaining_pct = (100.0 - used_pct).clamp(0.0, 100.0);

        let window_minutes = slot
            .get("windowDurationMins")
            .or_else(|| slot.get("window_minutes"))
            .and_then(|x| x.as_i64());

        let window = match window_minutes {
            Some(300) => "5h".to_string(),
            Some(10080) => "weekly".to_string(),
            Some(m) if m % 1440 == 0 => format!("{}d", m / 1440),
            Some(m) if m % 60 == 0 => format!("{}h", m / 60),
            Some(m) => format!("{}m", m),
            None => slot_key.to_string(),
        };

        let reset_at = slot
            .get("resetsAt")
            .or_else(|| slot.get("resets_at"))
            .and_then(|x| x.as_i64())
            .and_then(|ts| Utc.timestamp_opt(ts, 0).single());

        buckets.push(QuotaBucket {
            bucket_id: format!("{}-{}", limit_id, slot_key),
            group_name: group_name.clone(),
            label: format!("{} ({})", slot_label, window),
            window,
            remaining_pct,
            used_pct,
            reset_at,
            window_minutes,
        });
    }

    (plan_type, credits_balance, buckets)
}
