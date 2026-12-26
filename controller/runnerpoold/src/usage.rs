//! On-demand Colab usage and cost reporting from existing systemd journal logs.
//!
//! No daemon, no database, no background polling, and no external monitoring services:
//! `runnerpoold usage` reads `journalctl` (or a journal file) on demand, combines
//! structured `colab_usage` lifecycle events with a best-effort legacy parser for
//! older logs, optionally fetches Google's live `/tun/m/ccu-info` balance, and clearly
//! separates **calculated consumption** (runtime duration × hourly shape rate) from
//! **Google's reported balance**.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use serde::Serialize;
use tokio::process::Command;

use crate::colab::{AuthorizedUserCreds, CcuInfo, ColabClient};
use crate::config::Config;
use crate::model::ColabShape;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageWindow {
    All,
    Today,
    Month,
    Since(String),
}

#[derive(Debug, Clone)]
pub struct UsageQuery {
    pub window: UsageWindow,
    pub unit: String,
    pub repo_filter: Option<String>,
    pub jobs_per_workflow_override: Option<f64>,
    pub include_live: bool,
    pub journal_file: Option<PathBuf>,
}

/// Derives the default systemd unit name from the config file path
/// (`/etc/runnerpool/runnerpoold.toml` -> `runnerpoold.service`;
/// `/etc/runnerpool/dreaming.toml` -> `runnerpoold-dreaming.service`).
pub fn default_unit_for_config(config_path: &Path) -> String {
    match config_path.file_stem().and_then(|s| s.to_str()) {
        Some("runnerpoold") | None => "runnerpoold.service".to_string(),
        Some(stem) => format!("runnerpoold-{stem}.service"),
    }
}

#[derive(Debug, Clone)]
pub struct WindowBounds {
    pub label: String,
    pub since: Option<String>,
    pub cutoff_utc: Option<DateTime<Utc>>,
    pub generated_at: DateTime<Utc>,
}

/// Computes window bounds for a [`UsageWindow`].
pub fn resolve_window(window: &UsageWindow) -> WindowBounds {
    let generated_at = Utc::now();
    match window {
        UsageWindow::All => WindowBounds { label: "all".to_string(), since: None, cutoff_utc: None, generated_at },
        UsageWindow::Today => {
            let today = Local::now().date_naive();
            let naive = today.and_hms_opt(0, 0, 0).expect("valid midnight");
            let since_str = naive.format("%Y-%m-%d %H:%M:%S").to_string();
            let cutoff = Local.from_local_datetime(&naive).earliest().map(|dt| dt.with_timezone(&Utc));
            WindowBounds { label: "today".to_string(), since: Some(since_str), cutoff_utc: cutoff, generated_at }
        }
        UsageWindow::Month => {
            let today = Local::now().date_naive();
            let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).expect("valid first of month");
            let naive = first.and_hms_opt(0, 0, 0).expect("valid midnight");
            let since_str = naive.format("%Y-%m-%d %H:%M:%S").to_string();
            let cutoff = Local.from_local_datetime(&naive).earliest().map(|dt| dt.with_timezone(&Utc));
            WindowBounds { label: "month".to_string(), since: Some(since_str), cutoff_utc: cutoff, generated_at }
        }
        UsageWindow::Since(spec) => {
            let cutoff = DateTime::parse_from_rfc3339(spec).ok().map(|dt| dt.with_timezone(&Utc));
            WindowBounds { label: format!("since:{spec}"), since: Some(spec.clone()), cutoff_utc: cutoff, generated_at }
        }
    }
}

/// Reads log lines on demand from either a local file or `journalctl -u <unit>`.
pub async fn read_log_lines(query: &UsageQuery, since_arg: Option<&str>) -> Result<Vec<String>> {
    if let Some(path) = &query.journal_file {
        let content = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("reading journal file {}", path.display()))?;
        return Ok(content.lines().map(str::to_string).collect());
    }
    let mut cmd = Command::new("journalctl");
    cmd.args(["-u", &query.unit, "--no-pager", "--output=short-iso-precise"]);
    if let Some(since) = since_arg {
        cmd.args(["--since", since]);
    }
    let out = cmd.kill_on_drop(true).output().await.context("running journalctl")?;
    if !out.status.success() {
        bail!("journalctl -u {} failed ({}): {}", query.unit, out.status, String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect())
}

/// Fetches Google's live reported balance/rate using the configured Colab credentials.
pub async fn fetch_live_ccu(cfg: &Config) -> Result<Option<CcuInfo>, String> {
    let Some(cc) = &cfg.colab else {
        return Ok(None);
    };
    let creds = AuthorizedUserCreds::load_root_file(&cc.credentials_file)
        .map_err(|e| format!("reading Colab credentials: {e}"))?;
    let client = ColabClient::new(&cc.domain, &cc.token_url, creds).map_err(|e| format!("Colab client init: {e}"))?;
    client.ccu_info().await.map(Some).map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Serialize)]
pub struct UsageReport {
    pub window: WindowInfo,
    pub google_reported: GoogleReportedUsage,
    pub calculated: CalculatedUsage,
}

#[derive(Debug, Clone, Serialize)]
pub struct WindowInfo {
    pub label: String,
    pub since: Option<String>,
    pub unit: String,
    pub repo_filter: Option<String>,
    pub generated_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct GoogleReportedUsage {
    pub live_fetched: bool,
    pub live_error: Option<String>,
    pub current_balance_ccu: Option<f64>,
    pub consumption_rate_hourly: Option<f64>,
    pub active_assignments: Option<u32>,
    pub reserve_ccu: f64,
    pub usable_balance_ccu: Option<f64>,
    pub window_balance_start_ccu: Option<f64>,
    pub window_balance_end_ccu: Option<f64>,
    pub window_balance_delta_ccu: Option<f64>,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DurationStats {
    pub count: u64,
    pub avg_s: f64,
    pub min_s: u64,
    pub max_s: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CalculatedUsage {
    pub structured_runtimes: u64,
    pub legacy_estimated_runtimes: u64,
    pub runtimes_assigned: u64,
    pub runtimes_released: u64,
    pub workers_provisioned: u64,
    pub warm_reused_workers: u64,
    pub jobs_started: u64,
    pub jobs_completed: u64,
    pub matched_completed_jobs: u64,
    pub total_runtime_s: u64,
    pub active_runtime_s: u64,
    pub idle_runtime_s: u64,
    pub idle_pct: f64,
    pub total_ccu: f64,
    pub structured_total_ccu: f64,
    pub active_ccu: f64,
    pub idle_ccu: f64,
    pub avg_ccu_per_worker: Option<f64>,
    pub avg_ccu_per_job: Option<f64>,
    pub job_duration_s: Option<DurationStats>,
    pub queue_wait_s: Option<DurationStats>,
    pub by_repo_shape: Vec<RepoShapeUsage>,
    pub remaining_capacity: Vec<WorkflowCapacityEstimate>,
    /// `runnerpoold job` runtimes. Not part of any figure above; left out under a repo filter.
    pub standalone_jobs: Vec<StandaloneUsage>,
    /// `total_ccu` plus the standalone jobs.
    pub combined_ccu: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StandaloneUsage {
    /// Colab accelerator name, or `NONE` for a CPU runtime.
    pub gpu: String,
    pub shape: String,
    pub jobs: u64,
    pub total_runtime_s: u64,
    pub total_ccu: f64,
    /// Jobs whose hourly rate is unknown, so their cost is missing from `total_ccu`.
    pub unpriced_jobs: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepoShapeUsage {
    pub repo: String,
    pub shape: String,
    pub hourly_rate_ccu: f64,
    pub runtimes_assigned: u64,
    pub runtimes_released: u64,
    pub structured_runtimes: u64,
    pub legacy_estimated_runtimes: u64,
    pub workers_provisioned: u64,
    pub warm_reused_workers: u64,
    pub jobs_started: u64,
    pub jobs_completed: u64,
    pub matched_completed_jobs: u64,
    pub total_runtime_s: u64,
    pub active_runtime_s: u64,
    pub idle_runtime_s: u64,
    pub idle_pct: f64,
    pub total_ccu: f64,
    pub structured_total_ccu: f64,
    pub active_ccu: f64,
    pub idle_ccu: f64,
    pub avg_ccu_per_worker: Option<f64>,
    pub avg_ccu_per_job: Option<f64>,
    pub job_duration_s: Option<DurationStats>,
    pub queue_wait_s: Option<DurationStats>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowCapacityEstimate {
    pub repo: String,
    pub shape: String,
    pub usable_balance_ccu: f64,
    pub reserve_preserved_ccu: f64,
    pub sample_completed_jobs: u64,
    pub sample_structured_ccu: f64,
    pub avg_ccu_per_job: f64,
    pub jobs_per_workflow: f64,
    pub jobs_per_workflow_source: String,
    pub avg_ccu_per_workflow: f64,
    pub estimated_remaining_jobs: u64,
    pub estimated_remaining_workflows: u64,
}

#[derive(Default)]
struct StatsAccum {
    count: u64,
    sum: u64,
    min: u64,
    max: u64,
}

impl StatsAccum {
    fn push(&mut self, v: u64) {
        if self.count == 0 {
            self.min = v;
            self.max = v;
        } else {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
        self.count += 1;
        self.sum = self.sum.saturating_add(v);
    }

    fn finish(&self) -> Option<DurationStats> {
        if self.count == 0 {
            return None;
        }
        Some(DurationStats {
            count: self.count,
            avg_s: round2(self.sum as f64 / self.count as f64),
            min_s: self.min,
            max_s: self.max,
        })
    }
}

#[derive(Default)]
struct BucketAccum {
    runtimes_assigned: u64,
    runtimes_released: u64,
    structured_runtimes: u64,
    legacy_estimated_runtimes: u64,
    /// Distinct workers observed in `worker_assigned` events.
    assigned_workers: HashSet<String>,
    /// Maps worker name -> Colab runtime endpoint (from `worker_assigned` / `worker_finished`).
    worker_endpoint: HashMap<String, String>,
    /// Endpoints that have emitted a structured `runtime_released` event in this bucket.
    released_structured_endpoints: HashSet<String>,
    /// Cumulative `workers=` count from `runtime_released` (covers workers assigned before window start).
    released_workers_count: u64,
    /// Provisioned workers reconstructed from legacy logs (never counted as completed jobs).
    legacy_workers_provisioned: u64,
    warm_reused_workers: u64,
    /// Distinct workers confirmed by GitHub `job_started`.
    started_job_workers: HashSet<String>,
    /// Distinct workers confirmed by `job_completed` (or `job_started` + `worker_finished`).
    completed_job_workers: HashSet<String>,
    /// Workers whose `worker_finished` arrived, with duration (applied only if worker started a job).
    finished_worker_durations: HashMap<String, u64>,
    /// Workers whose `job_completed` already recorded an exact job duration.
    completed_job_durations_recorded: HashSet<String>,
    total_runtime_s: u64,
    active_runtime_s: u64,
    idle_runtime_s: u64,
    total_ccu: f64,
    structured_total_ccu: f64,
    active_ccu: f64,
    idle_ccu: f64,
    job_durations: StatsAccum,
    queue_waits: StatsAccum,
    /// Distinct worker names observed per GitHub `run_id`, used to infer jobs/workflow.
    run_workers: HashMap<u64, HashSet<String>>,
}

impl BucketAccum {
    fn workers_provisioned(&self) -> u64 {
        (self.assigned_workers.len() as u64).max(self.released_workers_count) + self.legacy_workers_provisioned
    }

    /// Completed jobs whose worker ran on a structured runtime that has already released.
    /// Keeps cost-per-job numerators and denominators strictly in the same reporting period.
    fn matched_completed_jobs(&self) -> u64 {
        self.completed_job_workers
            .iter()
            .filter(|w| self.worker_endpoint.get(*w).is_some_and(|ep| self.released_structured_endpoints.contains(ep)))
            .count() as u64
    }

    fn finalize_jobs(&mut self) {
        // Any worker that had both `job_started` and `worker_finished` (even if `job_completed`
        // was missed across a GitHub API hiccup or restart) counts as a completed job; workers
        // that never had `job_started` remain unused and never count as completed jobs.
        let started_and_finished: Vec<(String, u64)> = self
            .finished_worker_durations
            .iter()
            .filter(|(w, _)| self.started_job_workers.contains(*w))
            .map(|(w, d)| (w.clone(), *d))
            .collect();
        for (w, dur) in started_and_finished {
            self.completed_job_workers.insert(w.clone());
            if self.completed_job_durations_recorded.insert(w) {
                self.job_durations.push(dur);
            }
        }
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn round6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

fn repo_matches(repo: &str, filter: Option<&str>) -> bool {
    let Some(f) = filter else { return true };
    let f = f.trim();
    if f.is_empty() {
        return true;
    }
    if repo.eq_ignore_ascii_case(f) {
        return true;
    }
    repo.rsplit('/').next().is_some_and(|short| short.eq_ignore_ascii_case(f))
}

/// Extracts an RFC 3339 / `short-iso-precise` timestamp from a journal line.
fn parse_line_timestamp(line: &str) -> Option<DateTime<Utc>> {
    // `journalctl --output=short-iso-precise` starts with e.g. `2026-12-25T04:06:09.263504+0000`
    // or `-0500` (missing colon in offset); tracing lines also embed RFC 3339 `2026-12-25T04:06:09.263504Z`.
    for tok in line.split_whitespace().take(6) {
        if tok.len() >= 20 && tok.as_bytes().get(4) == Some(&b'-') && tok.as_bytes().get(10) == Some(&b'T') {
            if let Ok(dt) = DateTime::parse_from_rfc3339(tok) {
                return Some(dt.with_timezone(&Utc));
            }
            if let Ok(dt) = DateTime::parse_from_str(tok, "%Y-%m-%dT%H:%M:%S%.f%z") {
                return Some(dt.with_timezone(&Utc));
            }
        }
    }
    None
}

/// Parses `key=value` and `key="quoted value"` pairs from a tracing `colab_usage` log line.
fn parse_kv_fields(line: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if i == key_start || i >= bytes.len() || bytes[i] != b'=' {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        let key = &line[key_start..i];
        i += 1; // skip '='
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' {
            i += 1;
            let val_start = i;
            let mut buf = String::new();
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    buf.push(bytes[i + 1] as char);
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    buf.push(bytes[i] as char);
                    i += 1;
                }
            }
            if val_start <= bytes.len() { buf } else { String::new() }
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            line[val_start..i].to_string()
        };
        map.insert(key.to_string(), val);
    }
    map
}

fn extract_quoted_after<'a>(line: &'a str, needle: &str) -> Option<&'a str> {
    let idx = line.find(needle)?;
    let rest = &line[idx + needle.len()..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

struct LegacyRuntime {
    started_at: DateTime<Utc>,
    pool: String,
    repo: String,
    jobs: u64,
    warm_reuses: u64,
    live_workers: u32,
}

#[derive(Clone)]
enum LegacyEvent {
    Launch { ts: DateTime<Utc>, pool: String, repo: String, worker: String },
    PoolTick { pool: String, live_workers: u32 },
    Drain { ts: DateTime<Utc>, endpoint: String },
}

/// Parses journal lines and computes a complete [`UsageReport`].
/// Pure function so every metric, filter, fallback, and capacity estimate is unit-tested.
pub fn build_report(
    lines: &[String],
    cfg: &Config,
    live_ccu: Result<Option<CcuInfo>, String>,
    query: &UsageQuery,
    bounds: WindowBounds,
) -> UsageReport {
    let reserve_ccu = cfg.colab.as_ref().map_or(50.0, |c| c.min_compute_units);
    let idle_drain_s = cfg.colab.as_ref().map_or(180, |c| c.idle_drain_s);

    // Pool -> (repo, default_shape) lookup from config, supplemented by log lines.
    let mut pool_repo: HashMap<String, String> = cfg.pools.iter().map(|p| (p.name.clone(), p.repo.clone())).collect();
    let pool_default_shape: HashMap<String, ColabShape> =
        cfg.pools.iter().map(|p| (p.name.clone(), p.colab_shape())).collect();

    let mut window_balance_start: Option<f64> = None;
    let mut window_balance_end: Option<f64> = None;

    let mut buckets: BTreeMap<(String, String), BucketAccum> = BTreeMap::new();
    let mut standalone: BTreeMap<(String, String), StandaloneUsage> = BTreeMap::new();
    let mut structured_endpoints: HashSet<String> = HashSet::new();
    let mut structured_workers_assigned: HashSet<String> = HashSet::new();
    let mut structured_runtimes: u64 = 0;

    let mut legacy_events: Vec<LegacyEvent> = Vec::new();

    for line in lines {
        let ts = parse_line_timestamp(line);
        if bounds.cutoff_utc.zip(ts).is_some_and(|(cut, t)| t < cut) {
            continue;
        }

        // Capture pool -> repo mapping and live worker counts from standard pool tick lines.
        if line.contains(" pool=") && line.contains(" repo=") && line.contains(" queued=") {
            let kv = parse_kv_fields(line);
            if let (Some(p), Some(r)) = (kv.get("pool"), kv.get("repo")) {
                pool_repo.entry(p.clone()).or_insert_with(|| r.clone());
                let live_workers = ["starting", "idle", "busy", "stopping"]
                    .iter()
                    .filter_map(|k| kv.get(*k).and_then(|v| v.parse::<u32>().ok()))
                    .sum();
                legacy_events.push(LegacyEvent::PoolTick { pool: p.clone(), live_workers });
            }
        }

        if line.contains("colab_usage") && line.contains("event=") {
            let kv = parse_kv_fields(line);
            let Some(event) = kv.get("event").map(String::as_str) else { continue };
            match event {
                "balance" => {
                    if let Some(bal) = kv.get("balance_ccu").and_then(|s| s.parse::<f64>().ok()) {
                        if window_balance_start.is_none() {
                            window_balance_start = Some(bal);
                        }
                        window_balance_end = Some(bal);
                    }
                }
                "runtime_assigned" => {
                    let pool = kv.get("pool").cloned().unwrap_or_default();
                    let repo = kv
                        .get("repo")
                        .filter(|r| !r.is_empty())
                        .cloned()
                        .or_else(|| pool_repo.get(&pool).cloned())
                        .unwrap_or_else(|| "unknown".into());
                    let shape = kv
                        .get("shape")
                        .and_then(|s| ColabShape::parse_str(s))
                        .or_else(|| kv.get("endpoint").and_then(|ep| ColabShape::infer_from_endpoint(ep)))
                        .or_else(|| pool_default_shape.get(&pool).copied())
                        .unwrap_or_default();
                    if repo_matches(&repo, query.repo_filter.as_deref()) {
                        let b = buckets.entry((repo, shape.as_str().to_string())).or_default();
                        b.runtimes_assigned += 1;
                    }
                }
                "worker_assigned" => {
                    let pool = kv.get("pool").cloned().unwrap_or_default();
                    let repo = kv
                        .get("repo")
                        .filter(|r| !r.is_empty())
                        .cloned()
                        .or_else(|| pool_repo.get(&pool).cloned())
                        .unwrap_or_else(|| "unknown".into());
                    let shape = kv
                        .get("shape")
                        .and_then(|s| ColabShape::parse_str(s))
                        .or_else(|| kv.get("endpoint").and_then(|ep| ColabShape::infer_from_endpoint(ep)))
                        .or_else(|| pool_default_shape.get(&pool).copied())
                        .unwrap_or_default();
                    if let Some(w) = kv.get("worker") {
                        structured_workers_assigned.insert(w.clone());
                    }
                    if repo_matches(&repo, query.repo_filter.as_deref()) {
                        let b = buckets.entry((repo, shape.as_str().to_string())).or_default();
                        if let (Some(w), Some(ep)) = (kv.get("worker"), kv.get("endpoint").filter(|e| !e.is_empty())) {
                            b.worker_endpoint.insert(w.clone(), ep.clone());
                        }
                        let inserted = kv.get("worker").is_none_or(|w| b.assigned_workers.insert(w.clone()));
                        if inserted && kv.get("reused").is_some_and(|v| v == "true") {
                            b.warm_reused_workers += 1;
                        }
                    }
                }
                "worker_finished" => {
                    let pool = kv.get("pool").cloned().unwrap_or_default();
                    let repo = kv
                        .get("repo")
                        .filter(|r| !r.is_empty())
                        .cloned()
                        .or_else(|| pool_repo.get(&pool).cloned())
                        .unwrap_or_else(|| "unknown".into());
                    let shape = kv
                        .get("shape")
                        .and_then(|s| ColabShape::parse_str(s))
                        .or_else(|| kv.get("endpoint").and_then(|ep| ColabShape::infer_from_endpoint(ep)))
                        .or_else(|| pool_default_shape.get(&pool).copied())
                        .unwrap_or_default();
                    if repo_matches(&repo, query.repo_filter.as_deref()) {
                        let b = buckets.entry((repo, shape.as_str().to_string())).or_default();
                        if let (Some(w), Some(ep)) = (kv.get("worker"), kv.get("endpoint").filter(|e| !e.is_empty())) {
                            b.worker_endpoint.insert(w.clone(), ep.clone());
                        }
                        if let (Some(w), Some(dur)) =
                            (kv.get("worker"), kv.get("duration_s").and_then(|s| s.parse::<u64>().ok()))
                        {
                            b.finished_worker_durations.insert(w.clone(), dur);
                        }
                    }
                }
                "job_started" => {
                    if kv.get("kind").map(String::as_str) != Some("colab") {
                        continue;
                    }
                    let pool = kv.get("pool").cloned().unwrap_or_default();
                    let repo = kv
                        .get("repo")
                        .filter(|r| !r.is_empty())
                        .cloned()
                        .or_else(|| pool_repo.get(&pool).cloned())
                        .unwrap_or_else(|| "unknown".into());
                    let shape = kv
                        .get("shape")
                        .and_then(|s| ColabShape::parse_str(s))
                        .or_else(|| pool_default_shape.get(&pool).copied())
                        .unwrap_or_default();
                    if repo_matches(&repo, query.repo_filter.as_deref()) {
                        let b = buckets.entry((repo, shape.as_str().to_string())).or_default();
                        let is_new = kv.get("worker").is_some_and(|w| b.started_job_workers.insert(w.clone()));
                        if is_new {
                            if let Some(wait) = kv.get("queue_wait_s").and_then(|s| s.parse::<i64>().ok()) {
                                if wait >= 0 {
                                    b.queue_waits.push(wait as u64);
                                }
                            }
                        }
                        if let (Some(run_id), Some(worker)) =
                            (kv.get("run_id").and_then(|s| s.parse::<u64>().ok()), kv.get("worker"))
                        {
                            if run_id > 0 {
                                b.run_workers.entry(run_id).or_default().insert(worker.clone());
                            }
                        }
                    }
                }
                "job_completed" => {
                    if kv.get("kind").map(String::as_str) != Some("colab") {
                        continue;
                    }
                    let pool = kv.get("pool").cloned().unwrap_or_default();
                    let repo = kv
                        .get("repo")
                        .filter(|r| !r.is_empty())
                        .cloned()
                        .or_else(|| pool_repo.get(&pool).cloned())
                        .unwrap_or_else(|| "unknown".into());
                    let shape = kv
                        .get("shape")
                        .and_then(|s| ColabShape::parse_str(s))
                        .or_else(|| pool_default_shape.get(&pool).copied())
                        .unwrap_or_default();
                    if repo_matches(&repo, query.repo_filter.as_deref()) {
                        let b = buckets.entry((repo, shape.as_str().to_string())).or_default();
                        if let Some(worker) = kv.get("worker") {
                            b.started_job_workers.insert(worker.clone());
                            b.completed_job_workers.insert(worker.clone());
                            if let Some(dur) = kv.get("duration_s").and_then(|s| s.parse::<u64>().ok()) {
                                if b.completed_job_durations_recorded.insert(worker.clone()) {
                                    b.job_durations.push(dur);
                                }
                            }
                            if let Some(run_id) = kv.get("run_id").and_then(|s| s.parse::<u64>().ok()) {
                                if run_id > 0 {
                                    b.run_workers.entry(run_id).or_default().insert(worker.clone());
                                }
                            }
                        }
                    }
                }
                // A job belongs to no repository.
                "job_released" if query.repo_filter.is_none() => {
                    let gpu = kv.get("gpu").cloned().unwrap_or_default();
                    let shape = kv.get("shape").and_then(|s| ColabShape::parse_str(s)).unwrap_or_default();
                    let total_s = kv.get("total_s").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                    // GPU rates are not published per shape, so an unmeasured one stays unknown.
                    let cost = kv
                        .get("calc_ccu")
                        .and_then(|s| s.parse::<f64>().ok())
                        .or_else(|| (gpu == "NONE").then(|| total_s as f64 / 3600.0 * shape.hourly_rate_ccu()));
                    let row = standalone.entry((gpu.clone(), shape.as_str().into())).or_insert(StandaloneUsage {
                        gpu,
                        shape: shape.as_str().into(),
                        jobs: 0,
                        total_runtime_s: 0,
                        total_ccu: 0.0,
                        unpriced_jobs: 0,
                    });
                    row.jobs += 1;
                    row.total_runtime_s += total_s;
                    row.total_ccu += cost.unwrap_or(0.0);
                    row.unpriced_jobs += u64::from(cost.is_none());
                }
                "runtime_released" => {
                    let ep = kv.get("endpoint").cloned().unwrap_or_default();
                    if !ep.is_empty() {
                        structured_endpoints.insert(ep.clone());
                    }
                    let pool = kv.get("pool").cloned().unwrap_or_default();
                    let repo = kv
                        .get("repo")
                        .filter(|r| !r.is_empty())
                        .cloned()
                        .or_else(|| pool_repo.get(&pool).cloned())
                        .unwrap_or_else(|| "unknown".into());
                    let shape = kv
                        .get("shape")
                        .and_then(|s| ColabShape::parse_str(s))
                        .or_else(|| ColabShape::infer_from_endpoint(&ep))
                        .or_else(|| pool_default_shape.get(&pool).copied())
                        .unwrap_or_default();
                    let total_s = kv.get("total_s").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                    let active_s = kv.get("active_s").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0).min(total_s);
                    let idle_s = kv
                        .get("idle_s")
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or_else(|| total_s.saturating_sub(active_s));
                    let workers =
                        kv.get("workers").or_else(|| kv.get("jobs")).and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                    let rate = kv
                        .get("rate_ccu_hr")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or_else(|| shape.hourly_rate_ccu());
                    let calc_ccu = kv
                        .get("calc_ccu")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or((total_s as f64 / 3600.0) * rate);
                    let active_ccu = kv
                        .get("active_ccu")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or((active_s as f64 / 3600.0) * rate);
                    let idle_ccu = kv
                        .get("idle_ccu")
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or((idle_s as f64 / 3600.0) * rate);

                    if repo_matches(&repo, query.repo_filter.as_deref()) {
                        structured_runtimes += 1;
                        let b = buckets.entry((repo, shape.as_str().to_string())).or_default();
                        b.runtimes_released += 1;
                        b.structured_runtimes += 1;
                        if !ep.is_empty() {
                            b.released_structured_endpoints.insert(ep);
                        }
                        b.released_workers_count += workers;
                        b.total_runtime_s = b.total_runtime_s.saturating_add(total_s);
                        b.active_runtime_s = b.active_runtime_s.saturating_add(active_s);
                        b.idle_runtime_s = b.idle_runtime_s.saturating_add(idle_s);
                        b.total_ccu += calc_ccu;
                        b.structured_total_ccu += calc_ccu;
                        b.active_ccu += active_ccu;
                        b.idle_ccu += idle_ccu;
                    }
                }
                _ => {}
            }
            continue;
        }

        // Legacy fallback parsing for pre-structured logs:
        //   done action=Launch { pool: "olcb", kind: Colab, name: WorkerName { ..., full: "rp-c-..." } }
        //   done action=DrainColabRuntime { endpoint: "m-hm-..." }
        if line.contains("done") && line.contains("action=Launch") && line.contains("kind: Colab") {
            if let (Some(t), Some(pool), Some(worker)) =
                (ts, extract_quoted_after(line, "pool: \""), extract_quoted_after(line, "full: \""))
            {
                let repo = pool_repo.get(pool).cloned().unwrap_or_else(|| "unknown".into());
                legacy_events.push(LegacyEvent::Launch {
                    ts: t,
                    pool: pool.to_string(),
                    repo,
                    worker: worker.to_string(),
                });
            }
        } else if line.contains("done") && line.contains("action=DrainColabRuntime") {
            if let (Some(t), Some(ep)) = (ts, extract_quoted_after(line, "endpoint: \"")) {
                legacy_events.push(LegacyEvent::Drain { ts: t, endpoint: ep.to_string() });
            }
        }
    }

    // Reconstruct legacy runtime lifespans chronologically for endpoints that have no
    // structured `runtime_released` event, using `INFO pool` worker counts to track idle vs
    // warm-reused slots without ever pairing across unrelated bursts.
    let max_runtimes = cfg.colab.as_ref().map_or(4, |c| c.max_runtimes) as usize;
    let max_rt_s = cfg.colab.as_ref().map_or(28_800, |c| c.max_runtime_s) as i64;
    let mut active_legacy: Vec<LegacyRuntime> = Vec::new();
    let mut legacy_estimated_runtimes: u64 = 0;

    for ev in legacy_events {
        match ev {
            LegacyEvent::Launch { ts, pool, repo, worker } => {
                if structured_workers_assigned.contains(&worker) {
                    continue;
                }
                // Drop expired stale legacy placeholders if an earlier runtime vanished without a drain log.
                active_legacy.retain(|rt| (ts - rt.started_at).num_seconds() <= max_rt_s);
                if let Some(rt) = active_legacy.iter_mut().find(|rt| rt.pool == pool && rt.live_workers == 0) {
                    rt.jobs += 1;
                    rt.warm_reuses += 1;
                    rt.live_workers = 1;
                } else if active_legacy.len() < max_runtimes {
                    active_legacy.push(LegacyRuntime {
                        started_at: ts,
                        pool,
                        repo,
                        jobs: 1,
                        warm_reuses: 0,
                        live_workers: 1,
                    });
                } else if let Some(rt) = active_legacy.iter_mut().rev().find(|rt| rt.pool == pool) {
                    rt.jobs += 1;
                    rt.warm_reuses += 1;
                    rt.live_workers = rt.live_workers.saturating_add(1);
                }
            }
            LegacyEvent::PoolTick { pool, live_workers } => {
                let mut remaining = live_workers;
                // Keep the newest runtimes busy and mark older ones idle as workers finish.
                for rt in active_legacy.iter_mut().rev().filter(|rt| rt.pool == pool) {
                    if remaining > 0 {
                        rt.live_workers = 1;
                        remaining -= 1;
                    } else {
                        rt.live_workers = 0;
                    }
                }
            }
            LegacyEvent::Drain { ts, endpoint } => {
                if structured_endpoints.contains(&endpoint) {
                    continue;
                }
                // Prefer the oldest idle runtime within max_runtime_s, else the oldest valid runtime.
                let valid_span = |rt: &LegacyRuntime| {
                    let dt = (ts - rt.started_at).num_seconds();
                    dt >= 0 && dt <= max_rt_s
                };
                let idx = active_legacy
                    .iter()
                    .position(|rt| rt.live_workers == 0 && valid_span(rt))
                    .or_else(|| active_legacy.iter().position(valid_span));
                let Some(i) = idx else { continue };
                let rt = active_legacy.remove(i);
                let shape = ColabShape::infer_from_endpoint(&endpoint)
                    .or_else(|| pool_default_shape.get(&rt.pool).copied())
                    .unwrap_or_default();
                let total_s = (ts - rt.started_at).num_seconds().max(0) as u64;
                let idle_s = idle_drain_s.min(total_s);
                let active_s = total_s.saturating_sub(idle_s);
                let rate = shape.hourly_rate_ccu();
                let total_ccu = (total_s as f64 / 3600.0) * rate;
                let active_ccu = (active_s as f64 / 3600.0) * rate;
                let idle_ccu = (idle_s as f64 / 3600.0) * rate;

                if repo_matches(&rt.repo, query.repo_filter.as_deref()) {
                    legacy_estimated_runtimes += 1;
                    let b = buckets.entry((rt.repo, shape.as_str().to_string())).or_default();
                    b.runtimes_assigned += 1;
                    b.runtimes_released += 1;
                    b.legacy_estimated_runtimes += 1;
                    b.legacy_workers_provisioned += rt.jobs;
                    b.warm_reused_workers += rt.warm_reuses;
                    b.total_runtime_s = b.total_runtime_s.saturating_add(total_s);
                    b.active_runtime_s = b.active_runtime_s.saturating_add(active_s);
                    b.idle_runtime_s = b.idle_runtime_s.saturating_add(idle_s);
                    b.total_ccu += total_ccu;
                    b.active_ccu += active_ccu;
                    b.idle_ccu += idle_ccu;
                }
            }
        }
    }

    // Build Google-reported section.
    let (live_fetched, live_error, live_info) = match live_ccu {
        Ok(Some(info)) => (true, None, Some(info)),
        Ok(None) => (false, None, None),
        Err(err) => (false, Some(err), None),
    };
    let current_balance = live_info.as_ref().map(|c| round4(c.current_balance));
    let consumption_rate = live_info.as_ref().map(|c| round4(c.consumption_rate_hourly));
    let active_assignments = live_info.as_ref().map(|c| c.assignments_count);
    let effective_balance = current_balance.or(window_balance_end);
    let usable_balance = effective_balance.map(|b| round4((b - reserve_ccu).max(0.0)));
    let end_balance = current_balance.or(window_balance_end);
    let window_delta = match (window_balance_start, end_balance) {
        (Some(start), Some(end)) => Some(round4(start - end)),
        _ => None,
    };

    let google_reported = GoogleReportedUsage {
        live_fetched,
        live_error,
        current_balance_ccu: current_balance,
        consumption_rate_hourly: consumption_rate,
        active_assignments,
        reserve_ccu: round4(reserve_ccu),
        usable_balance_ccu: usable_balance,
        window_balance_start_ccu: window_balance_start.map(round4),
        window_balance_end_ccu: end_balance.map(round4),
        window_balance_delta_ccu: window_delta,
        note: "Google-reported balance is account-wide (rounded to 0.01 CCU and may lag); calculated usage below is derived strictly from RunnerPool runtime durations x published shape rates.".to_string(),
    };

    // Aggregate totals & per-repo-shape rows.
    let mut tot_assigned = 0u64;
    let mut tot_released = 0u64;
    let mut tot_workers = 0u64;
    let mut tot_reused = 0u64;
    let mut tot_jobs_started = 0u64;
    let mut tot_jobs_completed = 0u64;
    let mut tot_matched_completed_jobs = 0u64;
    let mut tot_rt_s = 0u64;
    let mut tot_act_s = 0u64;
    let mut tot_idl_s = 0u64;
    let mut tot_ccu = 0.0f64;
    let mut tot_structured_ccu = 0.0f64;
    let mut tot_act_ccu = 0.0f64;
    let mut tot_idl_ccu = 0.0f64;
    let mut tot_dur = StatsAccum::default();
    let mut tot_wait = StatsAccum::default();

    let mut by_repo_shape = Vec::new();
    let mut remaining_capacity = Vec::new();

    for ((repo, shape_str), mut b) in buckets {
        b.finalize_jobs();
        let shape = ColabShape::parse_str(&shape_str).unwrap_or_default();
        let workers_provisioned = b.workers_provisioned();
        let jobs_started = b.started_job_workers.len() as u64;
        let jobs_completed = b.completed_job_workers.len() as u64;
        let matched_completed_jobs = b.matched_completed_jobs();
        let idle_pct = if b.total_runtime_s > 0 {
            round2((b.idle_runtime_s as f64 / b.total_runtime_s as f64) * 100.0)
        } else {
            0.0
        };
        let avg_ccu_per_worker =
            if workers_provisioned > 0 { Some(round6(b.total_ccu / workers_provisioned as f64)) } else { None };
        let avg_ccu_per_job = if matched_completed_jobs > 0 {
            Some(round6(b.structured_total_ccu / matched_completed_jobs as f64))
        } else {
            None
        };

        tot_assigned += b.runtimes_assigned;
        tot_released += b.runtimes_released;
        tot_workers += workers_provisioned;
        tot_reused += b.warm_reused_workers;
        tot_jobs_started += jobs_started;
        tot_jobs_completed += jobs_completed;
        tot_matched_completed_jobs += matched_completed_jobs;
        tot_rt_s = tot_rt_s.saturating_add(b.total_runtime_s);
        tot_act_s = tot_act_s.saturating_add(b.active_runtime_s);
        tot_idl_s = tot_idl_s.saturating_add(b.idle_runtime_s);
        tot_ccu += b.total_ccu;
        tot_structured_ccu += b.structured_total_ccu;
        tot_act_ccu += b.active_ccu;
        tot_idl_ccu += b.idle_ccu;
        if b.job_durations.count > 0 {
            if tot_dur.count == 0 {
                tot_dur.min = b.job_durations.min;
                tot_dur.max = b.job_durations.max;
            } else {
                tot_dur.min = tot_dur.min.min(b.job_durations.min);
                tot_dur.max = tot_dur.max.max(b.job_durations.max);
            }
            tot_dur.count += b.job_durations.count;
            tot_dur.sum = tot_dur.sum.saturating_add(b.job_durations.sum);
        }
        if b.queue_waits.count > 0 {
            if tot_wait.count == 0 {
                tot_wait.min = b.queue_waits.min;
                tot_wait.max = b.queue_waits.max;
            } else {
                tot_wait.min = tot_wait.min.min(b.queue_waits.min);
                tot_wait.max = tot_wait.max.max(b.queue_waits.max);
            }
            tot_wait.count += b.queue_waits.count;
            tot_wait.sum = tot_wait.sum.saturating_add(b.queue_waits.sum);
        }

        if let (Some(usable), Some(avg_job)) = (usable_balance, avg_ccu_per_job) {
            if avg_job > 0.0 {
                let (jpw, jpw_src) = if let Some(ov) = query.jobs_per_workflow_override {
                    (ov.max(1.0), "override".to_string())
                } else if !b.run_workers.is_empty() {
                    let sum_w: usize = b.run_workers.values().map(HashSet::len).sum();
                    let avg_w = (sum_w as f64 / b.run_workers.len() as f64).max(1.0);
                    (round2(avg_w), "observed".to_string())
                } else {
                    (1.0, "default_1".to_string())
                };
                let avg_wf = round6(avg_job * jpw);
                let rem_jobs = (usable / avg_job).floor().max(0.0) as u64;
                let rem_wfs = (usable / avg_wf).floor().max(0.0) as u64;
                remaining_capacity.push(WorkflowCapacityEstimate {
                    repo: repo.clone(),
                    shape: shape_str.clone(),
                    usable_balance_ccu: usable,
                    reserve_preserved_ccu: round4(reserve_ccu),
                    sample_completed_jobs: matched_completed_jobs,
                    sample_structured_ccu: round6(b.structured_total_ccu),
                    avg_ccu_per_job: avg_job,
                    jobs_per_workflow: jpw,
                    jobs_per_workflow_source: jpw_src,
                    avg_ccu_per_workflow: avg_wf,
                    estimated_remaining_jobs: rem_jobs,
                    estimated_remaining_workflows: rem_wfs,
                });
            }
        }

        by_repo_shape.push(RepoShapeUsage {
            repo,
            shape: shape_str,
            hourly_rate_ccu: shape.hourly_rate_ccu(),
            runtimes_assigned: b.runtimes_assigned,
            runtimes_released: b.runtimes_released,
            structured_runtimes: b.structured_runtimes,
            legacy_estimated_runtimes: b.legacy_estimated_runtimes,
            workers_provisioned,
            warm_reused_workers: b.warm_reused_workers,
            jobs_started,
            jobs_completed,
            matched_completed_jobs,
            total_runtime_s: b.total_runtime_s,
            active_runtime_s: b.active_runtime_s,
            idle_runtime_s: b.idle_runtime_s,
            idle_pct,
            total_ccu: round6(b.total_ccu),
            structured_total_ccu: round6(b.structured_total_ccu),
            active_ccu: round6(b.active_ccu),
            idle_ccu: round6(b.idle_ccu),
            avg_ccu_per_worker,
            avg_ccu_per_job,
            job_duration_s: b.job_durations.finish(),
            queue_wait_s: b.queue_waits.finish(),
        });
    }

    let tot_idle_pct = if tot_rt_s > 0 { round2((tot_idl_s as f64 / tot_rt_s as f64) * 100.0) } else { 0.0 };
    let tot_avg_worker = if tot_workers > 0 { Some(round6(tot_ccu / tot_workers as f64)) } else { None };
    let tot_avg_job = if tot_matched_completed_jobs > 0 {
        Some(round6(tot_structured_ccu / tot_matched_completed_jobs as f64))
    } else {
        None
    };

    let standalone_ccu: f64 = standalone.values().map(|r| r.total_ccu).sum();
    let standalone_jobs =
        standalone.into_values().map(|r| StandaloneUsage { total_ccu: round6(r.total_ccu), ..r }).collect();

    UsageReport {
        window: WindowInfo {
            label: bounds.label,
            since: bounds.since,
            unit: query.unit.clone(),
            repo_filter: query.repo_filter.clone(),
            generated_at: bounds.generated_at.to_rfc3339(),
        },
        google_reported,
        calculated: CalculatedUsage {
            structured_runtimes,
            legacy_estimated_runtimes,
            runtimes_assigned: tot_assigned,
            runtimes_released: tot_released,
            workers_provisioned: tot_workers,
            warm_reused_workers: tot_reused,
            jobs_started: tot_jobs_started,
            jobs_completed: tot_jobs_completed,
            matched_completed_jobs: tot_matched_completed_jobs,
            total_runtime_s: tot_rt_s,
            active_runtime_s: tot_act_s,
            idle_runtime_s: tot_idl_s,
            idle_pct: tot_idle_pct,
            total_ccu: round6(tot_ccu),
            structured_total_ccu: round6(tot_structured_ccu),
            active_ccu: round6(tot_act_ccu),
            idle_ccu: round6(tot_idl_ccu),
            avg_ccu_per_worker: tot_avg_worker,
            avg_ccu_per_job: tot_avg_job,
            job_duration_s: tot_dur.finish(),
            queue_wait_s: tot_wait.finish(),
            by_repo_shape,
            remaining_capacity,
            standalone_jobs,
            combined_ccu: round6(tot_ccu + standalone_ccu),
        },
    }
}

fn fmt_dur(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Formats a human-readable report clearly distinguishing Google's reported balance from
/// RunnerPool's calculated runtime consumption.
pub fn format_text(r: &UsageReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "RunnerPool Colab Usage Report (window: {}, unit: {}{})",
        r.window.label,
        r.window.unit,
        r.window.repo_filter.as_deref().map_or(String::new(), |f| format!(", repo: {f}"))
    );
    if let Some(since) = &r.window.since {
        let _ = writeln!(out, "Since: {since}");
    }

    let _ = writeln!(out, "\nGoogle-Reported Account Balance (Colab API /tun/m/ccu-info):");
    let g = &r.google_reported;
    if let Some(bal) = g.current_balance_ccu {
        let _ = writeln!(
            out,
            "  Current balance:     {bal:.2} CCU (reserve: {:.2} CCU, usable: {:.2} CCU)",
            g.reserve_ccu,
            g.usable_balance_ccu.unwrap_or(0.0)
        );
        let _ = writeln!(
            out,
            "  Live burn rate:      {:.2} CCU/hr  (active assignments: {})",
            g.consumption_rate_hourly.unwrap_or(0.0),
            g.active_assignments.unwrap_or(0)
        );
    } else if let Some(err) = &g.live_error {
        let _ = writeln!(out, "  Live balance:        unavailable ({err})");
        let _ = writeln!(out, "  Configured reserve:  {:.2} CCU", g.reserve_ccu);
    } else {
        let _ = writeln!(out, "  Live balance:        skipped (--no-live or Colab not configured)");
        let _ = writeln!(out, "  Configured reserve:  {:.2} CCU", g.reserve_ccu);
    }
    if let (Some(s), Some(e), Some(d)) =
        (g.window_balance_start_ccu, g.window_balance_end_ccu, g.window_balance_delta_ccu)
    {
        let _ = writeln!(
            out,
            "  Reported delta:      {d:.2} CCU ({s:.2} -> {e:.2}; account-wide, includes non-RunnerPool sessions)"
        );
    }

    let c = &r.calculated;
    let _ = writeln!(out, "\nCalculated RunnerPool Consumption (runtime duration x shape hourly rate):");
    let _ = writeln!(
        out,
        "  Total calculated:    {:.4} CCU  (active: {:.4} CCU, idle: {:.4} CCU [{:.1}%])",
        c.total_ccu, c.active_ccu, c.idle_ccu, c.idle_pct
    );
    let _ = writeln!(
        out,
        "  Runtime duration:    {}  (active: {}, idle: {})",
        fmt_dur(c.total_runtime_s),
        fmt_dur(c.active_runtime_s),
        fmt_dur(c.idle_runtime_s)
    );
    let _ = writeln!(
        out,
        "  Runtimes:            {} released ({} structured, {} legacy-estimated)",
        c.runtimes_released, c.structured_runtimes, c.legacy_estimated_runtimes
    );
    let _ = writeln!(
        out,
        "  Workers / jobs:      {} provisioned ({} warm-reused), {} jobs started, {} jobs completed ({} matched)",
        c.workers_provisioned, c.warm_reused_workers, c.jobs_started, c.jobs_completed, c.matched_completed_jobs
    );
    if let Some(avg) = c.avg_ccu_per_job {
        let _ = writeln!(
            out,
            "  Avg cost / job:      {avg:.4} CCU  (n={} completed jobs across {} released structured runtimes)",
            c.matched_completed_jobs, c.structured_runtimes
        );
    } else {
        let _ = writeln!(
            out,
            "  Avg cost / job:      insufficient data (0 completed jobs on released structured runtimes)"
        );
    }
    if let Some(avg) = c.avg_ccu_per_worker {
        let _ = writeln!(out, "  Avg cost / worker:   {avg:.4} CCU (provisioned workers)");
    }
    if let Some(dur) = &c.job_duration_s {
        let _ = writeln!(
            out,
            "  Execution duration:  avg {}  (min {}, max {}, n={})",
            fmt_dur(dur.avg_s.round() as u64),
            fmt_dur(dur.min_s),
            fmt_dur(dur.max_s),
            dur.count
        );
    }
    if let Some(wait) = &c.queue_wait_s {
        let _ = writeln!(
            out,
            "  Queue wait time:     avg {}  (min {}, max {}, n={})",
            fmt_dur(wait.avg_s.round() as u64),
            fmt_dur(wait.min_s),
            fmt_dur(wait.max_s),
            wait.count
        );
    }

    if !c.standalone_jobs.is_empty() {
        let _ = writeln!(out, "\nStandalone Jobs (calculated, not included above):");
        for j in &c.standalone_jobs {
            let missing = match j.unpriced_jobs {
                0 => String::new(),
                n => format!("  ({n} with unknown rate, cost not counted)"),
            };
            let accelerator = if j.gpu == "NONE" { "CPU" } else { &j.gpu };
            let _ = writeln!(
                out,
                "  {accelerator:<8} {:<8} {:>3} jobs  {:>11}  {:>9.4} CCU{missing}",
                j.shape,
                j.jobs,
                fmt_dur(j.total_runtime_s),
                j.total_ccu
            );
        }
        let _ = writeln!(out, "  GitHub Actions + standalone: {:.4} CCU", c.combined_ccu);
    }

    if !c.by_repo_shape.is_empty() {
        let _ = writeln!(out, "\nBy Repository & Runtime Shape (calculated):");
        let _ = writeln!(
            out,
            "  {:<24} {:<8} {:>5} {:>5} {:>5} {:>5} {:>9} {:>9} {:>9} {:>9} {:>7}",
            "REPOSITORY", "SHAPE", "WRKS", "STRT", "DONE", "MATCH", "CALC CCU", "ACTIVE", "IDLE", "CCU/JOB", "IDLE%"
        );
        for row in &c.by_repo_shape {
            let cpj = row.avg_ccu_per_job.map_or("-".into(), |v| format!("{v:.4}"));
            let _ = writeln!(
                out,
                "  {:<24} {:<8} {:>5} {:>5} {:>5} {:>5} {:>9.4} {:>9.4} {:>9.4} {:>9} {:>6.1}%",
                row.repo,
                row.shape,
                row.workers_provisioned,
                row.jobs_started,
                row.jobs_completed,
                row.matched_completed_jobs,
                row.total_ccu,
                row.active_ccu,
                row.idle_ccu,
                cpj,
                row.idle_pct
            );
        }
    }

    if !c.remaining_capacity.is_empty() {
        let _ = writeln!(out, "\nEstimated Remaining Capacity (above {:.2} CCU reserve):", g.reserve_ccu);
        for est in &c.remaining_capacity {
            let _ = writeln!(
                out,
                "  {} ({}): ~{} jobs / ~{} workflows  (at {:.4} CCU/job [n={} completed jobs], {:.1} jobs/workflow [{}], usable {:.2} CCU)",
                est.repo,
                est.shape,
                est.estimated_remaining_jobs,
                est.estimated_remaining_workflows,
                est.avg_ccu_per_job,
                est.sample_completed_jobs,
                est.jobs_per_workflow,
                est.jobs_per_workflow_source,
                est.usable_balance_ccu
            );
        }
    } else if g.usable_balance_ccu.is_some() || c.runtimes_released > 0 || c.workers_provisioned > 0 {
        let _ = writeln!(out, "\nEstimated Remaining Capacity (above {:.2} CCU reserve):", g.reserve_ccu);
        let _ = writeln!(out, "  Insufficient data (no completed jobs on released structured runtimes yet).");
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> Config {
        Config::parse(
            r#"
instance = "p70dream"
repo = "Deep-Sixed/Dreaming"

[budget]
cpus = 3
memory_mib = 5120

[colab]
min_compute_units = 50.0
max_runtimes = 2
idle_drain_s = 120

[[pool]]
name = "cb"
repo = "Deep-Sixed/Dreaming"
kind = "colab"
label = "runnerpool-dreaming"
max = 2
shape = "standard"
workers_per_runtime = 1

[[pool]]
name = "olcb"
repo = "Deep-Sixed/OmniLink"
kind = "colab"
label = "omnilink-ci-cpu"
max = 2
shape = "highmem"
workers_per_runtime = 1
"#,
        )
        .unwrap()
    }

    fn base_query(repo_filter: Option<&str>) -> UsageQuery {
        UsageQuery {
            window: UsageWindow::Today,
            unit: "runnerpoold-dreaming.service".into(),
            repo_filter: repo_filter.map(str::to_string),
            jobs_per_workflow_override: None,
            include_live: true,
            journal_file: None,
        }
    }

    fn bounds(label: &str, since: Option<&str>) -> WindowBounds {
        WindowBounds {
            label: label.to_string(),
            since: since.map(str::to_string),
            cutoff_utc: None,
            generated_at: Utc::now(),
        }
    }

    #[test]
    fn default_unit_derives_from_config_stem() {
        assert_eq!(default_unit_for_config(Path::new("/etc/runnerpool/runnerpoold.toml")), "runnerpoold.service");
        assert_eq!(default_unit_for_config(Path::new("/etc/runnerpool/dreaming.toml")), "runnerpoold-dreaming.service");
    }

    #[test]
    fn aggregates_structured_events_by_repo_shape_and_capacity() {
        let cfg = test_cfg();
        let lines: Vec<String> = vec![
            r#"2026-12-25T04:05:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:05:00Z INFO colab_usage event="balance" balance_ccu="389.4700" rate_ccu_hr="0.0000" active_assignments=0 owned_runtimes=0 foreign_assignments=0"#.into(),
            r#"2026-12-25T04:06:09.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:06:09Z INFO colab_usage event="runtime_assigned" endpoint=m-hm-abc pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" rate_ccu_hr="0.2600""#.into(),
            r#"2026-12-25T04:06:09.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:06:09Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-aaaa1111 endpoint=m-hm-abc pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=false"#.into(),
            r#"2026-12-25T04:06:30.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:06:30Z INFO colab_usage event="job_started" worker=rp-c-p70dream-olcb-aaaa1111 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=1001 queue_wait_s=31"#.into(),
            r#"2026-12-25T04:15:59.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:15:59Z INFO colab_usage event="job_completed" worker=rp-c-p70dream-olcb-aaaa1111 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=1001 duration_s=590"#.into(),
            r#"2026-12-25T04:15:59.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:15:59Z INFO colab_usage event="worker_finished" worker=rp-c-p70dream-olcb-aaaa1111 endpoint=m-hm-abc pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" duration_s=590"#.into(),
            r#"2026-12-25T04:16:21.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:16:21Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-bbbb2222 endpoint=m-hm-abc pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=true"#.into(),
            r#"2026-12-25T04:16:31.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:16:31Z INFO colab_usage event="job_started" worker=rp-c-p70dream-olcb-bbbb2222 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=1001 queue_wait_s=620"#.into(),
            r#"2026-12-25T04:25:22.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:25:22Z INFO colab_usage event="worker_finished" worker=rp-c-p70dream-olcb-bbbb2222 endpoint=m-hm-abc pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" duration_s=541"#.into(),
            r#"2026-12-25T04:27:36.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:27:36Z INFO colab_usage event="runtime_released" endpoint=m-hm-abc pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" rate_ccu_hr="0.2600" total_s=1287 active_s=1131 idle_s=156 workers=2 calc_ccu="0.092950" active_ccu="0.081683" idle_ccu="0.011267" reason="drained""#.into(),
            // Separate Dreaming standard runtime with 1 completed job
            r#"2026-12-25T04:30:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:30:00Z INFO colab_usage event="runtime_assigned" endpoint=m-s-xyz pool=cb repo=Deep-Sixed/Dreaming shape="standard" rate_ccu_hr="0.0800""#.into(),
            r#"2026-12-25T04:30:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:30:00Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-cb-cccc3333 endpoint=m-s-xyz pool=cb repo=Deep-Sixed/Dreaming shape="standard" reused=false"#.into(),
            r#"2026-12-25T04:30:05.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:30:05Z INFO colab_usage event="job_started" worker=rp-c-p70dream-cb-cccc3333 pool=cb repo=Deep-Sixed/Dreaming kind="colab" shape="standard" run_id=2002 queue_wait_s=5"#.into(),
            r#"2026-12-25T04:31:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:31:00Z INFO colab_usage event="job_completed" worker=rp-c-p70dream-cb-cccc3333 pool=cb repo=Deep-Sixed/Dreaming kind="colab" shape="standard" run_id=2002 duration_s=55"#.into(),
            r#"2026-12-25T04:33:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:33:00Z INFO colab_usage event="runtime_released" endpoint=m-s-xyz pool=cb repo=Deep-Sixed/Dreaming shape="standard" rate_ccu_hr="0.0800" total_s=180 active_s=60 idle_s=120 workers=1 calc_ccu="0.004000" active_ccu="0.001333" idle_ccu="0.002667" reason="drained""#.into(),
            r#"2026-12-25T04:33:05.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:33:05Z INFO colab_usage event="balance" balance_ccu="389.3400" rate_ccu_hr="0.0000" active_assignments=0 owned_runtimes=0 foreign_assignments=0"#.into(),
        ];

        let live = Ok(Some(CcuInfo { current_balance: 389.34, consumption_rate_hourly: 0.0, assignments_count: 0 }));
        let report = build_report(&lines, &cfg, live, &base_query(None), bounds("today", Some("2026-12-25 00:00:00")));

        // Google-reported balance is distinct from calculated spend.
        assert_eq!(report.google_reported.current_balance_ccu, Some(389.34));
        assert_eq!(report.google_reported.reserve_ccu, 50.0);
        assert_eq!(report.google_reported.usable_balance_ccu, Some(339.34));
        assert_eq!(report.google_reported.window_balance_delta_ccu, Some(0.13));

        // Calculated totals across both repos.
        assert_eq!(report.calculated.structured_runtimes, 2);
        assert_eq!(report.calculated.legacy_estimated_runtimes, 0);
        assert_eq!(report.calculated.workers_provisioned, 3);
        assert_eq!(report.calculated.warm_reused_workers, 1);
        assert_eq!(report.calculated.jobs_started, 3);
        assert_eq!(report.calculated.jobs_completed, 3);
        assert_eq!(report.calculated.total_runtime_s, 1467);
        assert_eq!(report.calculated.active_runtime_s, 1191);
        assert_eq!(report.calculated.idle_runtime_s, 276);
        assert!((report.calculated.total_ccu - 0.09695).abs() < 1e-6);
        assert_eq!(report.calculated.by_repo_shape.len(), 2);

        // Execution duration & queue wait stats (deduplicated between job_completed and worker_finished).
        let dur = report.calculated.job_duration_s.as_ref().unwrap();
        assert_eq!(dur.count, 3);
        assert_eq!(dur.min_s, 55);
        assert_eq!(dur.max_s, 590);
        let wait = report.calculated.queue_wait_s.as_ref().unwrap();
        assert_eq!(wait.count, 3);
        assert_eq!(wait.min_s, 5);
        assert_eq!(wait.max_s, 620);

        // Remaining capacity preserves 50-credit reserve and infers 2 jobs/workflow for OmniLink run 1001.
        let ol_cap = report.calculated.remaining_capacity.iter().find(|c| c.repo == "Deep-Sixed/OmniLink").unwrap();
        assert_eq!(ol_cap.jobs_per_workflow, 2.0);
        assert_eq!(ol_cap.jobs_per_workflow_source, "observed");
        assert_eq!(ol_cap.reserve_preserved_ccu, 50.0);
        assert_eq!(ol_cap.usable_balance_ccu, 339.34);
        assert!(ol_cap.estimated_remaining_workflows > 3000);

        // Short-name `--repo OmniLink` filters to only OmniLink.
        let filtered = build_report(
            &lines,
            &cfg,
            Ok(Some(CcuInfo { current_balance: 389.34, consumption_rate_hourly: 0.0, assignments_count: 0 })),
            &base_query(Some("OmniLink")),
            bounds("today", None),
        );
        assert_eq!(filtered.calculated.by_repo_shape.len(), 1);
        assert_eq!(filtered.calculated.by_repo_shape[0].repo, "Deep-Sixed/OmniLink");
        assert_eq!(filtered.calculated.jobs_completed, 2);

        // JSON and text render cleanly.
        let json = serde_json::to_string_pretty(&report).unwrap();
        assert!(json.contains("google_reported"));
        assert!(json.contains("remaining_capacity"));
        let txt = format_text(&report);
        assert!(txt.contains("Google-Reported Account Balance"));
        assert!(txt.contains("Calculated RunnerPool Consumption"));
    }

    #[test]
    fn standalone_jobs_are_reported_beside_the_pool_totals() {
        let lines: Vec<String> = [
            r#"2026-12-25T04:15:00+0000 h runnerpoold[1]: INFO colab_usage event="runtime_released" endpoint=m-s-1 pool=cb repo=Deep-Sixed/Dreaming shape="standard" total_s=3600 active_s=3600 idle_s=0 workers=1 calc_ccu="0.080000""#,
            r#"2026-12-25T05:15:00+0000 h runnerpoold-job[2]: colab_usage event="job_released" job=runnerpool-job-1 endpoint=gpu-t4-1 gpu="T4" shape="standard" total_s=1800 rate_ccu_hr="1.2400" calc_ccu="0.620000""#,
            r#"2026-12-25T06:15:00+0000 h runnerpoold-job[3]: colab_usage event="job_released" job=runnerpool-job-2 endpoint=gpu-t4-2 gpu="T4" shape="standard" total_s=60"#,
            r#"2026-12-25T07:15:00+0000 h runnerpoold-job[4]: colab_usage event="job_released" job=runnerpool-job-3 endpoint=m-hm-3 gpu="NONE" shape="highmem" total_s=3600"#,
        ]
        .map(String::from)
        .into();
        let report = |repo_filter: Option<&str>| {
            let query = UsageQuery {
                window: UsageWindow::All,
                unit: "u".into(),
                repo_filter: repo_filter.map(String::from),
                jobs_per_workflow_override: None,
                include_live: false,
                journal_file: None,
            };
            build_report(&lines, &test_cfg(), Ok(None), &query, resolve_window(&UsageWindow::All))
        };
        let all = report(None);
        let c = &all.calculated;
        assert_eq!((c.total_ccu, c.combined_ccu, c.runtimes_released), (0.08, 0.96, 1));
        let rows: Vec<_> = c.standalone_jobs.iter().map(|j| (&*j.gpu, j.jobs, j.total_ccu, j.unpriced_jobs)).collect();
        assert_eq!(rows, [("NONE", 1, 0.26, 0), ("T4", 2, 0.62, 1)]);
        assert!(format_text(&all).contains("(1 with unknown rate, cost not counted)"));

        let filtered = report(Some("Dreaming")).calculated;
        assert_eq!((filtered.standalone_jobs.len(), filtered.combined_ccu), (0, 0.08));
    }

    #[test]
    fn legacy_log_fallback_estimates_without_double_counting_structured() {
        let cfg = test_cfg();
        let lines: Vec<String> = vec![
            r#"2026-12-25T04:06:09.263504+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:06:09.263504Z  INFO done action=Launch { pool: "olcb", kind: Colab, name: WorkerName { kind: Colab, owner: Some(Owner { instance: "p70dream", pool: "olcb" }), full: "rp-c-p70dream-olcb-s4ft75st" } }"#.into(),
            r#"2026-12-25T04:19:51.613633+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:19:51.613633Z  INFO done action=DrainColabRuntime { endpoint: "m-hm-ass1a0-3l3hd9u305kgo" }"#.into(),
            // Second runtime has BOTH legacy and structured lines -> must count structured only once!
            r#"2026-12-25T04:30:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:30:00Z INFO colab_usage event="runtime_assigned" endpoint=m-s-new1 pool=cb repo=Deep-Sixed/Dreaming shape="standard" rate_ccu_hr="0.0800""#.into(),
            r#"2026-12-25T04:30:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:30:00Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-cb-zzzz9999 endpoint=m-s-new1 pool=cb repo=Deep-Sixed/Dreaming shape="standard" reused=false"#.into(),
            r#"2026-12-25T04:30:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:30:00Z INFO done action=Launch { pool: "cb", kind: Colab, name: WorkerName { kind: Colab, owner: Some(Owner { instance: "p70dream", pool: "cb" }), full: "rp-c-p70dream-cb-zzzz9999" } }"#.into(),
            r#"2026-12-25T04:35:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:35:00Z INFO colab_usage event="runtime_released" endpoint=m-s-new1 pool=cb repo=Deep-Sixed/Dreaming shape="standard" rate_ccu_hr="0.0800" total_s=300 active_s=180 idle_s=120 jobs=1 calc_ccu="0.006667" active_ccu="0.004000" idle_ccu="0.002667" reason="drained""#.into(),
            r#"2026-12-25T04:35:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:35:00Z INFO done action=DrainColabRuntime { endpoint: "m-s-new1" }"#.into(),
        ];

        let report = build_report(&lines, &cfg, Ok(None), &base_query(None), bounds("all", None));
        assert_eq!(report.calculated.structured_runtimes, 1);
        assert_eq!(report.calculated.legacy_estimated_runtimes, 1);
        assert_eq!(report.calculated.runtimes_released, 2);
        let ol = report.calculated.by_repo_shape.iter().find(|r| r.repo == "Deep-Sixed/OmniLink").unwrap();
        assert_eq!(ol.shape, "highmem");
        assert_eq!(ol.workers_provisioned, 1);
        assert_eq!(ol.jobs_started, 0);
        assert_eq!(ol.jobs_completed, 0);
        assert_eq!(ol.total_runtime_s, 822);
        assert_eq!(ol.idle_runtime_s, 120);
        assert_eq!(ol.active_runtime_s, 702);
        assert!((ol.total_ccu - 0.059367).abs() < 1e-5);
    }

    #[test]
    fn remaining_capacity_is_zero_at_or_below_reserve() {
        let cfg = test_cfg();
        let lines = vec![
            r#"2026-12-25T04:25:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:25:00Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-aaaa1111 endpoint=m-hm-1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=false"#.into(),
            r#"2026-12-25T04:25:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:25:00Z INFO colab_usage event="job_started" worker=rp-c-p70dream-olcb-aaaa1111 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=1 queue_wait_s=10"#.into(),
            r#"2026-12-25T04:33:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:33:00Z INFO colab_usage event="job_completed" worker=rp-c-p70dream-olcb-aaaa1111 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=1 duration_s=480"#.into(),
            r#"2026-12-25T04:35:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:35:00Z INFO colab_usage event="runtime_released" endpoint=m-hm-1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" rate_ccu_hr="0.2600" total_s=600 active_s=480 idle_s=120 workers=1 calc_ccu="0.043333" active_ccu="0.034667" idle_ccu="0.008667" reason="drained""#.into(),
        ];
        let live = Ok(Some(CcuInfo { current_balance: 48.0, consumption_rate_hourly: 0.0, assignments_count: 0 }));
        let report = build_report(&lines, &cfg, live, &base_query(None), bounds("today", None));
        assert_eq!(report.google_reported.usable_balance_ccu, Some(0.0));
        assert_eq!(report.calculated.remaining_capacity[0].sample_completed_jobs, 1);
        assert_eq!(report.calculated.remaining_capacity[0].estimated_remaining_jobs, 0);
        assert_eq!(report.calculated.remaining_capacity[0].estimated_remaining_workflows, 0);
    }

    #[test]
    fn unused_workers_preserve_compute_cost_without_counting_as_completed_jobs() {
        let cfg = test_cfg();
        let lines = vec![
            // Runtime 1: 2 workers provisioned — w1 runs & completes a job; w2 is retired unused;
            // w3 starts a job that is still in-progress (not yet completed).
            r#"2026-12-25T04:00:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:00:00Z INFO colab_usage event="runtime_assigned" endpoint=m-hm-u1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" rate_ccu_hr="0.2600""#.into(),
            r#"2026-12-25T04:00:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:00:00Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-w1111111 endpoint=m-hm-u1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=false"#.into(),
            r#"2026-12-25T04:00:15.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:00:15Z INFO colab_usage event="job_started" worker=rp-c-p70dream-olcb-w1111111 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=42 queue_wait_s=15"#.into(),
            r#"2026-12-25T04:08:15.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:08:15Z INFO colab_usage event="job_completed" worker=rp-c-p70dream-olcb-w1111111 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=42 duration_s=480"#.into(),
            r#"2026-12-25T04:08:20.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:08:20Z INFO colab_usage event="worker_finished" worker=rp-c-p70dream-olcb-w1111111 endpoint=m-hm-u1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" duration_s=500"#.into(),
            // Unused worker w2: assigned and finished idle without ever starting a job.
            r#"2026-12-25T04:08:30.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:08:30Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-w2222222 endpoint=m-hm-u1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=true"#.into(),
            r#"2026-12-25T04:13:30.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:13:30Z INFO colab_usage event="worker_finished" worker=rp-c-p70dream-olcb-w2222222 endpoint=m-hm-u1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" duration_s=300"#.into(),
            // Runtime 1 drained: compute cost covers BOTH w1 and unused w2 (total 0.065000 CCU).
            r#"2026-12-25T04:15:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:15:00Z INFO colab_usage event="runtime_released" endpoint=m-hm-u1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" rate_ccu_hr="0.2600" total_s=900 active_s=780 idle_s=120 workers=2 calc_ccu="0.065000" active_ccu="0.056333" idle_ccu="0.008667" reason="drained""#.into(),
            // Worker w3 started a job that is still running (not yet completed).
            r#"2026-12-25T04:20:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:20:00Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-w3333333 endpoint=m-hm-u2 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=false"#.into(),
            r#"2026-12-25T04:20:10.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:20:10Z INFO colab_usage event="job_started" worker=rp-c-p70dream-olcb-w3333333 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=43 queue_wait_s=10"#.into(),
            // Separate Dreaming runtime with ONLY an unused worker (0 jobs started / 0 completed).
            r#"2026-12-25T04:30:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:30:00Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-cb-unused01 endpoint=m-s-u3 pool=cb repo=Deep-Sixed/Dreaming shape="standard" reused=false"#.into(),
            r#"2026-12-25T04:35:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:35:00Z INFO colab_usage event="worker_finished" worker=rp-c-p70dream-cb-unused01 endpoint=m-s-u3 pool=cb repo=Deep-Sixed/Dreaming shape="standard" duration_s=300"#.into(),
            r#"2026-12-25T04:37:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T04:37:00Z INFO colab_usage event="runtime_released" endpoint=m-s-u3 pool=cb repo=Deep-Sixed/Dreaming shape="standard" rate_ccu_hr="0.0800" total_s=420 active_s=300 idle_s=120 workers=1 calc_ccu="0.009333" active_ccu="0.006667" idle_ccu="0.002667" reason="drained""#.into(),
        ];

        let live = Ok(Some(CcuInfo { current_balance: 350.0, consumption_rate_hourly: 0.0, assignments_count: 0 }));
        let report = build_report(&lines, &cfg, live, &base_query(None), bounds("today", None));

        // OmniLink: 3 provisioned, 2 started, 1 completed; full 0.065 CCU preserved; avg/job = 0.065.
        let ol = report.calculated.by_repo_shape.iter().find(|r| r.repo == "Deep-Sixed/OmniLink").unwrap();
        assert_eq!(ol.workers_provisioned, 3);
        assert_eq!(ol.warm_reused_workers, 1);
        assert_eq!(ol.jobs_started, 2);
        assert_eq!(ol.jobs_completed, 1);
        assert!((ol.total_ccu - 0.065).abs() < 1e-6);
        assert_eq!(ol.avg_ccu_per_job, Some(0.065));
        // Unused worker w2's 300s idle duration must NOT enter job_duration_s!
        let dur = ol.job_duration_s.as_ref().unwrap();
        assert_eq!(dur.count, 1);
        assert_eq!(dur.avg_s, 480.0);

        // Dreaming: 1 unused worker provisioned, 0 started, 0 completed; full 0.009333 CCU preserved;
        // avg_ccu_per_job is None and remaining_capacity excludes it.
        let dr = report.calculated.by_repo_shape.iter().find(|r| r.repo == "Deep-Sixed/Dreaming").unwrap();
        assert_eq!(dr.workers_provisioned, 1);
        assert_eq!(dr.jobs_started, 0);
        assert_eq!(dr.jobs_completed, 0);
        assert!((dr.total_ccu - 0.009333).abs() < 1e-6);
        assert_eq!(dr.avg_ccu_per_job, None);
        assert_eq!(dr.avg_ccu_per_worker, Some(0.009333));
        assert!(dr.job_duration_s.is_none());
        assert_eq!(report.calculated.remaining_capacity.len(), 1);
        assert_eq!(report.calculated.remaining_capacity[0].repo, "Deep-Sixed/OmniLink");
        assert_eq!(report.calculated.remaining_capacity[0].sample_completed_jobs, 1);
    }

    #[test]
    fn mixed_legacy_active_and_warm_reused_runtimes_match_cost_period() {
        let cfg = test_cfg();
        // Phase A: legacy runtime drained (1h = 0.26 CCU) + 2 structured jobs completed on
        // still-active warm runtimes (no structured runtime_released yet).
        let phase_a = vec![
            r#"2026-12-25T01:00:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T01:00:00Z INFO done action=Launch { pool: "olcb", kind: Colab, name: WorkerName { kind: Colab, owner: Some(Owner { instance: "p70dream", pool: "olcb" }), full: "rp-c-p70dream-olcb-leg11111" } }"#.into(),
            r#"2026-12-25T02:00:00.000000+0000 omnilink-ci runnerpoold[1]: 2026-12-25T02:00:00Z INFO done action=DrainColabRuntime { endpoint: "m-hm-legacy01" }"#.into(),
            // Active structured runtime r1: warm-reused for 2 completed jobs + 1 unused worker (not released yet).
            r#"2026-12-25T03:00:00.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:00:00Z INFO colab_usage event="runtime_assigned" endpoint=m-hm-act1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" rate_ccu_hr="0.2600""#.into(),
            r#"2026-12-25T03:00:00.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:00:00Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-act11111 endpoint=m-hm-act1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=false"#.into(),
            r#"2026-12-25T03:00:20.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:00:20Z INFO colab_usage event="job_started" worker=rp-c-p70dream-olcb-act11111 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=501 queue_wait_s=20"#.into(),
            r#"2026-12-25T03:08:20.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:08:20Z INFO colab_usage event="job_completed" worker=rp-c-p70dream-olcb-act11111 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=501 duration_s=480"#.into(),
            r#"2026-12-25T03:08:25.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:08:25Z INFO colab_usage event="worker_finished" worker=rp-c-p70dream-olcb-act11111 endpoint=m-hm-act1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" duration_s=505"#.into(),
            r#"2026-12-25T03:08:40.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:08:40Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-act22222 endpoint=m-hm-act1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=true"#.into(),
            r#"2026-12-25T03:08:50.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:08:50Z INFO colab_usage event="job_started" worker=rp-c-p70dream-olcb-act22222 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=501 queue_wait_s=530"#.into(),
            r#"2026-12-25T03:17:00.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:17:00Z INFO colab_usage event="job_completed" worker=rp-c-p70dream-olcb-act22222 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=501 duration_s=490"#.into(),
            r#"2026-12-25T03:17:05.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:17:05Z INFO colab_usage event="worker_finished" worker=rp-c-p70dream-olcb-act22222 endpoint=m-hm-act1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" duration_s=505"#.into(),
            r#"2026-12-25T03:17:20.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:17:20Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-unused99 endpoint=m-hm-act1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=true"#.into(),
            r#"2026-12-25T03:20:00.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:20:00Z INFO colab_usage event="worker_finished" worker=rp-c-p70dream-olcb-unused99 endpoint=m-hm-act1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" duration_s=160"#.into(),
        ];

        let live = Ok(Some(CcuInfo { current_balance: 350.0, consumption_rate_hourly: 0.26, assignments_count: 1 }));
        let rep_a = build_report(&phase_a, &cfg, live.clone(), &base_query(None), bounds("today", None));
        // Historical 0.26 CCU preserved, but MUST NOT be divided by the 2 active structured completions!
        assert!((rep_a.calculated.total_ccu - 0.26).abs() < 1e-6);
        assert_eq!(rep_a.calculated.structured_total_ccu, 0.0);
        assert_eq!(rep_a.calculated.jobs_completed, 2);
        assert_eq!(rep_a.calculated.matched_completed_jobs, 0);
        assert_eq!(rep_a.calculated.avg_ccu_per_job, None);
        assert!(rep_a.calculated.remaining_capacity.is_empty());
        let txt_a = format_text(&rep_a);
        assert!(txt_a.contains("insufficient data"));
        assert!(txt_a.contains("Insufficient data"));

        // Phase B: r1 releases (0.10 CCU, covering 2 warm-reused completed jobs + 1 unused worker),
        // while a 2nd structured runtime r2 completes 1 job and stays active (not yet released).
        let mut phase_b = phase_a;
        phase_b.extend([
            r#"2026-12-25T03:22:00.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:22:00Z INFO colab_usage event="runtime_released" endpoint=m-hm-act1 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" rate_ccu_hr="0.2600" total_s=1385 active_s=1265 idle_s=120 workers=3 calc_ccu="0.100000" active_ccu="0.091333" idle_ccu="0.008667" reason="drained""#.into(),
            r#"2026-12-25T03:25:00.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:25:00Z INFO colab_usage event="runtime_assigned" endpoint=m-hm-act2 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" rate_ccu_hr="0.2600""#.into(),
            r#"2026-12-25T03:25:00.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:25:00Z INFO colab_usage event="worker_assigned" worker=rp-c-p70dream-olcb-act33333 endpoint=m-hm-act2 pool=olcb repo=Deep-Sixed/OmniLink shape="highmem" reused=false"#.into(),
            r#"2026-12-25T03:25:15.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:25:15Z INFO colab_usage event="job_started" worker=rp-c-p70dream-olcb-act33333 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=501 queue_wait_s=15"#.into(),
            r#"2026-12-25T03:33:15.000000+0000 omnilink-ci runnerpoold[2]: 2026-12-25T03:33:15Z INFO colab_usage event="job_completed" worker=rp-c-p70dream-olcb-act33333 pool=olcb repo=Deep-Sixed/OmniLink kind="colab" shape="highmem" run_id=501 duration_s=480"#.into(),
        ]);

        let rep_b = build_report(&phase_b, &cfg, live, &base_query(None), bounds("today", None));
        // Total historical CCU = 0.26 legacy + 0.10 structured = 0.36 preserved.
        assert!((rep_b.calculated.total_ccu - 0.36).abs() < 1e-6);
        assert!((rep_b.calculated.structured_total_ccu - 0.10).abs() < 1e-6);
        // All 3 structured completions counted, but only the 2 on released r1 enter avg/job.
        assert_eq!(rep_b.calculated.jobs_completed, 3);
        assert_eq!(rep_b.calculated.matched_completed_jobs, 2);
        // 0.10 / 2 = 0.05 (preserves unused99's compute cost inside r1, excludes legacy & active r2).
        assert_eq!(rep_b.calculated.avg_ccu_per_job, Some(0.05));
        assert_eq!(rep_b.calculated.remaining_capacity.len(), 1);
        assert_eq!(rep_b.calculated.remaining_capacity[0].sample_completed_jobs, 2);
        assert_eq!(rep_b.calculated.remaining_capacity[0].avg_ccu_per_job, 0.05);
        assert_eq!(rep_b.calculated.remaining_capacity[0].estimated_remaining_jobs, 6000);
        let txt_b = format_text(&rep_b);
        assert!(txt_b.contains("n=2 completed jobs"));
    }
}
