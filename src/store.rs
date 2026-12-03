use crate::models::{
    AccountConfig, AccountSnapshot, PollReport, ProviderKind, TokenMetrics, WindowBreakdown,
};
use crate::pricing::estimate_cost_usd;
use crate::scanner::{list_account_files, parse_antigravity_transcript, parse_codex_rollout};
use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{params, Connection};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

pub struct Store {
    conn: Connection,
}

#[derive(Debug, Clone)]
pub struct HistoryRow {
    pub polled_at: DateTime<Utc>,
    pub account_id: String,
    pub display_name: String,
    pub bucket_id: String,
    pub remaining_pct: f64,
    pub used_pct: f64,
    pub window_tokens: u64,
    pub window_cost_usd: f64,
    pub source: String,
}

impl Store {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("Не удалось открыть SQLite {}", db_path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS scanned_files (
                file_path TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                mtime_secs INTEGER NOT NULL,
                size_bytes INTEGER NOT NULL,
                scanned_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS token_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                account_id TEXT NOT NULL,
                file_path TEXT NOT NULL,
                ts_unix INTEGER NOT NULL,
                model TEXT NOT NULL,
                input_uncached INTEGER NOT NULL,
                cache_read INTEGER NOT NULL,
                cache_write INTEGER NOT NULL,
                output INTEGER NOT NULL,
                reasoning INTEGER NOT NULL,
                est_cost_usd REAL NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_token_events_acc_ts ON token_events(account_id, ts_unix);
            CREATE INDEX IF NOT EXISTS idx_token_events_file ON token_events(file_path);

            CREATE TABLE IF NOT EXISTS quota_snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                polled_at INTEGER NOT NULL,
                account_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                display_name TEXT NOT NULL,
                email TEXT,
                source TEXT NOT NULL,
                plan_type TEXT,
                credits_balance REAL,
                bucket_id TEXT NOT NULL,
                group_name TEXT NOT NULL,
                window_name TEXT NOT NULL,
                remaining_pct REAL NOT NULL,
                used_pct REAL NOT NULL,
                reset_at INTEGER,
                window_tokens INTEGER NOT NULL,
                window_cost_usd REAL NOT NULL,
                note TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_quota_snapshots_acc_ts ON quota_snapshots(account_id, polled_at);
            "#,
        )?;

        Ok(Self { conn })
    }

    /// Incrementally sync local transcript/rollout files for one account into SQLite.
    /// Only new or modified files (by mtime + size) are parsed.
    pub fn sync_account_files(&mut self, acc: &AccountConfig) -> Result<usize> {
        let files = list_account_files(acc);
        let mut existing: HashMap<String, (i64, i64)> = HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT file_path, mtime_secs, size_bytes FROM scanned_files WHERE account_id = ?1",
            )?;
            let rows = stmt.query_map(params![acc.id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows.flatten() {
                existing.insert(row.0, (row.1, row.2));
            }
        }

        let mut seen_paths: HashSet<String> = HashSet::with_capacity(files.len());
        let mut changed = Vec::new();
        for fm in files {
            let p_str = fm.path.to_string_lossy().to_string();
            seen_paths.insert(p_str.clone());
            match existing.get(&p_str) {
                Some(&(mt, sz)) if mt == fm.mtime_secs && sz == fm.size_bytes => {}
                _ => changed.push((p_str, fm)),
            }
        }

        let deleted: Vec<String> = existing
            .keys()
            .filter(|k| !seen_paths.contains(*k))
            .cloned()
            .collect();

        if changed.is_empty() && deleted.is_empty() {
            return Ok(0);
        }

        let now_unix = Utc::now().timestamp();
        let tx = self.conn.transaction()?;

        for del in &deleted {
            tx.execute("DELETE FROM token_events WHERE file_path = ?1", params![del])?;
            tx.execute("DELETE FROM scanned_files WHERE file_path = ?1", params![del])?;
        }

        let mut reparsed = 0usize;
        {
            let mut del_events = tx.prepare("DELETE FROM token_events WHERE file_path = ?1")?;
            let mut ins_event = tx.prepare(
                "INSERT INTO token_events
                 (account_id, file_path, ts_unix, model, input_uncached, cache_read, cache_write, output, reasoning, est_cost_usd)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            let mut upsert_file = tx.prepare(
                "INSERT INTO scanned_files (file_path, account_id, mtime_secs, size_bytes, scanned_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(file_path) DO UPDATE SET
                   account_id = excluded.account_id,
                   mtime_secs = excluded.mtime_secs,
                   size_bytes = excluded.size_bytes,
                   scanned_at = excluded.scanned_at",
            )?;

            for (p_str, fm) in changed {
                let events = match acc.provider {
                    ProviderKind::Antigravity => parse_antigravity_transcript(&fm.path),
                    ProviderKind::Codex => parse_codex_rollout(&fm.path),
                };
                del_events.execute(params![&p_str])?;
                for ev in events {
                    let cost = estimate_cost_usd(
                        &ev.model,
                        ev.input_uncached,
                        ev.cache_read,
                        ev.cache_write,
                        ev.output,
                    );
                    ins_event.execute(params![
                        &acc.id,
                        &p_str,
                        ev.ts.timestamp(),
                        &ev.model,
                        ev.input_uncached as i64,
                        ev.cache_read as i64,
                        ev.cache_write as i64,
                        ev.output as i64,
                        ev.reasoning as i64,
                        cost,
                    ])?;
                }
                upsert_file.execute(params![
                    &p_str,
                    &acc.id,
                    fm.mtime_secs,
                    fm.size_bytes,
                    now_unix
                ])?;
                reparsed += 1;
            }
        }

        tx.commit()?;
        Ok(reparsed)
    }

    /// Aggregate token metrics for an account since an optional UTC timestamp.
    pub fn query_window(
        &self,
        account_id: &str,
        label: &str,
        since: Option<DateTime<Utc>>,
    ) -> Result<WindowBreakdown> {
        let since_unix = since.map(|dt| dt.timestamp()).unwrap_or(0);
        let mut stmt = self.conn.prepare(
            "SELECT model,
                    COUNT(*),
                    COALESCE(SUM(input_uncached), 0),
                    COALESCE(SUM(cache_read), 0),
                    COALESCE(SUM(cache_write), 0),
                    COALESCE(SUM(output), 0),
                    COALESCE(SUM(reasoning), 0),
                    COALESCE(SUM(est_cost_usd), 0.0)
             FROM token_events
             WHERE account_id = ?1 AND ts_unix >= ?2
             GROUP BY model",
        )?;

        let mut totals = TokenMetrics::default();
        let mut by_model = BTreeMap::new();

        let rows = stmt.query_map(params![account_id, since_unix], |r| {
            let model: String = r.get(0)?;
            let steps: i64 = r.get(1)?;
            let input_uncached: i64 = r.get(2)?;
            let cache_read: i64 = r.get(3)?;
            let cache_write: i64 = r.get(4)?;
            let output: i64 = r.get(5)?;
            let reasoning: i64 = r.get(6)?;
            let est_cost_usd: f64 = r.get(7)?;
            let total_tokens = (input_uncached + cache_read + cache_write + output).max(0) as u64;
            Ok((
                model,
                TokenMetrics {
                    steps: steps.max(0) as u64,
                    input_uncached: input_uncached.max(0) as u64,
                    cache_read: cache_read.max(0) as u64,
                    cache_write: cache_write.max(0) as u64,
                    output: output.max(0) as u64,
                    reasoning: reasoning.max(0) as u64,
                    total_tokens,
                    est_cost_usd,
                },
            ))
        })?;

        for row in rows.flatten() {
            totals.add_assign(&row.1);
            by_model.insert(row.0, row.1);
        }

        Ok(WindowBreakdown {
            label: label.to_string(),
            since,
            totals,
            by_model,
        })
    }

    /// Persist a full poll report into `quota_snapshots`.
    pub fn record_report(&mut self, report: &PollReport) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO quota_snapshots
                 (polled_at, account_id, provider, display_name, email, source, plan_type, credits_balance,
                  bucket_id, group_name, window_name, remaining_pct, used_pct, reset_at,
                  window_tokens, window_cost_usd, note)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            )?;

            let polled_unix = report.polled_at.timestamp();
            for acc in &report.accounts {
                let weekly_tokens = acc
                    .tokens_current_window
                    .as_ref()
                    .map(|w| w.totals.total_tokens)
                    .unwrap_or(acc.tokens_last_7d.totals.total_tokens);
                let weekly_cost = acc
                    .tokens_current_window
                    .as_ref()
                    .map(|w| w.totals.est_cost_usd)
                    .unwrap_or(acc.tokens_last_7d.totals.est_cost_usd);

                if acc.quota.buckets.is_empty() {
                    stmt.execute(params![
                        polled_unix,
                        &acc.account_id,
                        acc.provider.as_str(),
                        &acc.display_name,
                        &acc.email,
                        &acc.quota.source,
                        &acc.quota.plan_type,
                        acc.quota.credits_balance,
                        "none",
                        acc.provider.as_str(),
                        "none",
                        -1.0_f64,
                        -1.0_f64,
                        Option::<i64>::None,
                        weekly_tokens as i64,
                        weekly_cost,
                        &acc.quota.note,
                    ])?;
                } else {
                    for b in &acc.quota.buckets {
                        let (wtok, wcost) = if b.window == "5h" {
                            acc.tokens_5h_window
                                .as_ref()
                                .map(|w| (w.totals.total_tokens, w.totals.est_cost_usd))
                                .unwrap_or((weekly_tokens, weekly_cost))
                        } else {
                            (weekly_tokens, weekly_cost)
                        };
                        stmt.execute(params![
                            polled_unix,
                            &acc.account_id,
                            acc.provider.as_str(),
                            &acc.display_name,
                            &acc.email,
                            &acc.quota.source,
                            &acc.quota.plan_type,
                            acc.quota.credits_balance,
                            &b.bucket_id,
                            &b.group_name,
                            &b.window,
                            b.remaining_pct,
                            b.used_pct,
                            b.reset_at.map(|dt| dt.timestamp()),
                            wtok as i64,
                            wcost,
                            &acc.quota.note,
                        ])?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn query_history(
        &self,
        account_filter: Option<&str>,
        hours: i64,
        limit: usize,
    ) -> Result<Vec<HistoryRow>> {
        let since_unix = Utc::now().timestamp() - hours * 3600;
        let sql = if account_filter.is_some() {
            "SELECT polled_at, account_id, display_name, bucket_id, remaining_pct, used_pct, window_tokens, window_cost_usd, source
             FROM quota_snapshots
             WHERE polled_at >= ?1 AND account_id = ?2
             ORDER BY polled_at DESC
             LIMIT ?3"
        } else {
            "SELECT polled_at, account_id, display_name, bucket_id, remaining_pct, used_pct, window_tokens, window_cost_usd, source
             FROM quota_snapshots
             WHERE polled_at >= ?1
             ORDER BY polled_at DESC
             LIMIT ?2"
        };

        let mut stmt = self.conn.prepare(sql)?;
        let map_row = |r: &rusqlite::Row| -> rusqlite::Result<HistoryRow> {
            let ts: i64 = r.get(0)?;
            Ok(HistoryRow {
                polled_at: Utc.timestamp_opt(ts, 0).single().unwrap_or_else(Utc::now),
                account_id: r.get(1)?,
                display_name: r.get(2)?,
                bucket_id: r.get(3)?,
                remaining_pct: r.get(4)?,
                used_pct: r.get(5)?,
                window_tokens: r.get::<_, i64>(6)?.max(0) as u64,
                window_cost_usd: r.get(7)?,
                source: r.get(8)?,
            })
        };

        let mut rows = Vec::new();
        if let Some(acc) = account_filter {
            for r in stmt.query_map(params![since_unix, acc, limit as i64], map_row)?.flatten() {
                rows.push(r);
            }
        } else {
            for r in stmt.query_map(params![since_unix, limit as i64], map_row)?.flatten() {
                rows.push(r);
            }
        }
        rows.reverse();
        Ok(rows)
    }
}

/// Write `latest.json` atomically so readers never see partial JSON.
pub fn write_latest_json(state_dir: &Path, report: &PollReport) -> Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let tmp = state_dir.join("latest.json.tmp");
    let dst = state_dir.join("latest.json");
    let data = serde_json::to_string_pretty(report)?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, &dst)?;
    Ok(())
}

pub fn read_latest_json(state_dir: &Path) -> Option<PollReport> {
    let dst = state_dir.join("latest.json");
    let raw = std::fs::read_to_string(dst).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Pick the main weekly/primary quota bucket to compute the active quota window start.
pub fn infer_window_starts(
    acc: &AccountSnapshot,
) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let mut weekly_start = None;
    let mut five_h_start = None;
    for b in &acc.quota.buckets {
        if let (Some(reset), Some(mins)) = (b.reset_at, b.window_minutes) {
            let start = reset - chrono::Duration::minutes(mins);
            if b.bucket_id == "gemini-weekly" || b.bucket_id == "codex-primary" || b.window == "weekly" {
                if weekly_start.is_none() {
                    weekly_start = Some(start);
                }
            }
            if b.bucket_id == "gemini-5h" || b.window == "5h" {
                if five_h_start.is_none() {
                    five_h_start = Some(start);
                }
            }
        }
    }
    (weekly_start, five_h_start)
}
