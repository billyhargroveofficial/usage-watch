mod accounts;
mod models;
mod poller;
mod pricing;
mod scanner;
mod store;

use accounts::{discover_accounts, isolated_agy_profile_has_auth, state_dir, t3_oauth_token_path};
use anyhow::{anyhow, Result};
use chrono::{DateTime, Duration, Local, TimeZone, Utc};
use clap::{Parser, Subcommand};
use models::{AccountSnapshot, PollReport, ProviderKind, TokenMetrics};
use poller::{poll_account_quota, run_agy_login};
use std::collections::HashMap;
use std::thread;
use std::time::Duration as StdDuration;
use store::{read_latest_json, write_latest_json, Store};

#[derive(Parser, Debug)]
#[command(
    name = "usage-watch",
    version,
    about = "Фоновый монитор квот и потраченных токенов для Antigravity (через agy -p) и Codex (через codex CLI), раздельно по аккаунтам T3 Code. Ноль прямых API-вызовов."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Запустить фоновый цикл опроса (для LaunchAgent / терминала)
    Daemon {
        /// Интервал между проверками в секундах (по умолчанию 300 = 5 мин)
        #[arg(long, default_value_t = 300)]
        interval: u64,
    },
    /// Сделать один немедленный опрос всех аккаунтов и показать результат
    Once {
        /// Вывести сырой JSON
        #[arg(long)]
        json: bool,
    },
    /// Показать текущий статус (из кеша latest.json или свежий опрос с --fresh)
    Status {
        /// Принудительно опросить прямо сейчас
        #[arg(long)]
        fresh: bool,
        /// Фильтр по account_id или displayName
        #[arg(long)]
        account: Option<String>,
        /// Вывести сырой JSON
        #[arg(long)]
        json: bool,
    },
    /// Показать историю изменений квот и расхода токенов из SQLite
    History {
        /// Фильтр по account_id
        #[arg(long)]
        account: Option<String>,
        /// За сколько часов показать историю
        #[arg(long, default_value_t = 24)]
        hours: i64,
        /// Максимум строк
        #[arg(long, default_value_t = 80)]
        limit: usize,
        /// Вывести JSON
        #[arg(long)]
        json: bool,
    },
    /// Список найденных аккаунтов T3 Code и их статус изоляции
    Accounts,
    /// Авторизовать отдельный Antigravity-аккаунт через официальный `agy` в изолированном профиле (не трогая Keychain)
    Login {
        /// ID или displayName аккаунта (например: antigravity_work)
        account: String,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Status {
        fresh: false,
        account: None,
        json: false,
    }) {
        Commands::Daemon { interval } => run_daemon(interval),
        Commands::Once { json } => {
            let report = run_single_poll()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_report(&report, None);
            }
            Ok(())
        }
        Commands::Status {
            fresh,
            account,
            json,
        } => {
            let report = if fresh {
                run_single_poll()?
            } else if let Some(cached) = read_latest_json(&state_dir()) {
                cached
            } else {
                run_single_poll()?
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_report(&report, account.as_deref());
            }
            Ok(())
        }
        Commands::History {
            account,
            hours,
            limit,
            json,
        } => {
            let db_path = state_dir().join("usage.db");
            let store = Store::open(&db_path)?;
            let rows = store.query_history(account.as_deref(), hours, limit)?;
            if json {
                let items: Vec<_> = rows
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "polled_at": r.polled_at,
                            "account_id": r.account_id,
                            "display_name": r.display_name,
                            "bucket_id": r.bucket_id,
                            "remaining_pct": r.remaining_pct,
                            "used_pct": r.used_pct,
                            "window_tokens": r.window_tokens,
                            "window_cost_usd": r.window_cost_usd,
                            "source": r.source,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                print_history(&rows);
            }
            Ok(())
        }
        Commands::Accounts => {
            let accs = discover_accounts()?;
            println!("Найденные аккаунты (T3 Code + локальные):\n");
            for a in accs {
                let iso = a
                    .agy_profile_dir
                    .as_deref()
                    .map(isolated_agy_profile_has_auth)
                    .unwrap_or(false);
                let has_t3_tok = t3_oauth_token_path(&a).is_some();
                let auth_mode = match a.provider {
                    ProviderKind::Codex => "codex app-server (stdio)".to_string(),
                    ProviderKind::Antigravity if has_t3_tok => {
                        "agy -p (T3 file-token)".to_string()
                    }
                    ProviderKind::Antigravity if iso => {
                        "agy -p (изолированный file-token)".to_string()
                    }
                    ProviderKind::Antigravity if a.use_default_agy_auth => {
                        "agy -p (основной Keychain)".to_string()
                    }
                    ProviderKind::Antigravity if !a.from_t3 => {
                        "общая квота с primary, токены отдельно".to_string()
                    }
                    ProviderKind::Antigravity => {
                        format!("нужен `usage-watch login {}` для отдельной квоты", a.id)
                    }
                };
                println!(
                    "• {:<26} [{:<11}] имя={:<16} email={:<26} | {}",
                    a.id,
                    a.provider.as_str(),
                    a.display_name,
                    a.detected_email.as_deref().unwrap_or("-"),
                    auth_mode
                );
                println!("  данные: {}", a.data_dir.display());
                if let Some(ref w) = a.warning {
                    println!("  ⚠ {}", w);
                }
            }
            Ok(())
        }
        Commands::Login { account } => {
            let accs = discover_accounts()?;
            let needle = account.to_lowercase();
            let target = accs
                .into_iter()
                .find(|a| {
                    a.id.to_lowercase() == needle
                        || a.display_name.to_lowercase() == needle
                })
                .ok_or_else(|| {
                    anyhow!(
                        "Аккаунт `{}` не найден. Посмотри список через `usage-watch accounts`.",
                        account
                    )
                })?;
            run_agy_login(&target)?;
            // Refresh snapshot right after successful login
            let report = run_single_poll()?;
            println!();
            print_report(&report, Some(&target.id));
            Ok(())
        }
    }
}

fn run_daemon(interval_secs: u64) -> Result<()> {
    let interval_secs = interval_secs.max(30);
    eprintln!(
        "[{}] usage-watch daemon запущен (интервал={}с, только agy -p + codex CLI, ноль прямых API)",
        Local::now().format("%Y-%m-%d %H:%M:%S"),
        interval_secs
    );

    loop {
        match run_single_poll() {
            Ok(report) => {
                let summary: Vec<String> = report
                    .accounts
                    .iter()
                    .map(|a| {
                        let main_b = a
                            .quota
                            .buckets
                            .iter()
                            .find(|b| {
                                b.bucket_id == "gemini-weekly"
                                    || b.bucket_id == "codex-primary"
                                    || b.window == "weekly"
                            })
                            .or_else(|| a.quota.buckets.first());
                        let q = match main_b {
                            Some(b) => format!("{:.1}%", b.remaining_pct),
                            None => a.quota.source.clone(),
                        };
                        let tok = a
                            .tokens_current_window
                            .as_ref()
                            .map(|w| w.totals.total_tokens)
                            .unwrap_or(a.tokens_last_7d.totals.total_tokens);
                        format!("{}={}({})", a.display_name, q, fmt_tokens(tok))
                    })
                    .collect();
                eprintln!(
                    "[{}] poll ok: {}",
                    Local::now().format("%Y-%m-%d %H:%M:%S"),
                    summary.join(" | ")
                );
            }
            Err(e) => {
                eprintln!(
                    "[{}] poll error: {:#}",
                    Local::now().format("%Y-%m-%d %H:%M:%S"),
                    e
                );
            }
        }
        thread::sleep(StdDuration::from_secs(interval_secs));
    }
}

fn start_of_local_today_utc() -> DateTime<Utc> {
    let now_local = Local::now();
    let naive_midnight = now_local.date_naive().and_hms_opt(0, 0, 0).unwrap();
    Local
        .from_local_datetime(&naive_midnight)
        .earliest()
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| Utc::now() - Duration::hours(24))
}

fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

fn run_single_poll() -> Result<PollReport> {
    let dir = state_dir();
    let mut store = Store::open(&dir.join("usage.db"))?;
    let accounts = discover_accounts()?;

    let now = Utc::now();
    let today_start = start_of_local_today_utc();
    let last_24h = now - Duration::hours(24);
    let last_7d = now - Duration::days(7);

    let mut snapshots = Vec::with_capacity(accounts.len());

    for acc in accounts {
        // 1. Incrementally index local JSONL files (transcripts / rollouts)
        let _ = store.sync_account_files(&acc);

        // 2. Poll quota strictly via official CLI (`agy -p "/usage"` or `codex app-server`)
        let quota = poll_account_quota(&acc);
        let email = quota.email.clone().or_else(|| acc.detected_email.clone());

        // 3. Query standard windows
        let tokens_today_local = store.query_window(&acc.id, "today", Some(today_start))?;
        let tokens_last_24h = store.query_window(&acc.id, "24h", Some(last_24h))?;
        let tokens_last_7d = store.query_window(&acc.id, "7d", Some(last_7d))?;
        let tokens_all_time = store.query_window(&acc.id, "all", None)?;

        let mut snap = AccountSnapshot {
            polled_at: now,
            account_id: acc.id.clone(),
            provider: acc.provider,
            display_name: acc.display_name.clone(),
            from_t3: acc.from_t3,
            email,
            warning: acc.warning.clone(),
            quota,
            tokens_current_window: None,
            tokens_5h_window: None,
            tokens_today_local,
            tokens_last_24h,
            tokens_last_7d,
            tokens_all_time,
        };

        // 4. Compute exact token burn inside the active quota window (reset_at - window_minutes)
        let (weekly_start, five_h_start) = store::infer_window_starts(&snap);
        if let Some(ws) = weekly_start {
            snap.tokens_current_window = Some(store.query_window(&acc.id, "quota_window", Some(ws))?);
        }
        if let Some(fs) = five_h_start {
            snap.tokens_5h_window = Some(store.query_window(&acc.id, "5h_window", Some(fs))?);
        }

        snapshots.push(snap);
    }

    // Propagate active quota window starts to sibling accounts that share the same provider+email
    // (e.g. standalone `agy` CLI / IDE logs sharing the primary account's weekly/5h window)
    let mut email_windows: HashMap<String, (Option<DateTime<Utc>>, Option<DateTime<Utc>>)> =
        HashMap::new();
    for s in &snapshots {
        if let Some(ref em) = s.email {
            let key = format!("{}:{}", s.provider.as_str(), em);
            let (ws, fs) = store::infer_window_starts(s);
            if ws.is_some() || fs.is_some() {
                email_windows.entry(key).or_insert((ws, fs));
            }
        }
    }
    for s in &mut snapshots {
        if s.tokens_current_window.is_none() || s.tokens_5h_window.is_none() {
            if let Some(ref em) = s.email {
                let key = format!("{}:{}", s.provider.as_str(), em);
                if let Some(&(ws, fs)) = email_windows.get(&key) {
                    if s.tokens_current_window.is_none() {
                        if let Some(w) = ws {
                            s.tokens_current_window =
                                Some(store.query_window(&s.account_id, "quota_window", Some(w))?);
                        }
                    }
                    if s.tokens_5h_window.is_none() {
                        if let Some(f) = fs {
                            s.tokens_5h_window =
                                Some(store.query_window(&s.account_id, "5h_window", Some(f))?);
                        }
                    }
                }
            }
        }
    }

    let report = PollReport {
        polled_at: now,
        host: hostname(),
        accounts: snapshots,
    };

    store.record_report(&report)?;
    write_latest_json(&dir, &report)?;
    Ok(report)
}

fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1e3)
    } else {
        format!("{}", n)
    }
}

fn fmt_countdown(reset_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(r) = reset_at else {
        return "-".to_string();
    };
    let secs = (r - now).num_seconds();
    if secs <= 0 {
        return "сброшен".to_string();
    }
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    let local_str = r.with_timezone(&Local).format("%d.%m %H:%M");
    if days > 0 {
        format!("через {}д {}ч ({})", days, hours, local_str)
    } else if hours > 0 {
        format!("через {}ч {}м ({})", hours, mins, local_str)
    } else {
        format!("через {}м ({})", mins, local_str)
    }
}

fn fmt_bar(remaining_pct: f64, width: usize) -> String {
    let filled = ((remaining_pct / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    format!("[{}{}]", "█".repeat(filled), "░".repeat(width - filled))
}

fn print_window_row(label: &str, m: &TokenMetrics, extra: &str) {
    println!(
        "    {:<16} {:>6} шагов | in {:>7} | cache {:>7} | out {:>7} | всего {:>8} | ~${:>7.2}{}",
        label,
        m.steps,
        fmt_tokens(m.input_uncached),
        fmt_tokens(m.cache_read),
        fmt_tokens(m.output),
        fmt_tokens(m.total_tokens),
        m.est_cost_usd,
        extra
    );
}

fn print_report(report: &PollReport, filter: Option<&str>) {
    let polled_local = report.polled_at.with_timezone(&Local);
    let age_secs = (Utc::now() - report.polled_at).num_seconds().max(0);
    println!(
        "=== usage-watch @ {} | обновлено {} ({}с назад) ===",
        report.host,
        polled_local.format("%Y-%m-%d %H:%M:%S"),
        age_secs
    );

    // Count how many local accounts share each email (e.g., T3 primary + standalone CLI/IDE)
    let mut email_groups: HashMap<String, Vec<&AccountSnapshot>> = HashMap::new();
    for acc in &report.accounts {
        if let Some(ref em) = acc.email {
            email_groups
                .entry(format!("{}:{}", acc.provider.as_str(), em))
                .or_default()
                .push(acc);
        }
    }

    let needle = filter.map(|s| s.to_lowercase());
    for acc in &report.accounts {
        if let Some(ref n) = needle {
            if !acc.account_id.to_lowercase().contains(n)
                && !acc.display_name.to_lowercase().contains(n)
            {
                continue;
            }
        }

        let tag = if acc.from_t3 { "T3" } else { "local" };
        println!(
            "\n[{} / {}] {}  (id: {}, email: {}, источник: {})",
            acc.provider.as_str(),
            tag,
            acc.display_name,
            acc.account_id,
            acc.email.as_deref().unwrap_or("-"),
            acc.quota.source
        );

        if let Some(ref plan) = acc.quota.plan_type {
            if let Some(bal) = acc.quota.credits_balance {
                println!("  План: {} | Кредиты: {:.2}", plan, bal);
            } else {
                println!("  План: {}", plan);
            }
        }

        if let Some(ref w) = acc.warning {
            println!("  ⚠ {}", w);
        }
        if let Some(ref note) = acc.quota.note {
            println!("  ℹ {}", note);
        }

        // Quota buckets
        if !acc.quota.buckets.is_empty() {
            println!("  Квоты:");
            for b in &acc.quota.buckets {
                println!(
                    "    {:<16} {} {:>6.2}% ост (потр {:>5.2}%) | сброс {}",
                    b.bucket_id,
                    fmt_bar(b.remaining_pct, 16),
                    b.remaining_pct,
                    b.used_pct,
                    fmt_countdown(b.reset_at, report.polled_at)
                );
            }
        }

        let shared_email_count = acc
            .email
            .as_ref()
            .and_then(|em| email_groups.get(&format!("{}:{}", acc.provider.as_str(), em)))
            .map(|v| v.len())
            .unwrap_or(1);

        // Token burn
        println!("  Токены:");
        if let Some(ref qw) = acc.tokens_current_window {
            // Only extrapolate 100% pool directly on an account row if no other local bucket shares its email
            let implied = if shared_email_count == 1 {
                acc.quota
                    .buckets
                    .iter()
                    .find(|b| {
                        b.bucket_id == "gemini-weekly"
                            || b.bucket_id == "codex-primary"
                            || b.window == "weekly"
                    })
                    .filter(|b| b.used_pct >= 1.0 && qw.totals.est_cost_usd > 0.0)
                    .map(|b| {
                        format!(
                            " (экстрап. пул ~${:.0})",
                            qw.totals.est_cost_usd / (b.used_pct / 100.0)
                        )
                    })
                    .unwrap_or_default()
            } else {
                String::new()
            };
            print_window_row("Текущее окно", &qw.totals, &implied);
        }
        if let Some(ref fh) = acc.tokens_5h_window {
            print_window_row("Окно 5ч", &fh.totals, "");
        }
        print_window_row("Сегодня", &acc.tokens_today_local.totals, "");
        print_window_row("24 часа", &acc.tokens_last_24h.totals, "");
        print_window_row("7 дней", &acc.tokens_last_7d.totals, "");
        print_window_row("Всего (логи)", &acc.tokens_all_time.totals, "");

        // Top models for current window (or 7d)
        let model_map = acc
            .tokens_current_window
            .as_ref()
            .filter(|w| w.totals.total_tokens > 0)
            .map(|w| &w.by_model)
            .unwrap_or(&acc.tokens_last_7d.by_model);
        if !model_map.is_empty() {
            let mut items: Vec<(&String, &TokenMetrics)> = model_map.iter().collect();
            items.sort_by(|a, b| b.1.total_tokens.cmp(&a.1.total_tokens));
            let top: Vec<String> = items
                .into_iter()
                .take(4)
                .map(|(m, t)| format!("{} {} (~${:.2})", m, fmt_tokens(t.total_tokens), t.est_cost_usd))
                .collect();
            println!("  Модели (окно/7д): {}", top.join(" | "));
        }
    }

    // If multiple local sources share one email (e.g. T3 + standalone CLI/IDE), print combined Mac total
    if needle.is_none() {
        let mut shared_keys: Vec<_> = email_groups
            .iter()
            .filter(|(_, v)| v.len() > 1)
            .collect();
        shared_keys.sort_by(|a, b| a.0.cmp(b.0));
        if !shared_keys.is_empty() {
            println!("\n--- Суммарно на этой машине по общему email ---");
            for (key, list) in shared_keys {
                let mut sum_window = TokenMetrics::default();
                let mut sum_today = TokenMetrics::default();
                let mut sum_7d = TokenMetrics::default();
                let mut has_window = false;
                let mut weekly_used_pct: Option<f64> = None;
                let ids: Vec<&str> = list.iter().map(|a| a.display_name.as_str()).collect();
                for a in list {
                    if let Some(ref qw) = a.tokens_current_window {
                        sum_window.add_assign(&qw.totals);
                        has_window = true;
                    }
                    if weekly_used_pct.is_none() {
                        weekly_used_pct = a
                            .quota
                            .buckets
                            .iter()
                            .find(|b| {
                                b.bucket_id == "gemini-weekly"
                                    || b.bucket_id == "codex-primary"
                                    || b.window == "weekly"
                            })
                            .map(|b| b.used_pct);
                    }
                    sum_today.add_assign(&a.tokens_today_local.totals);
                    sum_7d.add_assign(&a.tokens_last_7d.totals);
                }
                println!("  {}  (источники: {})", key, ids.join(" + "));
                if has_window {
                    let implied = weekly_used_pct
                        .filter(|&u| u >= 1.0 && sum_window.est_cost_usd > 0.0)
                        .map(|u| {
                            format!(
                                " (экстрап. пул ~${:.0})",
                                sum_window.est_cost_usd / (u / 100.0)
                            )
                        })
                        .unwrap_or_default();
                    print_window_row("Текущее окно", &sum_window, &implied);
                }
                print_window_row("Сегодня", &sum_today, "");
                print_window_row("7 дней", &sum_7d, "");
            }
        }
    }
    println!();
}

fn print_history(rows: &[store::HistoryRow]) {
    if rows.is_empty() {
        println!("История пока пуста. Запусти `usage-watch once` или дождитесь тика демона.");
        return;
    }
    println!(
        "{:<17} {:<24} {:<15} {:>8} {:>7} {:>10} {:>9}",
        "Время", "Аккаунт", "Бакет", "Ост %", "Δ%", "Токены", "ΔТокены"
    );
    let mut prev: HashMap<(String, String), (f64, u64)> = HashMap::new();
    for r in rows {
        if r.bucket_id == "none" {
            continue;
        }
        let key = (r.account_id.clone(), r.bucket_id.clone());
        let (d_pct, d_tok) = match prev.get(&key) {
            Some(&(p_rem, p_tok)) => {
                let dp = r.remaining_pct - p_rem;
                let dt = r.window_tokens.saturating_sub(p_tok);
                (format!("{:+.2}%", dp), format!("+{}", fmt_tokens(dt)))
            }
            None => ("-".to_string(), "-".to_string()),
        };
        prev.insert(key, (r.remaining_pct, r.window_tokens));
        println!(
            "{:<17} {:<24} {:<15} {:>7.2}% {:>7} {:>10} {:>9}",
            r.polled_at.with_timezone(&Local).format("%d.%m %H:%M:%S"),
            format!("{} ({})", r.display_name, r.account_id)
                .chars()
                .take(24)
                .collect::<String>(),
            r.bucket_id,
            r.remaining_pct,
            d_pct,
            fmt_tokens(r.window_tokens),
            d_tok
        );
    }
}
