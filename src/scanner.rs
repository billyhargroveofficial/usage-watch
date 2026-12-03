use crate::models::{AccountConfig, ProviderKind, TokenEvent};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct FileMeta {
    pub path: PathBuf,
    pub mtime_secs: i64,
    pub size_bytes: i64,
}

fn file_meta(path: &Path) -> Option<FileMeta> {
    let md = std::fs::metadata(path).ok()?;
    if !md.is_file() {
        return None;
    }
    let mtime_secs = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Some(FileMeta {
        path: path.to_path_buf(),
        mtime_secs,
        size_bytes: md.len() as i64,
    })
}

/// Discover all relevant transcript/rollout files for an account.
pub fn list_account_files(acc: &AccountConfig) -> Vec<FileMeta> {
    let mut out = Vec::new();
    match acc.provider {
        ProviderKind::Antigravity => {
            let mut roots = vec![acc.data_dir.clone()];
            roots.extend(acc.extra_scan_dirs.iter().cloned());
            for root in roots {
                let brain = root.join("brain");
                if !brain.exists() {
                    continue;
                }
                for entry in WalkDir::new(&brain)
                    .max_depth(5)
                    .into_iter()
                    .filter_map(|e| e.ok())
                {
                    if entry.file_name() == "transcript.jsonl" {
                        if let Some(m) = file_meta(entry.path()) {
                            out.push(m);
                        }
                    }
                }
            }
        }
        ProviderKind::Codex => {
            let mut roots = vec![
                acc.data_dir.join("sessions"),
                acc.data_dir.join("archived_sessions"),
            ];
            for extra in &acc.extra_scan_dirs {
                roots.push(extra.join("sessions"));
                roots.push(extra.join("archived_sessions"));
            }
            for root in roots {
                if !root.exists() {
                    continue;
                }
                for entry in WalkDir::new(&root)
                    .max_depth(6)
                    .into_iter()
                    .filter_map(|e| e.ok())
                {
                    let p = entry.path();
                    if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                        if let Some(m) = file_meta(p) {
                            out.push(m);
                        }
                    }
                }
            }
        }
    }
    out
}

/// Parse an Antigravity `transcript.jsonl` file into token events.
/// Note: in Antigravity transcripts, `input_tokens` is uncached input, and `cache_read_tokens` is separate.
pub fn parse_antigravity_transcript(path: &Path) -> Vec<TokenEvent> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let reader = BufReader::new(file);
    let mut events = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("input_tokens") && !line.contains("output_tokens") {
            continue;
        }
        let v: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let input_uncached = v.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        let cache_read = v
            .get("cache_read_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let cache_write = v
            .get("cache_write_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);
        let output = v.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
        let reasoning = v
            .get("thinking_tokens")
            .and_then(|x| x.as_u64())
            .unwrap_or(0);

        if input_uncached == 0 && cache_read == 0 && output == 0 && reasoning == 0 {
            continue;
        }

        let ts = v
            .get("created_at")
            .and_then(|x| x.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);

        let model = v
            .get("model")
            .and_then(|x| x.as_str())
            .unwrap_or("unknown")
            .to_string();

        events.push(TokenEvent {
            ts,
            model,
            input_uncached,
            cache_read,
            cache_write,
            output,
            reasoning,
        });
    }

    events
}

#[derive(Default, Clone, Copy)]
struct CodexCum {
    input_total: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    total: u64,
}

/// Parse a Codex `rollout-*.jsonl` file into deduplicated per-step token events.
/// Note: in Codex `token_count`, `input_tokens` INCLUDES `cached_input_tokens`.
pub fn parse_codex_rollout(path: &Path) -> Vec<TokenEvent> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    let mut current_model = "codex-unknown".to_string();
    let mut prev = CodexCum::default();
    let mut has_prev = false;

    for line in reader.lines().map_while(Result::ok) {
        if !line.contains("\"token_count\"") && !line.contains("\"turn_context\"") {
            continue;
        }
        let v: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let kind = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
        if kind == "turn_context" {
            if let Some(m) = v
                .get("payload")
                .and_then(|p| p.get("model"))
                .and_then(|x| x.as_str())
            {
                if !m.is_empty() {
                    current_model = m.to_string();
                }
            }
            continue;
        }
        if kind != "event_msg" {
            continue;
        }
        let payload = match v.get("payload") {
            Some(p) => p,
            None => continue,
        };
        if payload.get("type").and_then(|x| x.as_str()) != Some("token_count") {
            continue;
        }
        let info = match payload.get("info").filter(|x| !x.is_null()) {
            Some(i) => i,
            None => continue,
        };
        let tot = match info.get("total_token_usage").filter(|x| !x.is_null()) {
            Some(t) => t,
            None => continue,
        };

        let cur = CodexCum {
            input_total: tot.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
            cached: tot
                .get("cached_input_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            cache_write: tot
                .get("cache_write_input_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            output: tot
                .get("output_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            reasoning: tot
                .get("reasoning_output_tokens")
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            total: tot.get("total_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
        };

        let (d_in_total, d_cached, d_cache_write, d_out, d_reas) = if !has_prev {
            has_prev = true;
            prev = cur;
            (
                cur.input_total,
                cur.cached,
                cur.cache_write,
                cur.output,
                cur.reasoning,
            )
        } else if cur.total > prev.total
            || cur.input_total > prev.input_total
            || cur.output > prev.output
        {
            let res = (
                cur.input_total.saturating_sub(prev.input_total),
                cur.cached.saturating_sub(prev.cached),
                cur.cache_write.saturating_sub(prev.cache_write),
                cur.output.saturating_sub(prev.output),
                cur.reasoning.saturating_sub(prev.reasoning),
            );
            prev = cur;
            res
        } else if cur.total == prev.total
            && cur.input_total == prev.input_total
            && cur.output == prev.output
        {
            // Duplicate status emit — skip to avoid double-counting
            continue;
        } else {
            // Cumulative counter reset inside same file — use last_token_usage if available
            prev = cur;
            if let Some(last) = info.get("last_token_usage").filter(|x| !x.is_null()) {
                (
                    last.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
                    last.get("cached_input_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                    last.get("cache_write_input_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                    last.get("output_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                    last.get("reasoning_output_tokens")
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0),
                )
            } else {
                continue;
            }
        };

        if d_in_total == 0 && d_cached == 0 && d_out == 0 && d_reas == 0 {
            continue;
        }

        let input_uncached = d_in_total.saturating_sub(d_cached);
        let ts = v
            .get("timestamp")
            .and_then(|x| x.as_str())
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);

        events.push(TokenEvent {
            ts,
            model: current_model.clone(),
            input_uncached,
            cache_read: d_cached,
            cache_write: d_cache_write,
            output: d_out,
            reasoning: d_reas,
        });
    }

    events
}

/// Extract the latest `rate_limits` snapshot from the most recent Codex rollout JSONL file
/// (used as zero-network fallback if `codex app-server` is unavailable).
pub fn latest_codex_rollout_rate_limits(codex_home: &Path) -> Option<(DateTime<Utc>, Value)> {
    let sessions_dir = codex_home.join("sessions");
    if !sessions_dir.exists() {
        return None;
    }
    let mut files: Vec<FileMeta> = WalkDir::new(&sessions_dir)
        .max_depth(6)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .filter_map(|e| file_meta(e.path()))
        .collect();
    files.sort_by(|a, b| b.mtime_secs.cmp(&a.mtime_secs));

    for fm in files.into_iter().take(12) {
        let file = match File::open(&fm.path) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let reader = BufReader::new(file);
        let mut best: Option<(DateTime<Utc>, Value)> = None;
        for line in reader.lines().map_while(Result::ok) {
            if !line.contains("\"rate_limits\"") {
                continue;
            }
            let v: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if v.get("type").and_then(|x| x.as_str()) != Some("event_msg") {
                continue;
            }
            let payload = match v.get("payload") {
                Some(p) => p,
                None => continue,
            };
            if payload.get("type").and_then(|x| x.as_str()) != Some("token_count") {
                continue;
            }
            let rl = match payload.get("rate_limits").filter(|x| !x.is_null()) {
                Some(r) => r.clone(),
                None => continue,
            };
            let ts = v
                .get("timestamp")
                .and_then(|x| x.as_str())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(Utc::now);
            best = Some((ts, rl));
        }
        if best.is_some() {
            return best;
        }
    }
    None
}
