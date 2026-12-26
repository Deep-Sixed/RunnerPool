//! Standalone Colab jobs: `runnerpoold job run --gpu T4 --max-minutes 30 script.py`.
//!
//! One job is one runtime and one transient systemd unit. There is no pool, queue or GitHub
//! workflow, and the controller loop takes no part. What matters is that the runtime is always
//! released, because a forgotten GPU keeps spending compute units:
//!
//! 1. The unit's `ExecStopPost` releases it when the job ends, and `RuntimeMaxSec` bounds how long
//!    that takes. The shell that waits for the unit releases it too, if that did not happen.
//! 2. The notebook id is saved before the runtime is requested. Colab looks a runtime up by that
//!    id, so one granted just as the job died is still found.
//! 3. The runtime releases itself [`SELF_RELEASE_GRACE_MIN`] minutes after the time limit, in case
//!    this host goes down. `job sweep`, which the next job runs too, releases whatever is left.
//!
//! Each job has its own record file, so a job never writes the controller's state file. The
//! controller counts job runtimes as foreign and leaves them alone, as jobs do its runtimes.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::signal::unix::{SignalKind, signal};

use crate::colab::{AuthorizedUserCreds, ColabClient, RuntimeSpec, make_nbh};
use crate::config::{ColabConfig, Config};
use crate::model::ColabShape;
use crate::usage::default_unit_for_config;

/// `eprintln!` panics once the terminal or pipe is gone, which must never stop a release.
macro_rules! say {
    ($($arg:tt)*) => { drop(writeln!(std::io::stderr(), $($arg)*)) };
}

/// Runs the unit, then releases again from outside it: SIGKILL to the whole unit (`systemctl kill
/// -s KILL`) also kills its `ExecStopPost`. This outlives a killed `job run`.
const RUN_THEN_RELEASE: &str = r#""$@"; code=$?; "$0" --config "$RP_CONFIG" job release "$RP_JOB"; exit $code"#;

const SELF_RELEASE_GRACE_MIN: u64 = 5;
/// A record this young may belong to a job whose unit is still being started.
const SWEEP_MIN_AGE_S: u64 = 120;
const MAX_SCRIPT_BYTES: u64 = 4 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobRecord {
    pub name: String,
    /// Colab's notebook id for this job; finds the runtime even if `endpoint` was never saved.
    pub nbh: String,
    pub gpu: Option<String>,
    pub shape: ColabShape,
    pub max_minutes: u64,
    pub args: Vec<String>,
    pub script_name: String,
    pub created_at: u64,
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Compute units per hour, as the rise Colab reported when this runtime was added.
    #[serde(default)]
    pub rate_ccu_hr: Option<f64>,
}

impl JobRecord {
    fn spec(&self) -> RuntimeSpec<'_> {
        RuntimeSpec { gpu: self.gpu.as_deref(), shape: self.shape }
    }
}

/// Colab decides which GPUs exist and which the account may use.
pub fn parse_gpu(gpu: &str) -> Result<String> {
    let gpu = gpu.to_ascii_uppercase();
    if gpu.is_empty() || gpu.len() > 16 || !gpu.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!("--gpu {gpu:?}: use a name such as T4, L4 or A100");
    }
    Ok(gpu)
}

/// The script's name and content. `-` is standard input, for callers on another machine.
fn read_script(script: &Path) -> Result<(String, Vec<u8>)> {
    let (name, input): (_, Box<dyn Read>) = if script == Path::new("-") {
        ("stdin.py", Box::new(std::io::stdin()))
    } else {
        let file = std::fs::File::open(script).with_context(|| format!("opening {}", script.display()))?;
        (script.file_name().and_then(|n| n.to_str()).context("script needs a file name")?, Box::new(file))
    };
    let mut body = Vec::new();
    input.take(MAX_SCRIPT_BYTES + 1).read_to_end(&mut body).with_context(|| format!("reading {}", script.display()))?;
    if body.is_empty() || body.len() as u64 > MAX_SCRIPT_BYTES {
        bail!("{}: the script must be 1 byte to {} MiB", script.display(), MAX_SCRIPT_BYTES >> 20);
    }
    Ok((name.to_string(), body))
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Job records and scripts, in `jobs/` beside the controller's Colab state file.
pub struct JobStore {
    dir: PathBuf,
}

impl JobStore {
    pub fn new(cfg: &ColabConfig) -> JobStore {
        JobStore { dir: cfg.state_file.with_file_name("jobs") }
    }

    fn record_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.json"))
    }

    fn script_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.script"))
    }

    /// Durable before it returns: the record is what makes a runtime recoverable.
    fn write(&self, path: &Path, content: &[u8]) -> Result<()> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir).context("creating the jobs dir")?;
        let tmp = path.with_extension(format!("tmp.{:08x}", rand::random::<u32>()));
        let write = || -> std::io::Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)?;
            f.write_all(content)?;
            f.sync_all()?;
            std::fs::rename(&tmp, path)?;
            std::fs::File::open(&self.dir)?.sync_all()
        };
        write().inspect_err(|_| drop(std::fs::remove_file(&tmp))).with_context(|| format!("writing {}", path.display()))
    }

    pub fn save(&self, rec: &JobRecord) -> Result<()> {
        self.write(&self.record_path(&rec.name), &serde_json::to_vec_pretty(rec)?)
    }

    pub fn load(&self, name: &str) -> Result<Option<JobRecord>> {
        let path = self.record_path(name);
        match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).map(Some).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn list(&self) -> Result<Vec<JobRecord>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.dir.display())),
        };
        let mut out = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            if let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".json")) {
                out.extend(self.load(name)?);
            }
        }
        out.sort_by_key(|r| r.created_at);
        Ok(out)
    }

    fn remove(&self, name: &str) -> Result<()> {
        for path in [self.script_path(name), self.record_path(name)] {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("removing {}", path.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Releases the job's runtime and confirms Colab no longer lists it. `Ok(None)`: none was ever
/// granted. An error means it may still be running, and the caller must keep the record.
/// `tick` is one second, shorter in tests.
pub async fn release(
    client: &ColabClient,
    store: &JobStore,
    rec: &mut JobRecord,
    tick: Duration,
) -> Result<Option<String>> {
    if rec.endpoint.is_none() {
        // The job died around the request, and a grant can still land shortly after.
        for wait in [0, 5, 10, 15] {
            tokio::time::sleep(tick * wait).await;
            if let Some(rt) = client.find_runtime(&rec.nbh, rec.spec()).await? {
                rec.endpoint = Some(rt.endpoint);
                store.save(rec)?;
                break;
            }
        }
    }
    let Some(endpoint) = rec.endpoint.clone() else { return Ok(None) };
    let mut last_error = None;
    for wait in [0, 3, 10, 20] {
        tokio::time::sleep(tick * wait).await;
        match client.list_assignments().await {
            Ok(live) if !live.iter().any(|a| a.endpoint == endpoint) => return Ok(Some(endpoint)),
            Ok(_) => last_error = client.unassign(&endpoint).await.err(),
            Err(e) => last_error = Some(e),
        }
    }
    match client.list_assignments().await {
        Ok(live) if !live.iter().any(|a| a.endpoint == endpoint) => Ok(Some(endpoint)),
        Ok(_) => {
            bail!("{endpoint} may still be running: {}", last_error.map_or("still listed".into(), |e| e.to_string()))
        }
        Err(e) => bail!("{endpoint} may still be running: {e}"),
    }
}

/// The journal line `runnerpoold usage` adds up, logged once, when the release is confirmed.
/// A job swept up late did not run past its self-release, so the time stops there.
pub fn usage_line(rec: &JobRecord, endpoint: &str, now: u64) -> String {
    let total_s = now.saturating_sub(rec.created_at).min((rec.max_minutes + SELF_RELEASE_GRACE_MIN) * 60);
    let cost = rec.rate_ccu_hr.map_or(String::new(), |rate| {
        format!(" rate_ccu_hr=\"{rate:.4}\" calc_ccu=\"{:.6}\"", rate * total_s as f64 / 3600.0)
    });
    format!(
        "colab_usage event=\"job_released\" job={} endpoint={endpoint} gpu=\"{}\" shape=\"{}\" total_s={total_s}{cost}",
        rec.name,
        rec.gpu.as_deref().unwrap_or("NONE"),
        rec.shape.as_str(),
    )
}

/// `Ok(true)` unless systemd says the unit is over. A failed query is an error, not "over".
async fn unit_active(name: &str) -> Result<bool> {
    let out = Command::new("systemctl")
        .args(["show", "-p", "ActiveState", "--value", &format!("{name}.service")])
        .output()
        .await
        .context("running systemctl")?;
    if !out.status.success() {
        bail!("systemctl show {name}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(!matches!(String::from_utf8_lossy(&out.stdout).trim(), "inactive" | "failed"))
}

pub struct Jobs {
    cfg: ColabConfig,
    secret_dir: PathBuf,
    config_path: PathBuf,
    store: JobStore,
    client: ColabClient,
}

impl Jobs {
    pub fn new(cfg: Config, config_path: &Path) -> Result<Jobs> {
        let Some(colab) = cfg.colab else { bail!("jobs need a [colab] section in {}", config_path.display()) };
        let creds = AuthorizedUserCreds::load_root_file(&colab.credentials_file)?;
        Ok(Jobs {
            store: JobStore::new(&colab),
            client: ColabClient::new(&colab.domain, &colab.token_url, creds)?,
            secret_dir: cfg.secret_dir,
            config_path: std::path::absolute(config_path)?,
            cfg: colab,
        })
    }

    /// Starts the job's unit, relays its output, and returns the script's exit code.
    pub async fn run(
        &self,
        gpu: Option<String>,
        shape: ColabShape,
        max_minutes: u64,
        script: &Path,
        args: Vec<String>,
    ) -> Result<i32> {
        let (script_name, body) = read_script(script)?;
        if let Err(e) = self.sweep().await {
            say!("job: sweeping earlier jobs: {e:#}");
        }
        let balance = self.client.ccu_info().await?.current_balance;
        if balance < self.cfg.min_compute_units {
            bail!("balance {balance:.2} is below min_compute_units {:.2}", self.cfg.min_compute_units);
        }

        // Not an rp-* name: the controller owns those.
        let name = format!("runnerpool-job-{:08x}", rand::random::<u32>());
        let rec = JobRecord {
            name: name.clone(),
            nbh: make_nbh(),
            gpu,
            shape,
            max_minutes,
            args,
            script_name,
            created_at: unix_now(),
            endpoint: None,
            rate_ccu_hr: None,
        };
        self.store.write(&self.store.script_path(&name), &body)?;
        self.store.save(&rec)?;
        say!("job: {name}, at most {max_minutes} min; Ctrl-C or `systemctl stop {name}` ends it");

        let exe = std::env::current_exe()?;
        let (exe, config) = (exe.display(), self.config_path.display());
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        let mut unit = Command::new("sh")
            .args(["-c", RUN_THEN_RELEASE, &exe.to_string(), "systemd-run"])
            .env("RP_CONFIG", &self.config_path)
            .env("RP_JOB", &name)
            .args(["--quiet", "--collect", "--wait", "--pipe", "--slice=runnerpool.slice"])
            .arg(format!("--unit={name}"))
            .args(["-p", "TimeoutStopSec=180", "-p", &format!("RuntimeMaxSec={}", max_minutes * 60)])
            .args(["-p", &format!("ExecStopPost=\"{exe}\" --config \"{config}\" job release {name}")])
            .args([&exe.to_string(), "--config", &config.to_string(), "job", "exec", &name])
            .stdin(Stdio::null())
            .process_group(0) // Ctrl-C reaches this process only, which then stops the unit
            .spawn()
            .context("starting the job")?;
        let stopped = tokio::select! {
            status = unit.wait() => Err(status?),
            _ = interrupt.recv() => Ok(130),
            _ = terminate.recv() => Ok(143),
            _ = hangup.recv() => Ok(129),
        };
        let code = match stopped {
            Err(status) => status.code().unwrap_or(1),
            Ok(code) => {
                say!("job: stopping {name} and releasing its runtime");
                let _ = Command::new("systemctl").args(["stop", &format!("{name}.service")]).status().await;
                let _ = unit.wait().await;
                code
            }
        };
        // Still there if both releases failed.
        if self.store.load(&name)?.is_some() {
            self.release(&name).await?;
        }
        Ok(code)
    }

    /// Inside the unit: gets the runtime, then becomes the helper that runs the script on it.
    /// Releasing is left to `ExecStopPost`, which runs whatever happens here.
    pub async fn exec(&self, name: &str) -> Result<i32> {
        // systemd counts dying of SIGTERM as success, but the script never ran.
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            code = self.start(name) => code,
            _ = terminate.recv() => Ok(143),
        }
    }

    async fn start(&self, name: &str) -> Result<i32> {
        let mut rec = self.store.load(name)?.with_context(|| format!("no job {name}"))?;
        let before = self.client.ccu_info().await?;
        let rt = self.client.assign_runtime(&rec.nbh, rec.spec()).await?;
        rec.endpoint = Some(rt.endpoint.clone());
        self.store.save(&rec)?;
        say!("job: {} ready ({})", rt.endpoint, rec.gpu.as_deref().unwrap_or("CPU"));
        // Only attributable to this job if nothing else came or went meanwhile.
        if let Ok(after) = self.client.ccu_info().await {
            let rate = after.consumption_rate_hourly - before.consumption_rate_hourly;
            if after.assignments_count == before.assignments_count + 1 && rate > 0.0 {
                rec.rate_ccu_hr = Some(rate);
                self.store.save(&rec)?;
                say!("job: {rate:.2} compute units per hour, balance {:.2}", after.current_balance);
            }
        }

        let lease = self.secret_dir.join(format!("{name}.colab"));
        let payload = serde_json::json!({
            "proxy_url": rt.proxy_url,
            "proxy_token": rt.proxy_token.expose(),
            "endpoint": rt.endpoint,
            "worker_name": name,
            "script_name": rec.script_name,
            "script_args": rec.args,
            "self_release_s": (rec.max_minutes + SELF_RELEASE_GRACE_MIN) * 60,
        });
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lease)
            .with_context(|| format!("creating {}", lease.display()))?;
        f.write_all(payload.to_string().as_bytes())?;
        drop(f);
        let err = std::os::unix::process::CommandExt::exec(
            std::process::Command::new(&self.cfg.worker_helper)
                .env("RP_COLAB_FILE", &lease)
                .env("RP_SCRIPT_FILE", self.store.script_path(name)),
        );
        let _ = std::fs::remove_file(&lease);
        Err(err).with_context(|| format!("running {}", self.cfg.worker_helper.display()))
    }

    /// Releases one job's runtime and forgets the job. Does nothing if it is already gone.
    pub async fn release(&self, name: &str) -> Result<()> {
        let Some(mut rec) = self.store.load(name)? else { return Ok(()) };
        let released = release(&self.client, &self.store, &mut rec, Duration::from_secs(1))
            .await
            .with_context(|| format!("{name}: release NOT confirmed; `runnerpoold job sweep` retries"))?;
        let _ = std::fs::remove_file(self.secret_dir.join(format!("{name}.colab")));
        self.store.remove(name)?;
        match released {
            Some(endpoint) => {
                let line = usage_line(&rec, &endpoint, unix_now());
                if let Err(e) = self.log_usage(&line).await {
                    say!("job: usage not logged ({e:#}): {line}");
                }
                say!("job: {endpoint} released");
            }
            None => say!("job: {name}: no runtime was allocated"),
        }
        Ok(())
    }

    /// Files the line under the controller's own unit, which is where `usage` looks. This process's
    /// output goes to the job's caller instead.
    async fn log_usage(&self, line: &str) -> Result<()> {
        let unit = default_unit_for_config(&self.config_path);
        let entry =
            format!("SYSLOG_IDENTIFIER=runnerpoold-job\nPRIORITY=6\nOBJECT_SYSTEMD_UNIT={unit}\nMESSAGE={line}\n");
        let mut logger = Command::new("logger").arg("--journald").stdin(Stdio::piped()).spawn()?;
        logger.stdin.take().context("logger stdin")?.write_all(entry.as_bytes()).await?;
        let status = logger.wait().await?;
        if !status.success() {
            bail!("logger: {status}");
        }
        Ok(())
    }

    /// Releases runtimes of jobs whose unit is gone, for example after a power loss.
    pub async fn sweep(&self) -> Result<()> {
        let mut failed = 0;
        for rec in self.store.list()? {
            if unix_now().saturating_sub(rec.created_at) < SWEEP_MIN_AGE_S || unit_active(&rec.name).await? {
                continue;
            }
            say!("job: {} was left over", rec.name);
            if let Err(e) = self.release(&rec.name).await {
                say!("job: {e:#}");
                failed += 1;
            }
        }
        if failed > 0 {
            bail!("{failed} leftover job(s) not confirmed released");
        }
        Ok(())
    }

    pub async fn print_list(&self) -> Result<()> {
        for rec in self.store.list()? {
            println!(
                "{} {} {} {} min {}",
                rec.name,
                rec.gpu.as_deref().unwrap_or("CPU"),
                rec.endpoint.as_deref().unwrap_or("-"),
                unix_now().saturating_sub(rec.created_at) / 60,
                if unit_active(&rec.name).await? { "running" } else { "LEFT OVER" }
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts_are_named_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a b.py");
        std::fs::write(&path, "x").unwrap();
        assert_eq!(read_script(&path).unwrap(), ("a b.py".into(), b"x".to_vec()));
        std::fs::write(&path, vec![b'x'; MAX_SCRIPT_BYTES as usize + 1]).unwrap();
        assert!(read_script(&path).is_err());
        std::fs::write(&path, "").unwrap();
        assert!(read_script(&path).is_err());
    }
}
