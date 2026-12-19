use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::{collections::HashMap, path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};
use tracing::{info, warn};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Container,
    Vm,
}

impl Kind {
    pub fn label<'a>(&self, cfg: &'a Config) -> &'a str {
        match self {
            Self::Container => &cfg.label,
            Self::Vm => &cfg.label_vm,
        }
    }
    pub fn prefix(&self) -> &'static str {
        match self {
            Self::Container => "rp-w-",
            Self::Vm => "rp-v-",
        }
    }
    pub fn owned(&self, name: &str) -> bool {
        name.starts_with(match self {
            Self::Container => "rp-w-rust-",
            Self::Vm => "rp-v-rust-",
        })
    }
    pub fn cap(&self, cfg: &Config) -> usize {
        match self {
            Self::Container => cfg.max,
            Self::Vm => cfg.vm_max,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub repo: String,
    pub label: String,
    pub max: usize,
    pub label_vm: String,
    pub vm_max: usize,
    pub vm_mem_mib: usize,
    pub vm_memory_reserve_mib: usize,
    pub poll_interval: Duration,
    pub online_timeout: Duration,
    pub idle_timeout: Duration,
    /// Zero disables the maximum job runtime guard.
    pub max_job_runtime: Duration,
    pub runnerpool_command: String,
    pub token_file: String,
    pub api_url: String,
}

impl Config {
    /// Read the existing KEY=value runnerpool.conf without evaluating it as shell.
    pub fn load(path: &Path, token_file: impl Into<String>) -> Result<Self> {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let mut values = HashMap::new();
        for (line_no, line) in raw.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                bail!("{}:{}: expected KEY=value", path.display(), line_no + 1);
            };
            let key = key.trim();
            let mut value = value.trim();
            if (value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\''))
            {
                value = &value[1..value.len() - 1];
            } else if let Some((before, _)) = value.split_once('#') {
                value = before.trim_end();
            }
            values.insert(key.to_owned(), value.to_owned());
        }
        let get = |key: &str, default: &str| {
            values
                .get(key)
                .cloned()
                .unwrap_or_else(|| default.to_owned())
        };
        let number = |key: &str, default: usize| -> Result<usize> {
            get(key, &default.to_string())
                .parse()
                .with_context(|| format!("{key} must be a non-negative integer"))
        };
        let repo = get("REPO", "");
        if repo.split('/').count() != 2 || repo.starts_with('/') || repo.ends_with('/') {
            bail!("REPO must be owner/repository");
        }
        let label = get("LABEL", "runnerpool-exp");
        let label_vm = get("LABEL_VM", "runnerpool-vm");
        if label.is_empty() || label_vm.is_empty() || label.eq_ignore_ascii_case(&label_vm) {
            bail!("LABEL and LABEL_VM must be non-empty and distinct");
        }
        let secs = |key: &str, default: u64| -> Result<Duration> {
            Ok(Duration::from_secs(
                get(key, &default.to_string())
                    .parse()
                    .with_context(|| format!("{key} must be an integer number of seconds"))?,
            ))
        };
        Ok(Self {
            repo,
            label,
            max: number("MAX", 4)?,
            label_vm,
            vm_max: number("VM_MAX", 2)?,
            vm_mem_mib: number("VM_MEM", 4096)?,
            vm_memory_reserve_mib: number("VM_MEMORY_RESERVE_MIB", 4096)?,
            poll_interval: secs("CONTROLLER_POLL_INTERVAL_S", 10)?,
            online_timeout: secs("CONTROLLER_ONLINE_TIMEOUT_S", 180)?,
            idle_timeout: secs("CONTROLLER_IDLE_TIMEOUT_S", 300)?,
            max_job_runtime: secs("CONTROLLER_MAX_JOB_S", 0)?,
            runnerpool_command: get("RUNNERPOOL_COMMAND", "/usr/local/sbin/runnerpool").to_owned(),
            token_file: token_file.into(),
            api_url: get("GITHUB_API_URL", "https://api.github.com")
                .trim_end_matches('/')
                .to_owned(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Worker {
    pub name: String,
    pub active: bool,
    /// Age derived from systemd's monotonic state-change timestamp.
    pub age: Option<Duration>,
}

/// Parse systemd's `StateChangeTimestampMonotonic` value (microseconds since boot).
/// Empty, `n/a`, and zero are the documented absent/unset forms.
fn parse_systemd_monotonic_timestamp(value: &str) -> Result<Option<Duration>> {
    let value = value.trim();
    if value.is_empty() || value == "n/a" || value == "0" {
        return Ok(None);
    }
    let micros: u64 = value
        .parse()
        .with_context(|| format!("invalid systemd monotonic timestamp {value:?}"))?;
    Ok(Some(Duration::from_micros(micros)))
}

/// Read the same CLOCK_MONOTONIC clock used by systemd's monotonic timestamps.
fn monotonic_now() -> Result<Duration> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` points to writable storage for one `timespec` as required by clock_gettime.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return Err(std::io::Error::last_os_error()).context("read CLOCK_MONOTONIC");
    }
    let secs = u64::try_from(ts.tv_sec).context("CLOCK_MONOTONIC returned negative seconds")?;
    let nanos =
        u32::try_from(ts.tv_nsec).context("CLOCK_MONOTONIC returned invalid nanoseconds")?;
    Ok(Duration::new(secs, nanos))
}

#[derive(Clone, Debug, Deserialize)]
pub struct Runner {
    pub id: u64,
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub busy: bool,
    #[serde(default)]
    pub labels: Vec<RunnerLabel>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct RunnerLabel {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Job {
    pub status: String,
    pub runner_name: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub labels: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub runners: Vec<Runner>,
    pub jobs: Vec<Job>,
}

#[derive(Clone, Debug, Default)]
pub struct MemorySnapshot {
    pub linux_available_bytes: u64,
    /// Present on WSL. Admission uses the lower of Linux and Windows availability.
    pub windows_available_bytes: Option<u64>,
    /// VM memory already charged to RunnerPool cgroups.
    pub vm_cgroup_used_bytes: u64,
    pub vm_cgroup_count: usize,
}

impl MemorySnapshot {
    fn available_bytes(&self) -> u64 {
        self.windows_available_bytes
            .map_or(self.linux_available_bytes, |windows| {
                self.linux_available_bytes.min(windows)
            })
    }
}

#[derive(Clone, Debug)]
pub struct ReconcileReport {
    pub kind: Kind,
    pub queued: usize,
    pub active: usize,
    pub idle: usize,
    pub starting: usize,
    pub spawned: usize,
    pub deferred: Option<String>,
    pub stopped: Vec<String>,
    pub deregistered: Vec<String>,
}

#[async_trait::async_trait]
pub trait GitHubApi: Send + Sync {
    async fn snapshot(&self, kind: &Kind, label: &str) -> Result<Snapshot>;
    async fn delete_runner(&self, id: u64) -> Result<()>;
}

#[async_trait::async_trait]
pub trait WorkerRuntime: Send + Sync {
    async fn workers(&self, kind: &Kind) -> Result<Vec<Worker>>;
    async fn spawn(&self, kind: &Kind, count: usize) -> Result<()>;
    async fn stop(&self, kind: &Kind, name: &str) -> Result<()>;
    async fn memory_snapshot(&self) -> Result<MemorySnapshot>;
}

pub struct GitHub {
    client: Client,
    base: String,
    repo: String,
    token: String,
}
impl GitHub {
    pub fn new(cfg: &Config) -> Result<Self> {
        let token = std::fs::read_to_string(&cfg.token_file)
            .with_context(|| format!("read GitHub token from {}", cfg.token_file))?
            .trim()
            .to_owned();
        if token.is_empty() {
            bail!("GitHub token file is empty");
        }
        let client = Client::builder()
            .user_agent(concat!("runnerpool-controller/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(20))
            .build()?;
        Ok(Self {
            client,
            base: cfg.api_url.clone(),
            repo: cfg.repo.clone(),
            token,
        })
    }
    async fn get<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T> {
        let response = self
            .client
            .get(format!("{}{}", self.base, path))
            .bearer_auth(&self.token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await?;
        decode(response).await
    }
    async fn all_jobs(&self) -> Result<Vec<Job>> {
        let mut jobs = Vec::new();
        for status in ["queued", "in_progress"] {
            for page in 1..=100 {
                let path = format!(
                    "/repos/{}/actions/runs?status={status}&per_page=100&page={page}",
                    self.repo
                );
                let runs: RunsPage = self.get(&path).await?;
                if runs.workflow_runs.is_empty() {
                    break;
                }
                let short = runs.workflow_runs.len() < 100;
                for run in runs.workflow_runs {
                    for job_page in 1..=100 {
                        let path = format!(
                            "/repos/{}/actions/runs/{}/jobs?filter=latest&per_page=100&page={job_page}",
                            self.repo, run.id
                        );
                        let page: JobsPage = self.get(&path).await?;
                        let end = page.jobs.len() < 100;
                        jobs.extend(page.jobs);
                        if end {
                            break;
                        }
                        if job_page == 100 {
                            bail!("job pagination exceeded 100 pages");
                        }
                    }
                }
                if short {
                    break;
                }
                if page == 100 {
                    bail!("workflow pagination exceeded 100 pages");
                }
            }
        }
        Ok(jobs)
    }
}

#[derive(Deserialize)]
struct RunsPage {
    #[serde(default)]
    workflow_runs: Vec<Run>,
}
#[derive(Deserialize)]
struct Run {
    id: u64,
}
#[derive(Deserialize)]
struct JobsPage {
    #[serde(default)]
    jobs: Vec<Job>,
}
#[derive(Deserialize)]
struct RunnersPage {
    #[serde(default)]
    runners: Vec<Runner>,
}
async fn decode<T: for<'de> Deserialize<'de>>(response: reqwest::Response) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!(
            "GitHub API returned {status}: {}",
            body.chars().take(300).collect::<String>()
        );
    }
    response.json().await.context("decode GitHub API response")
}

#[async_trait::async_trait]
impl GitHubApi for GitHub {
    async fn snapshot(&self, kind: &Kind, label: &str) -> Result<Snapshot> {
        let mut runners = Vec::new();
        for page in 1..=100 {
            let path = format!(
                "/repos/{}/actions/runners?per_page=100&page={page}",
                self.repo
            );
            let response: RunnersPage = self.get(&path).await?;
            let end = response.runners.len() < 100;
            runners.extend(
                response
                    .runners
                    .into_iter()
                    .filter(|r| r.name.starts_with(kind.prefix())),
            );
            if end {
                break;
            }
            if page == 100 {
                bail!("runner pagination exceeded 100 pages");
            }
        }
        let jobs = self
            .all_jobs()
            .await?
            .into_iter()
            .filter(|j| j.labels.iter().any(|l| l.eq_ignore_ascii_case(label)))
            .collect();
        Ok(Snapshot { runners, jobs })
    }
    async fn delete_runner(&self, id: u64) -> Result<()> {
        let url = format!("{}/repos/{}/actions/runners/{id}", self.base, self.repo);
        let r = self
            .client
            .delete(url)
            .bearer_auth(&self.token)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await?;
        match r.status() {
            StatusCode::NO_CONTENT | StatusCode::NOT_FOUND => Ok(()),
            status => bail!("delete runner {id}: GitHub returned {status}"),
        }
    }
}

#[async_trait::async_trait]
impl WorkerRuntime for SystemRuntime {
    async fn workers(&self, kind: &Kind) -> Result<Vec<Worker>> {
        let output = Command::new(&self.systemctl)
            .args([
                "list-units",
                "--all",
                "--plain",
                "--no-legend",
                "--full",
                &format!("{}*.service", kind.prefix()),
            ])
            .output()
            .await
            .context("run systemctl list-units")?;
        if !output.status.success() {
            bail!(
                "systemctl list-units failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let mut found = Vec::new();
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(unit) = line.split_whitespace().next() else {
                continue;
            };
            if !unit.starts_with(kind.prefix()) || !unit.ends_with(".service") {
                continue;
            }
            let fields: Vec<_> = line.split_whitespace().collect();
            let active = fields
                .get(2)
                .is_some_and(|s| matches!(*s, "active" | "activating" | "reloading"));
            let age_output = Command::new(&self.systemctl)
                .args([
                    "show",
                    "--property=StateChangeTimestampMonotonic",
                    "--value",
                    unit,
                ])
                .output()
                .await
                .with_context(|| format!("run systemctl show for {unit}"))?;
            if !age_output.status.success() {
                bail!(
                    "systemctl show failed for {unit}: {}",
                    String::from_utf8_lossy(&age_output.stderr).trim()
                );
            }
            let timestamp =
                parse_systemd_monotonic_timestamp(&String::from_utf8_lossy(&age_output.stdout))?;
            let age = match timestamp {
                Some(timestamp) => {
                    let now = monotonic_now()?;
                    Some(now.checked_sub(timestamp).with_context(|| {
                        format!("systemd monotonic timestamp for {unit} is in the future")
                    })?)
                }
                None if active => bail!(
                    "systemd returned no monotonic state-change timestamp for active worker {unit}"
                ),
                None => None,
            };
            found.push(Worker {
                name: unit.trim_end_matches(".service").to_owned(),
                active,
                age,
            });
        }
        Ok(found)
    }
    async fn spawn(&self, kind: &Kind, count: usize) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let (verb, n) = match kind {
            Kind::Container => ("spawn", count),
            Kind::Vm => ("spawn-vm", count),
        };
        run_command_owned(&self.runnerpool, &[verb, &n.to_string()]).await
    }
    async fn stop(&self, _kind: &Kind, name: &str) -> Result<()> {
        run_command(&self.runnerpool, &["stop", name]).await
    }
    async fn memory_snapshot(&self) -> Result<MemorySnapshot> {
        self.read_memory_snapshot().await
    }
}

pub struct SystemRuntime {
    pub runnerpool: String,
    pub systemctl: String,
}
impl SystemRuntime {
    pub fn new(cfg: &Config) -> Self {
        Self {
            runnerpool: cfg.runnerpool_command.clone(),
            systemctl: "systemctl".into(),
        }
    }

    async fn read_memory_snapshot(&self) -> Result<MemorySnapshot> {
        let meminfo = std::fs::read_to_string("/proc/meminfo").context("read /proc/meminfo")?;
        let linux_available_bytes = parse_mem_available(&meminfo)?;
        let os_release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .context("read /proc/sys/kernel/osrelease for WSL detection")?
            .to_ascii_lowercase();
        let windows_available_bytes = if os_release.contains("microsoft") {
            let output = timeout(
                Duration::from_secs(5),
                Command::new("powershell.exe")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        "[Console]::Write([string]((Get-CimInstance Win32_OperatingSystem).FreePhysicalMemory * 1024))",
                    ])
                    .output(),
            )
            .await
            .context("Windows host memory query timed out")?
            .context("start powershell.exe for Windows host memory query")?;
            if !output.status.success() {
                bail!(
                    "Windows host memory query failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Some(parse_windows_free_memory(&String::from_utf8_lossy(
                &output.stdout,
            ))?)
        } else {
            None
        };

        let root = Path::new("/sys/fs/cgroup/runnerpool-vm");
        let mut vm_cgroup_used_bytes = 0u64;
        let mut vm_cgroup_count = 0usize;
        match std::fs::read_dir(root) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry.context("read RunnerPool VM cgroup entry")?;
                    if !entry
                        .file_type()
                        .context("read RunnerPool VM cgroup type")?
                        .is_dir()
                    {
                        continue;
                    }
                    vm_cgroup_count += 1;
                    let value = std::fs::read_to_string(entry.path().join("memory.current"))
                        .with_context(|| {
                            format!(
                                "read memory.current for {}",
                                entry.file_name().to_string_lossy()
                            )
                        })?;
                    vm_cgroup_used_bytes = vm_cgroup_used_bytes
                        .checked_add(
                            value
                                .trim()
                                .parse::<u64>()
                                .context("parse VM cgroup memory.current")?,
                        )
                        .context("sum VM cgroup memory.current")?;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err).context("read RunnerPool VM cgroup directory"),
        }
        Ok(MemorySnapshot {
            linux_available_bytes,
            windows_available_bytes,
            vm_cgroup_used_bytes,
            vm_cgroup_count,
        })
    }
}

fn parse_mem_available(meminfo: &str) -> Result<u64> {
    let line = meminfo
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))
        .context("/proc/meminfo has no MemAvailable field")?;
    let kib = line
        .split_whitespace()
        .nth(1)
        .context("MemAvailable has no value")?
        .parse::<u64>()
        .context("parse MemAvailable KiB")?;
    kib.checked_mul(1024)
        .context("MemAvailable byte count overflow")
}

fn parse_windows_free_memory(value: &str) -> Result<u64> {
    value
        .trim()
        .parse::<u64>()
        .context("parse Windows free physical memory bytes")
}

#[cfg(test)]
mod memory_tests {
    use super::*;

    #[test]
    fn parses_linux_mem_available_in_bytes() {
        assert_eq!(
            parse_mem_available("MemTotal: 1000 kB\nMemAvailable: 256 kB\n").unwrap(),
            262_144
        );
    }

    #[test]
    fn missing_or_malformed_linux_memory_is_an_error() {
        assert!(parse_mem_available("MemFree: 100 kB\n").is_err());
        assert!(parse_mem_available("MemAvailable: unknown kB\n").is_err());
    }

    #[test]
    fn admission_uses_the_lower_linux_or_windows_available_memory() {
        let snapshot = MemorySnapshot {
            linux_available_bytes: 10,
            windows_available_bytes: Some(4),
            ..MemorySnapshot::default()
        };
        assert_eq!(snapshot.available_bytes(), 4);
    }

    #[test]
    fn malformed_windows_memory_is_an_error() {
        assert_eq!(parse_windows_free_memory("12345\r\n").unwrap(), 12_345);
        assert!(parse_windows_free_memory("unavailable").is_err());
    }
}
async fn run_command(program: &str, args: &[&str]) -> Result<()> {
    run_command_inner(program, args, false).await
}
async fn run_command_owned(program: &str, args: &[&str]) -> Result<()> {
    run_command_inner(program, args, true).await
}
async fn run_command_inner(program: &str, args: &[&str], owned: bool) -> Result<()> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null());
    if owned {
        cmd.env("RUNNERPOOL_OWNER", "rust");
    }
    let result = timeout(Duration::from_secs(300), cmd.output())
        .await
        .context("worker command timed out")?
        .with_context(|| format!("start {program}"))?;
    if !result.status.success() {
        bail!(
            "{} {:?} failed: {}",
            program,
            args,
            String::from_utf8_lossy(&result.stderr)
        );
    }
    Ok(())
}

pub struct Controller<G, R> {
    pub cfg: Config,
    pub github: G,
    pub runtime: R,
    idle_since: HashMap<String, DateTime<Utc>>,
}
impl<G: GitHubApi, R: WorkerRuntime> Controller<G, R> {
    pub fn new(cfg: Config, github: G, runtime: R) -> Self {
        Self {
            cfg,
            github,
            runtime,
            idle_since: HashMap::new(),
        }
    }
    pub async fn reconcile(&mut self, kind: Kind, now: DateTime<Utc>) -> Result<ReconcileReport> {
        let label = kind.label(&self.cfg).to_owned();
        // Take complete, independent snapshots before mutating anything. A failed page means
        // the world is unknown; never stop workers or delete registrations from partial data.
        let (snapshot, workers) = tokio::try_join!(
            self.github.snapshot(&kind, &label),
            self.runtime.workers(&kind)
        )?;
        let by_name: HashMap<_, _> = snapshot
            .runners
            .iter()
            .map(|r| (r.name.as_str(), r))
            .collect();
        let mut stopped = Vec::new();
        let mut deregistered = Vec::new();

        // Remove stale idle registrations and workers that failed to register. Busy GitHub
        // registrations are never deregistered as an orphan cleanup action.
        for worker in &workers {
            let runner = by_name.get(worker.name.as_str()).copied();
            if !kind.owned(&worker.name) {
                continue;
            }
            if !worker.active {
                if let Some(r) = runner.filter(|r| !r.busy) {
                    self.github.delete_runner(r.id).await?;
                    deregistered.push(worker.name.clone());
                }
                continue;
            }
            let wrong_label = runner.is_some_and(|r| {
                r.status == "online"
                    && !r.busy
                    && !r.labels.iter().any(|l| l.name.eq_ignore_ascii_case(&label))
            });
            if wrong_label {
                self.runtime.stop(&kind, &worker.name).await?;
                stopped.push(worker.name.clone());
                continue;
            }
            if runner.is_none() || runner.is_some_and(|r| r.status != "online" && !r.busy) {
                let expired = worker.age.is_some_and(|age| age >= self.cfg.online_timeout);
                if expired {
                    self.runtime.stop(&kind, &worker.name).await?;
                    stopped.push(worker.name.clone());
                }
            }
        }
        // Re-read after worker stops so capacity counts only active workers.
        let workers = self.runtime.workers(&kind).await?;
        let local: HashMap<_, _> = workers.iter().map(|w| (w.name.as_str(), w)).collect();
        for runner in &snapshot.runners {
            if kind.owned(&runner.name) && !local.contains_key(runner.name.as_str()) && !runner.busy
            {
                self.github.delete_runner(runner.id).await?;
                deregistered.push(runner.name.clone());
            }
        }

        let idle = snapshot
            .runners
            .iter()
            .filter(|r| {
                r.status == "online"
                    && !r.busy
                    && r.labels.iter().any(|l| l.name.eq_ignore_ascii_case(&label))
                    && local.get(r.name.as_str()).is_some_and(|w| w.active)
            })
            .count();
        let starting = workers
            .iter()
            .filter(|w| {
                w.active
                    && !by_name
                        .get(w.name.as_str())
                        .is_some_and(|r| r.status == "online")
            })
            .count();
        let active = workers.iter().filter(|w| w.active).count();
        let queued = snapshot
            .jobs
            .iter()
            .filter(|j| j.status == "queued")
            .count();

        // Stop a job that exceeds the explicit safety limit. A zero limit means unlimited.
        if !self.cfg.max_job_runtime.is_zero() {
            for job in &snapshot.jobs {
                let (Some(name), Some(started)) = (&job.runner_name, job.started_at) else {
                    continue;
                };
                if job.status == "in_progress"
                    && (now - started).to_std().unwrap_or_default() >= self.cfg.max_job_runtime
                {
                    if kind.owned(name) && local.get(name.as_str()).is_some_and(|w| w.active) {
                        self.runtime.stop(&kind, name).await?;
                        stopped.push(name.clone());
                    }
                }
            }
        }

        let busy = snapshot.runners.iter().any(|r| r.busy);
        let idle_key = kind.prefix().to_owned();
        if queued > 0 || busy {
            self.idle_since.remove(&idle_key);
        } else {
            self.idle_since.entry(idle_key.clone()).or_insert(now);
        }
        if queued == 0
            && !busy
            && now
                .signed_duration_since(*self.idle_since.get(&idle_key).unwrap())
                .to_std()
                .unwrap_or_default()
                >= self.cfg.idle_timeout
        {
            for runner in &snapshot.runners {
                if kind.owned(&runner.name)
                    && runner.status == "online"
                    && !runner.busy
                    && local.get(runner.name.as_str()).is_some_and(|w| w.active)
                {
                    self.runtime.stop(&kind, &runner.name).await?;
                    stopped.push(runner.name.clone());
                }
            }
        }

        // Starting local units count as supply while GitHub registration is pending. This
        // prevents the same queued job from provisioning another runner on every poll.
        let supply = idle.saturating_add(starting);
        let demand = queued.saturating_sub(supply);
        let room = kind.cap(&self.cfg).saturating_sub(active);
        let static_target = demand.min(room);
        let mut spawned = static_target;
        let mut deferred = None;
        if kind == Kind::Vm && spawned > 0 {
            match self.runtime.memory_snapshot().await {
                Ok(memory) => {
                    let commitment = (self.cfg.vm_mem_mib as u64)
                        .saturating_add(128)
                        .saturating_mul(1024 * 1024);
                    let reserve =
                        (self.cfg.vm_memory_reserve_mib as u64).saturating_mul(1024 * 1024);
                    let committed_count = active.max(memory.vm_cgroup_count) as u64;
                    // Actual cgroup usage is already reflected in host availability. Reserve
                    // only the unallocated portion of active/starting VM commitments.
                    let outstanding = commitment
                        .saturating_mul(committed_count)
                        .saturating_sub(memory.vm_cgroup_used_bytes);
                    let safe = memory
                        .available_bytes()
                        .saturating_sub(reserve)
                        .saturating_sub(outstanding);
                    let memory_room = if commitment == 0 {
                        0
                    } else {
                        (safe / commitment) as usize
                    };
                    spawned = spawned.min(memory_room);
                    if memory_room < static_target {
                        deferred = Some(format!(
                            "memory capacity allows {spawned} of {static_target} requested VM starts: available={}MiB reserve={}MiB outstanding_vm_commitment={}MiB next_vm_commitment={}MiB",
                            memory.available_bytes() / (1024 * 1024),
                            reserve / (1024 * 1024),
                            outstanding / (1024 * 1024),
                            commitment / (1024 * 1024),
                        ));
                    }
                }
                Err(err) => {
                    spawned = 0;
                    deferred = Some(format!(
                        "memory telemetry unavailable; deferring VM provisioning: {err:#}"
                    ));
                }
            }
        }
        if spawned > 0 {
            self.runtime.spawn(&kind, spawned).await?;
        }
        if let Some(reason) = &deferred {
            warn!(kind=?kind, %reason, "worker provisioning deferred");
        }
        info!(kind=?kind, queued, active, idle, starting, spawned, deferred=?deferred, "reconciled worker pool");
        Ok(ReconcileReport {
            kind,
            queued,
            active,
            idle,
            starting,
            spawned,
            deferred,
            stopped,
            deregistered,
        })
    }
}

pub async fn run<G: GitHubApi, R: WorkerRuntime>(mut controller: Controller<G, R>) -> Result<()> {
    loop {
        let now = Utc::now();
        for kind in [Kind::Container, Kind::Vm] {
            if kind.cap(&controller.cfg) == 0 {
                continue;
            }
            if let Err(err) = controller.reconcile(kind, now).await {
                warn!(%err, "reconciliation failed; no further actions this cycle");
            }
        }
        tokio::time::sleep(controller.cfg.poll_interval).await;
    }
}
