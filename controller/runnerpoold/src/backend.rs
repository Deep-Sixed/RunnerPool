//! Where workers run: systemd units started by the existing bash launcher. The controller
//! talks to it only through [`Backend`], so the reconciliation logic is tested against a
//! simulated backend and the launchers stay the tested bash code.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::colab::{ColabError, ColabManager, ColabSnapshot};
use crate::config::Pool;
use crate::model::{Kind, Secret, Unit, UnitState, WorkerName};

#[derive(Debug, Error)]
pub enum LaunchError {
    /// Provider refused runtime allocation (HTTP 503/412). Zero retries; trip circuit breaker.
    #[error("provider throttled (HTTP {status}): {detail}")]
    Throttled { status: u16, detail: String },
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[allow(async_fn_in_trait)]
pub trait Backend {
    /// Every RunnerPool worker unit on the host (owned or not). All of them or an error.
    async fn list(&self) -> Result<Vec<Unit>>;
    /// Starts one worker for a registration. On error the caller deletes the registration;
    /// if a unit was started anyway, reconciliation stops it once it fails to come online.
    async fn launch(&self, pool: &Pool, name: &WorkerName, jit: &Secret, now: u64) -> Result<(), LaunchError>;
    /// Stops a worker and waits for its teardown.
    async fn stop(&self, name: &WorkerName) -> Result<()>;
    /// Forgets a failed unit's record.
    async fn reset_failed(&self, name: &WorkerName) -> Result<()>;
    async fn vm_memory_snapshot(&self) -> Result<Option<VmMemorySnapshot>>;
    /// Colab account & owned-runtime snapshot. `Ok(None)` when Colab is not configured;
    /// `Err` fails closed (`unknown != empty`). When `read_only` is `true`, no state is written.
    async fn colab_snapshot(&self, live_units: &[Unit], now: u64, read_only: bool) -> Result<Option<ColabSnapshot>>;
    /// Persists the Colab allocation cooldown deadline across restarts.
    async fn record_colab_throttle(&self, until: u64) -> Result<()>;
    /// Unassigns one owned Colab runtime once it has zero live workers.
    async fn drain_colab_runtime(&self, endpoint: &str) -> Result<()>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmMemorySnapshot {
    pub linux_available_bytes: u64,
    pub windows_available_bytes: Option<u64>,
    pub cgroup_used_bytes: u64,
    pub cgroup_count: usize,
}

impl VmMemorySnapshot {
    pub fn available_bytes(&self) -> u64 {
        self.windows_available_bytes.map_or(self.linux_available_bytes, |w| self.linux_available_bytes.min(w))
    }
}

/// The real backend: `systemctl` to observe, the bash launcher to start and stop.
pub struct Systemd {
    pub launcher: PathBuf,
    pub secret_dir: PathBuf,
    pub windows_memory_telemetry: bool,
    pub colab: Option<Arc<ColabManager>>,
}

/// Longest a launcher or systemctl call may take; the container launcher waits up to 30 s for
/// the container and a stop up to 90 s for the job to end. The child is killed past it.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(180);

pub(crate) async fn run(cmd: &mut Command, what: &str) -> Result<String> {
    let out = tokio::time::timeout(COMMAND_TIMEOUT, cmd.kill_on_drop(true).output())
        .await
        .with_context(|| format!("{what} timed out after {} s", COMMAND_TIMEOUT.as_secs()))?
        .with_context(|| format!("running {what}"))?;
    if !out.status.success() {
        bail!("{what} failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn launch_args(kind: Kind, name: &WorkerName, repo: &str, cpus: u32, memory_mib: u64) -> Vec<String> {
    vec![
        "launch".into(),
        kind.as_str().into(),
        name.full.clone(),
        cpus.to_string(),
        memory_mib.to_string(),
        repo.into(),
    ]
}

/// Parses `systemctl list-units --plain --no-legend --full` output: the first column of each
/// line is the unit name. Keeps only RunnerPool worker units.
pub fn parse_unit_list(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|u| u.ends_with(".service") && WorkerName::parse(u).is_some())
        .map(str::to_string)
        .collect()
}

/// Parses `systemctl show --timestamp=unix -p Id -p ActiveState -p InactiveExitTimestamp`
/// output for several units (blocks separated by blank lines). Inactive units are gone and
/// left out.
pub fn parse_show(text: &str) -> Result<Vec<Unit>> {
    let mut units = Vec::new();
    for block in text.split("\n\n").filter(|b| !b.trim().is_empty()) {
        let (mut id, mut state, mut since) = (None, None, None);
        for line in block.lines() {
            match line.split_once('=') {
                Some(("Id", v)) => id = Some(v.to_string()),
                Some(("ActiveState", v)) => state = Some(v.to_string()),
                Some(("InactiveExitTimestamp", v)) => {
                    since = v.strip_prefix('@').and_then(|s| s.trim().parse::<u64>().ok())
                }
                _ => {}
            }
        }
        let (Some(id), Some(state)) = (id, state) else {
            bail!("unexpected systemctl show output: {block:?}");
        };
        let Some(name) = WorkerName::parse(&id) else { continue };
        let state = match state.as_str() {
            "active" | "activating" | "reloading" | "refreshing" => UnitState::Running,
            "deactivating" => UnitState::Stopping,
            "failed" => UnitState::Failed,
            "inactive" => continue,
            other => bail!("unit {id}: unknown ActiveState {other:?}"),
        };
        units.push(Unit { name, state, since });
    }
    Ok(units)
}

impl Systemd {
    fn jit_path(&self, name: &WorkerName) -> PathBuf {
        self.secret_dir.join(format!("{}.jit", name.full))
    }

    fn colab_path(&self, name: &WorkerName) -> PathBuf {
        self.secret_dir.join(format!("{}.colab", name.full))
    }

    async fn write_secret(path: &Path, content: &[u8]) -> Result<()> {
        let mut f = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .await
            .with_context(|| format!("creating {}", path.display()))?;
        f.write_all(content).await?;
        f.sync_all().await?;
        Ok(())
    }
}

impl Backend for Systemd {
    async fn list(&self) -> Result<Vec<Unit>> {
        let listed = run(
            Command::new("systemctl").args([
                "list-units",
                "--all",
                "--plain",
                "--no-legend",
                "--full",
                "rp-w-*.service",
                "rp-v-*.service",
                "rp-c-*.service",
            ]),
            "systemctl list-units",
        )
        .await?;
        let names = parse_unit_list(&listed);
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let shown = run(
            Command::new("systemctl")
                .args(["show", "--timestamp=unix", "-p", "Id", "-p", "ActiveState", "-p", "InactiveExitTimestamp"])
                .args(&names),
            "systemctl show",
        )
        .await?;
        parse_show(&shown)
    }

    async fn launch(&self, pool: &Pool, name: &WorkerName, jit: &Secret, now: u64) -> Result<(), LaunchError> {
        tokio::fs::create_dir_all(&self.secret_dir).await.map_err(anyhow::Error::from)?;
        tokio::fs::set_permissions(&self.secret_dir, std::fs::Permissions::from_mode(0o700))
            .await
            .map_err(anyhow::Error::from)?;

        if pool.kind == Kind::Colab {
            let mgr = self
                .colab
                .as_ref()
                .ok_or_else(|| LaunchError::Other(anyhow::anyhow!("colab backend is not configured")))?;
            let lease = mgr.allocate_worker_slot(pool, &name.full, now).await.map_err(|e| match e {
                ColabError::Throttled(status, detail) => LaunchError::Throttled { status, detail },
                other => LaunchError::Other(other.into()),
            })?;
            let jit_path = self.jit_path(name);
            let colab_path = self.colab_path(name);
            let colab_payload = serde_json::json!({
                "endpoint": lease.endpoint,
                "proxy_url": lease.proxy_url,
                "proxy_token": lease.proxy_token.expose(),
                "unix_user": lease.unix_user,
                "runner_version": lease.runner_version,
                "worker_name": name.full,
                "max_workers": pool.colab_workers_per_runtime(),
            });
            let write_res = async {
                Self::write_secret(&jit_path, jit.expose().as_bytes()).await?;
                Self::write_secret(&colab_path, colab_payload.to_string().as_bytes()).await?;
                Ok::<(), anyhow::Error>(())
            }
            .await;
            if let Err(e) = write_res {
                let _ = tokio::fs::remove_file(&jit_path).await;
                let _ = tokio::fs::remove_file(&colab_path).await;
                let _ = mgr.release_worker_slot(&name.full).await;
                return Err(LaunchError::Other(e));
            }
            let args = launch_args(Kind::Colab, name, &pool.repo, 0, 0);
            let mut cmd = Command::new(&self.launcher);
            cmd.args(&args).env("RP_COLAB_HELPER", &mgr.config().worker_helper);
            let res = run(&mut cmd, "runnerpool launch colab").await;
            if let Err(e) = res {
                let _ = tokio::fs::remove_file(&jit_path).await;
                let _ = tokio::fs::remove_file(&colab_path).await;
                let _ = mgr.release_worker_slot(&name.full).await;
                return Err(LaunchError::Other(e));
            }
            return Ok(());
        }

        let path = self.jit_path(name);
        Self::write_secret(&path, jit.expose().as_bytes()).await?;
        // The launcher consumes (shreds) the file; its name, not its content, is on the
        // command line.
        let args = launch_args(pool.kind, name, &pool.repo, pool.cpus, pool.memory_mib);
        let res = run(Command::new(&self.launcher).args(&args), "runnerpool launch").await;
        if res.is_err() {
            let _ = tokio::fs::remove_file(&path).await;
        }
        res.map(|_| ()).map_err(LaunchError::Other)
    }

    async fn stop(&self, name: &WorkerName) -> Result<()> {
        run(Command::new(&self.launcher).args(["stop-local", &name.full]), "runnerpool stop-local").await.map(|_| ())
    }

    async fn reset_failed(&self, name: &WorkerName) -> Result<()> {
        run(
            Command::new("systemctl").args(["reset-failed", &format!("{}.service", name.full)]),
            "systemctl reset-failed",
        )
        .await
        .map(|_| ())
    }

    async fn vm_memory_snapshot(&self) -> Result<Option<VmMemorySnapshot>> {
        let meminfo = tokio::fs::read_to_string("/proc/meminfo").await.context("read /proc/meminfo")?;
        let linux_available_bytes = parse_mem_available(&meminfo)?;
        let windows_available_bytes = if self.windows_memory_telemetry {
            let output = tokio::time::timeout(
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
            .context("Windows memory query timed out")?
            .context("start Windows memory query")?;
            if !output.status.success() {
                bail!("Windows memory query failed: {}", String::from_utf8_lossy(&output.stderr).trim());
            }
            Some(
                String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .parse::<u64>()
                    .context("parse Windows free physical memory bytes")?,
            )
        } else {
            None
        };
        let root = Path::new("/sys/fs/cgroup/runnerpool-vm");
        let mut cgroup_used_bytes = 0u64;
        let mut cgroup_count = 0usize;
        match tokio::fs::read_dir(root).await {
            Ok(mut entries) => {
                while let Some(entry) = entries.next_entry().await? {
                    if !entry.file_type().await?.is_dir() {
                        continue;
                    }
                    cgroup_count += 1;
                    let current = tokio::fs::read_to_string(entry.path().join("memory.current"))
                        .await
                        .with_context(|| format!("read memory.current for {}", entry.file_name().to_string_lossy()))?;
                    cgroup_used_bytes = cgroup_used_bytes
                        .checked_add(current.trim().parse::<u64>()?)
                        .context("sum VM cgroup memory.current")?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("read VM cgroup directory"),
        }
        Ok(Some(VmMemorySnapshot { linux_available_bytes, windows_available_bytes, cgroup_used_bytes, cgroup_count }))
    }

    async fn colab_snapshot(&self, live_units: &[Unit], now: u64, read_only: bool) -> Result<Option<ColabSnapshot>> {
        let Some(mgr) = self.colab.as_ref() else {
            return Ok(None);
        };
        Ok(Some(mgr.snapshot(live_units, now, read_only).await?))
    }

    async fn record_colab_throttle(&self, until: u64) -> Result<()> {
        let Some(mgr) = self.colab.as_ref() else {
            return Ok(());
        };
        mgr.record_throttle(until).await?;
        Ok(())
    }

    async fn drain_colab_runtime(&self, endpoint: &str) -> Result<()> {
        let Some(mgr) = self.colab.as_ref() else {
            return Ok(());
        };
        let live = self.list().await?;
        let drained = mgr.drain_runtime(endpoint, &live).await?;
        if !drained {
            bail!("colab runtime {endpoint} is not eligible for drain (live worker present or not owned)");
        }
        Ok(())
    }
}

fn parse_mem_available(meminfo: &str) -> Result<u64> {
    let kib = meminfo
        .lines()
        .find(|l| l.starts_with("MemAvailable:"))
        .and_then(|l| l.split_whitespace().nth(1))
        .context("/proc/meminfo has no valid MemAvailable")?
        .parse::<u64>()
        .context("parse MemAvailable KiB")?;
    kib.checked_mul(1024).context("MemAvailable byte overflow")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_list() {
        let text = "rp-w-p70a-ct-ab12cd34.service loaded active running podman\n\
                    rp-v-061134-22.service loaded failed failed fc\n\
                    rp-c-p70a-cb-99887766.service loaded active running colab\n\
                    rp-await-rp-w-1.service loaded active running await\n";
        assert_eq!(
            parse_unit_list(text),
            vec!["rp-w-p70a-ct-ab12cd34.service", "rp-v-061134-22.service", "rp-c-p70a-cb-99887766.service"]
        );
        assert!(parse_unit_list("").is_empty());
    }

    #[test]
    fn show_blocks() {
        let text = "Id=rp-w-p70a-ct-ab12cd34.service\nActiveState=active\nInactiveExitTimestamp=@1766120000\n\n\
                    Id=rp-v-061134-22.service\nActiveState=failed\nInactiveExitTimestamp=@1766110000\n\n\
                    Id=rp-w-p70a-ct-zz99zz99.service\nActiveState=inactive\nInactiveExitTimestamp=\n\n\
                    Id=rp-w-p70a-ct-yy88yy88.service\nActiveState=activating\nInactiveExitTimestamp=\n";
        let u = parse_show(text).unwrap();
        assert_eq!(u.len(), 3);
        assert_eq!(u[0].state, UnitState::Running);
        assert_eq!(u[0].since, Some(1766120000));
        assert_eq!(u[1].state, UnitState::Failed);
        assert!(u[1].name.owner.is_none());
        assert_eq!(u[2].since, None);
        assert!(parse_show("Id=x\n").is_err(), "a block without ActiveState is an error, not empty");
        assert!(parse_show("Id=rp-w-a-b-cccccccc.service\nActiveState=weird\n").is_err());
    }

    #[test]
    fn memory_snapshot_uses_lower_linux_or_windows_availability() {
        let s = VmMemorySnapshot { linux_available_bytes: 10, windows_available_bytes: Some(4), ..Default::default() };
        assert_eq!(s.available_bytes(), 4);
        assert_eq!(parse_mem_available("MemTotal: 2000 kB\nMemAvailable: 256 kB\n").unwrap(), 262_144);
        assert!(parse_mem_available("MemFree: 100 kB\n").is_err());
    }

    #[tokio::test]
    async fn disabled_windows_telemetry_uses_linux_memory_only() {
        let backend = Systemd {
            launcher: "/bin/true".into(),
            secret_dir: "/tmp/runnerpool-test-secrets".into(),
            windows_memory_telemetry: false,
            colab: None,
        };
        let snapshot = backend.vm_memory_snapshot().await.unwrap().unwrap();
        assert!(snapshot.linux_available_bytes > 0);
        assert_eq!(snapshot.windows_available_bytes, None);
    }

    #[test]
    fn pool_resource_commitments_are_passed_to_worker_launcher() {
        let name = WorkerName::new(Kind::Vm, "p70a", "vm", "ab12cd34");
        assert_eq!(
            launch_args(Kind::Vm, &name, "o/r", 3, 4224),
            vec!["launch", "vm", "rp-v-p70a-vm-ab12cd34", "3", "4224", "o/r"]
        );
    }
}
