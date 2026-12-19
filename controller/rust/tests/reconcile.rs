use anyhow::{Result, bail};
use chrono::{Duration as ChronoDuration, Utc};
use runnerpool_controller::{
    Config, Controller, GitHubApi, Job, Kind, MemorySnapshot, ReconcileReport, Runner, RunnerLabel,
    Snapshot, Worker, WorkerRuntime,
};
use std::{collections::HashMap, sync::Mutex, time::Duration};

fn config() -> Config {
    Config {
        repo: "owner/repo".into(),
        label: "runnerpool-exp".into(),
        max: 3,
        label_vm: "runnerpool-vm".into(),
        vm_max: 2,
        vm_mem_mib: 4096,
        vm_memory_reserve_mib: 1024,
        poll_interval: Duration::from_secs(10),
        online_timeout: Duration::from_secs(120),
        idle_timeout: Duration::from_secs(300),
        max_job_runtime: Duration::ZERO,
        runnerpool_command: "runnerpool".into(),
        token_file: "unused".into(),
        api_url: "http://127.0.0.1".into(),
    }
}

#[derive(Default)]
struct FakeGitHub {
    snapshots: Mutex<HashMap<String, Result<Snapshot, String>>>,
    deleted: Mutex<Vec<u64>>,
}
impl FakeGitHub {
    fn set(&self, kind: &Kind, snapshot: Snapshot) {
        self.snapshots
            .lock()
            .unwrap()
            .insert(kind.prefix().into(), Ok(snapshot));
    }
    fn fail(&self, kind: &Kind) {
        self.snapshots
            .lock()
            .unwrap()
            .insert(kind.prefix().into(), Err("page 2 returned 502".into()));
    }
}
#[async_trait::async_trait]
impl GitHubApi for FakeGitHub {
    async fn snapshot(&self, kind: &Kind, _label: &str) -> Result<Snapshot> {
        match self.snapshots.lock().unwrap().get(kind.prefix()) {
            Some(Ok(s)) => Ok(s.clone()),
            Some(Err(e)) => bail!("{e}"),
            None => Ok(Snapshot::default()),
        }
    }
    async fn delete_runner(&self, id: u64) -> Result<()> {
        self.deleted.lock().unwrap().push(id);
        Ok(())
    }
}

#[derive(Default)]
struct FakeRuntime {
    workers: Mutex<HashMap<String, Vec<Worker>>>,
    spawned: Mutex<Vec<(String, usize)>>,
    stopped: Mutex<Vec<String>>,
    memory: Mutex<MemorySnapshot>,
    memory_error: Mutex<Option<String>>,
}
#[async_trait::async_trait]
impl WorkerRuntime for FakeRuntime {
    async fn workers(&self, kind: &Kind) -> Result<Vec<Worker>> {
        Ok(self
            .workers
            .lock()
            .unwrap()
            .get(kind.prefix())
            .cloned()
            .unwrap_or_default())
    }
    async fn spawn(&self, kind: &Kind, count: usize) -> Result<()> {
        self.spawned
            .lock()
            .unwrap()
            .push((kind.prefix().into(), count));
        Ok(())
    }
    async fn stop(&self, kind: &Kind, name: &str) -> Result<()> {
        self.stopped.lock().unwrap().push(name.into());
        if let Some(ws) = self.workers.lock().unwrap().get_mut(kind.prefix()) {
            if let Some(w) = ws.iter_mut().find(|w| w.name == name) {
                w.active = false;
            }
        }
        Ok(())
    }
    async fn memory_snapshot(&self) -> Result<MemorySnapshot> {
        if let Some(error) = self.memory_error.lock().unwrap().clone() {
            bail!("{error}");
        }
        Ok(self.memory.lock().unwrap().clone())
    }
}

fn queued(labels: &[&str]) -> Job {
    Job {
        status: "queued".into(),
        runner_name: None,
        started_at: None,
        labels: labels.iter().map(|s| s.to_string()).collect(),
    }
}
fn runner(name: &str, busy: bool) -> Runner {
    Runner {
        id: 77,
        name: name.into(),
        status: "online".into(),
        busy,
        labels: vec![RunnerLabel {
            name: "runnerpool-exp".into(),
        }],
    }
}
fn worker(name: &str, active: bool, age: i64) -> Worker {
    Worker {
        name: name.into(),
        active,
        age: Some(Duration::from_secs(age as u64)),
    }
}

#[tokio::test]
async fn counts_starting_workers_as_supply_and_does_not_duplicate_demand() {
    let gh = FakeGitHub::default();
    gh.set(
        &Kind::Container,
        Snapshot {
            runners: vec![],
            jobs: vec![queued(&["runnerpool-exp"])],
        },
    );
    let rt = FakeRuntime::default();
    *rt.workers
        .lock()
        .unwrap()
        .entry("rp-w-".into())
        .or_default() = vec![worker("rp-w-rust-123", true, 2)];
    let mut c = Controller::new(config(), gh, rt);
    let out = c.reconcile(Kind::Container, Utc::now()).await.unwrap();
    assert_eq!(out.starting, 1);
    assert_eq!(out.spawned, 0);
}

#[tokio::test]
async fn restart_rebuilds_supply_from_local_units() {
    let gh = FakeGitHub::default();
    gh.set(
        &Kind::Container,
        Snapshot {
            runners: vec![],
            jobs: vec![queued(&["runnerpool-exp"])],
        },
    );
    let rt = FakeRuntime::default();
    *rt.workers
        .lock()
        .unwrap()
        .entry("rp-w-".into())
        .or_default() = vec![worker("rp-w-rust-after-restart", true, 5)];
    // A fresh Controller has no saved state. It observes the systemd unit and does not spawn a duplicate.
    let mut c = Controller::new(config(), gh, rt);
    let out = c.reconcile(Kind::Container, Utc::now()).await.unwrap();
    assert_eq!(out.spawned, 0);
}

#[tokio::test]
async fn times_out_worker_that_never_registers() {
    let gh = FakeGitHub::default();
    gh.set(&Kind::Container, Snapshot::default());
    let rt = FakeRuntime::default();
    *rt.workers
        .lock()
        .unwrap()
        .entry("rp-w-".into())
        .or_default() = vec![worker("rp-w-rust-no-registration", true, 200)];
    let mut c = Controller::new(config(), gh, rt);
    let out = c.reconcile(Kind::Container, Utc::now()).await.unwrap();
    assert_eq!(out.stopped, vec!["rp-w-rust-no-registration"]);
}

#[tokio::test]
async fn offline_busy_runner_is_protected_from_registration_timeout() {
    let gh = FakeGitHub::default();
    let mut offline_busy = runner("rp-w-rust-busy-offline", true);
    offline_busy.status = "offline".into();
    gh.set(
        &Kind::Container,
        Snapshot {
            runners: vec![offline_busy],
            jobs: vec![],
        },
    );
    let rt = FakeRuntime::default();
    *rt.workers
        .lock()
        .unwrap()
        .entry("rp-w-".into())
        .or_default() = vec![worker("rp-w-rust-busy-offline", true, 200)];
    let mut c = Controller::new(config(), gh, rt);
    let out = c.reconcile(Kind::Container, Utc::now()).await.unwrap();
    assert!(out.stopped.is_empty());
    assert!(c.runtime.stopped.lock().unwrap().is_empty());
}

#[tokio::test]
async fn api_error_prevents_all_mutations_for_that_pass() {
    let gh = FakeGitHub::default();
    gh.fail(&Kind::Container);
    let rt = FakeRuntime::default();
    *rt.workers
        .lock()
        .unwrap()
        .entry("rp-w-".into())
        .or_default() = vec![worker("rp-w-rust-worker", true, 500)];
    let mut c = Controller::new(config(), gh, rt);
    assert!(c.reconcile(Kind::Container, Utc::now()).await.is_err());
    assert!(c.runtime.stopped.lock().unwrap().is_empty());
    assert!(c.runtime.spawned.lock().unwrap().is_empty());
}

#[tokio::test]
async fn controller_recovers_on_next_pass_after_api_failure() {
    let gh = FakeGitHub::default();
    gh.fail(&Kind::Container);
    let rt = FakeRuntime::default();
    let mut c = Controller::new(config(), gh, rt);
    assert!(c.reconcile(Kind::Container, Utc::now()).await.is_err());
    assert!(c.runtime.spawned.lock().unwrap().is_empty());

    c.github.set(
        &Kind::Container,
        Snapshot {
            runners: vec![],
            jobs: vec![queued(&["runnerpool-exp"])],
        },
    );
    let report = c.reconcile(Kind::Container, Utc::now()).await.unwrap();
    assert_eq!(report.spawned, 1);
    assert_eq!(
        *c.runtime.spawned.lock().unwrap(),
        vec![("rp-w-".into(), 1)]
    );
}

#[tokio::test]
async fn queued_demand_never_exceeds_hard_worker_cap() {
    let gh = FakeGitHub::default();
    gh.set(
        &Kind::Container,
        Snapshot {
            runners: vec![],
            jobs: (0..5).map(|_| queued(&["runnerpool-exp"])).collect(),
        },
    );
    let rt = FakeRuntime::default();
    let mut cfg = config();
    cfg.max = 2;
    let mut c = Controller::new(cfg, gh, rt);
    let report = c.reconcile(Kind::Container, Utc::now()).await.unwrap();
    assert_eq!(report.queued, 5);
    assert_eq!(report.active, 0);
    assert_eq!(report.spawned, 2);
    assert_eq!(
        *c.runtime.spawned.lock().unwrap(),
        vec![("rp-w-".into(), 2)]
    );
}

#[tokio::test]
async fn vm_admission_defers_when_reserve_and_starting_commitments_exhaust_memory_then_resumes() {
    let gh = FakeGitHub::default();
    gh.set(
        &Kind::Vm,
        Snapshot {
            runners: vec![],
            jobs: (0..3).map(|_| queued(&["runnerpool-vm"])).collect(),
        },
    );
    let rt = FakeRuntime::default();
    let mut cfg = config();
    cfg.vm_max = 2;
    cfg.vm_mem_mib = 4096;
    cfg.vm_memory_reserve_mib = 2048;
    *rt.memory.lock().unwrap() = MemorySnapshot {
        linux_available_bytes: 14 * 1024 * 1024 * 1024,
        windows_available_bytes: Some(6000 * 1024 * 1024),
        vm_cgroup_used_bytes: 0,
        vm_cgroup_count: 0,
    };
    let mut c = Controller::new(cfg, gh, rt);

    let deferred = c.reconcile(Kind::Vm, Utc::now()).await.unwrap();
    assert_eq!(deferred.spawned, 0);
    assert!(
        deferred
            .deferred
            .as_deref()
            .unwrap()
            .contains("memory capacity allows 0 of 2")
    );
    assert!(c.runtime.spawned.lock().unwrap().is_empty());

    *c.runtime.memory.lock().unwrap() = MemorySnapshot {
        linux_available_bytes: 14 * 1024 * 1024 * 1024,
        windows_available_bytes: Some(8 * 1024 * 1024 * 1024),
        vm_cgroup_used_bytes: 0,
        vm_cgroup_count: 0,
    };
    let partial = c.reconcile(Kind::Vm, Utc::now()).await.unwrap();
    assert_eq!(partial.spawned, 1);
    assert!(partial.deferred.as_deref().unwrap().contains("1 of 2"));

    *c.runtime.memory.lock().unwrap() = MemorySnapshot {
        linux_available_bytes: 14 * 1024 * 1024 * 1024,
        windows_available_bytes: Some(14 * 1024 * 1024 * 1024),
        vm_cgroup_used_bytes: 0,
        vm_cgroup_count: 0,
    };
    let resumed = c.reconcile(Kind::Vm, Utc::now()).await.unwrap();
    assert_eq!(resumed.spawned, 2);
    assert!(resumed.deferred.is_none());
}

#[tokio::test]
async fn vm_admission_reserves_memory_for_starting_workers() {
    let gh = FakeGitHub::default();
    gh.set(
        &Kind::Vm,
        Snapshot {
            runners: vec![],
            jobs: (0..5).map(|_| queued(&["runnerpool-vm"])).collect(),
        },
    );
    let rt = FakeRuntime::default();
    *rt.workers
        .lock()
        .unwrap()
        .entry("rp-v-".into())
        .or_default() = vec![worker("rp-v-rust-starting", true, 2)];
    *rt.memory.lock().unwrap() = MemorySnapshot {
        linux_available_bytes: 10 * 1024 * 1024 * 1024,
        windows_available_bytes: Some(10 * 1024 * 1024 * 1024),
        vm_cgroup_used_bytes: 0,
        vm_cgroup_count: 0,
    };
    let mut cfg = config();
    cfg.vm_memory_reserve_mib = 1024;
    let mut c = Controller::new(cfg, gh, rt);
    let report = c.reconcile(Kind::Vm, Utc::now()).await.unwrap();
    assert_eq!(report.starting, 1);
    assert_eq!(report.spawned, 1);
}

#[tokio::test]
async fn unavailable_memory_telemetry_fails_closed_without_stopping_workers() {
    let gh = FakeGitHub::default();
    gh.set(
        &Kind::Vm,
        Snapshot {
            runners: vec![],
            jobs: vec![queued(&["runnerpool-vm"])],
        },
    );
    let rt = FakeRuntime::default();
    *rt.memory_error.lock().unwrap() = Some("Windows host query failed".into());
    let mut c = Controller::new(config(), gh, rt);
    let report = c.reconcile(Kind::Vm, Utc::now()).await.unwrap();
    assert_eq!(report.spawned, 0);
    assert!(
        report
            .deferred
            .as_deref()
            .unwrap()
            .contains("telemetry unavailable")
    );
    assert!(c.runtime.stopped.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_controller_owned_orphans_are_deleted() {
    let gh = FakeGitHub::default();
    gh.set(
        &Kind::Container,
        Snapshot {
            runners: vec![
                runner("rp-w-rust-lost-unit", false),
                runner("rp-w-manual-worker", false),
            ],
            jobs: vec![],
        },
    );
    let rt = FakeRuntime::default();
    let mut c = Controller::new(config(), gh, rt);
    let out: ReconcileReport = c.reconcile(Kind::Container, Utc::now()).await.unwrap();
    assert_eq!(out.deregistered, vec!["rp-w-rust-lost-unit"]);
    assert_eq!(*c.github.deleted.lock().unwrap(), vec![77]);
}

#[tokio::test]
async fn stops_overlong_job_only_when_runtime_limit_is_configured() {
    let gh = FakeGitHub::default();
    let mut job = queued(&["runnerpool-exp"]);
    job.status = "in_progress".into();
    job.runner_name = Some("rp-w-rust-long-job".into());
    job.started_at = Some(Utc::now() - ChronoDuration::hours(3));
    gh.set(
        &Kind::Container,
        Snapshot {
            runners: vec![runner("rp-w-rust-long-job", true)],
            jobs: vec![job],
        },
    );
    let rt = FakeRuntime::default();
    *rt.workers
        .lock()
        .unwrap()
        .entry("rp-w-".into())
        .or_default() = vec![worker("rp-w-rust-long-job", true, 200)];
    let mut cfg = config();
    cfg.max_job_runtime = Duration::from_secs(3600);
    let mut c = Controller::new(cfg, gh, rt);
    let out = c.reconcile(Kind::Container, Utc::now()).await.unwrap();
    assert_eq!(out.stopped, vec!["rp-w-rust-long-job"]);
}
