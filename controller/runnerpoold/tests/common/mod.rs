//! Test doubles: a fake GitHub REST API served over real HTTP (so the real client, paging
//! and error handling are exercised), a simulated worker host, and a manual clock.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use runnerpoold::backend::{Backend, LaunchError, VmMemorySnapshot};
use runnerpoold::colab::{ColabSnapshot, OwnedRuntimeInfo};
use runnerpoold::config::{Config, Pool};
use runnerpoold::controller::{Clock, Controller};
use runnerpoold::forge::GitHub;
use runnerpoold::model::{ColabShape, GhRunner, Kind, Secret, Unit, UnitState, WorkerName};
use serde_json::{Value, json};

pub const T0: u64 = 1_766_000_000;

#[derive(Clone)]
pub struct ManualClock(pub Arc<AtomicU64>);
impl ManualClock {
    pub fn new() -> Self {
        ManualClock(Arc::new(AtomicU64::new(T0)))
    }
    pub fn advance(&self, s: u64) {
        self.0.fetch_add(s, Ordering::SeqCst);
    }
}
impl Clock for ManualClock {
    fn now(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------------------
// Fake GitHub

#[derive(Debug, Clone)]
pub struct FakeJob {
    pub id: u64,
    pub run_id: u64,
    /// queued | in_progress | completed
    pub status: String,
    pub labels: Vec<String>,
    pub runner: Option<String>,
    pub started_at: Option<String>,
}

#[derive(Debug, Default)]
pub struct Hub {
    pub runners: Vec<GhRunner>,
    pub jobs: Vec<FakeJob>,
    pub next_id: u64,
    /// Runs GitHub reports as `pending`, whatever their jobs say; they may have no jobs yet.
    pub pending_runs: Vec<u64>,
    /// Runs that move between status listings during a pass, so that every listing has them.
    pub moving_runs: Vec<u64>,
    /// Answer HTTP 500 for this page of the runner list.
    pub fail_runners_page: Option<usize>,
    /// Answer HTTP 500 for every jobs listing.
    pub fail_jobs: bool,
    pub fail_register: bool,
    /// Runner names whose deletion is refused as busy (a job arrived just before).
    pub busy_on_delete: Vec<String>,
    /// Every mutating call: "POST name" / "DELETE id".
    pub writes: Vec<String>,
    /// Exact label vectors sent to the JIT registration endpoint.
    pub registration_labels: Vec<(String, Vec<String>)>,
}

#[derive(Clone)]
pub struct FakeGitHub(pub Arc<Mutex<Hub>>);

fn page<T: Clone>(items: &[T], q: &HashMap<String, String>) -> (usize, Vec<T>) {
    let per: usize = q.get("per_page").and_then(|v| v.parse().ok()).unwrap_or(30);
    let p: usize = q.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    let start = (p - 1) * per;
    (items.len(), items.iter().skip(start).take(per).cloned().collect())
}

async fn list_runners(State(h): State<FakeGitHub>, Query(q): Query<HashMap<String, String>>) -> Response {
    let hub = h.0.lock().unwrap();
    let p: usize = q.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    if hub.fail_runners_page == Some(p) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let (total, items) = page(&hub.runners, &q);
    let items: Vec<Value> =
        items.iter().map(|r| json!({"id": r.id, "name": r.name, "status": r.status, "busy": r.busy})).collect();
    Json(json!({"total_count": total, "runners": items})).into_response()
}

async fn list_runs(State(h): State<FakeGitHub>, Query(q): Query<HashMap<String, String>>) -> Response {
    let hub = h.0.lock().unwrap();
    let want = q.get("status").cloned().unwrap_or_default();
    let mut runs: Vec<u64> = hub.moving_runs.clone();
    if want == "pending" {
        runs.extend(&hub.pending_runs);
    }
    for j in &hub.jobs {
        // A run is queued while any job is queued and none started; in progress otherwise,
        // until all are completed.
        let mine: Vec<&FakeJob> = hub.jobs.iter().filter(|x| x.run_id == j.run_id).collect();
        let status = if mine.iter().all(|x| x.status == "completed") {
            "completed"
        } else if mine.iter().all(|x| x.status == "queued") {
            "queued"
        } else {
            "in_progress"
        };
        if status == want && !runs.contains(&j.run_id) && !hub.pending_runs.contains(&j.run_id) {
            runs.push(j.run_id);
        }
    }
    let (total, items) = page(&runs, &q);
    let items: Vec<Value> = items.iter().map(|id| json!({"id": id})).collect();
    Json(json!({"total_count": total, "workflow_runs": items})).into_response()
}

async fn list_jobs(
    State(h): State<FakeGitHub>,
    Path((_o, _r, run)): Path<(String, String, u64)>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let hub = h.0.lock().unwrap();
    if hub.fail_jobs {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    let jobs: Vec<Value> = hub
        .jobs
        .iter()
        .filter(|j| j.run_id == run)
        .map(|j| json!({"id": j.id, "status": j.status, "labels": j.labels, "runner_name": j.runner, "started_at": j.started_at}))
        .collect();
    let (total, items) = page(&jobs, &q);
    Json(json!({"total_count": total, "jobs": items})).into_response()
}

async fn register(State(h): State<FakeGitHub>, Json(body): Json<Value>) -> Response {
    let mut hub = h.0.lock().unwrap();
    if hub.fail_register {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let name = body["name"].as_str().unwrap().to_string();
    let labels = body["labels"].as_array().expect("registration labels are an array");
    let labels = labels.iter().map(|label| label.as_str().expect("label is a string").to_string()).collect();
    if hub.runners.iter().any(|r| r.name == name) {
        return StatusCode::CONFLICT.into_response();
    }
    hub.next_id += 1;
    let id = 1000 + hub.next_id;
    hub.registration_labels.push((name.clone(), labels));
    hub.runners.push(GhRunner { id, name: name.clone(), status: "offline".into(), busy: false });
    hub.writes.push(format!("POST {name}"));
    Json(json!({"runner": {"id": id, "name": name}, "encoded_jit_config": format!("JIT-SECRET-{name}")}))
        .into_response()
}

async fn delete_runner(State(h): State<FakeGitHub>, Path((_o, _r, id)): Path<(String, String, u64)>) -> Response {
    let mut hub = h.0.lock().unwrap();
    hub.writes.push(format!("DELETE {id}"));
    let Some(i) = hub.runners.iter().position(|r| r.id == id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let r = &hub.runners[i];
    if r.busy || hub.busy_on_delete.contains(&r.name) {
        return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"message": "still running a job"}))).into_response();
    }
    hub.runners.remove(i);
    StatusCode::NO_CONTENT.into_response()
}

impl FakeGitHub {
    /// Serves the fake API on a random local port; returns its base URL.
    pub async fn start() -> (FakeGitHub, String) {
        let fake = FakeGitHub(Arc::new(Mutex::new(Hub::default())));
        let app = Router::new()
            .route("/repos/{o}/{r}/actions/runners", get(list_runners))
            .route("/repos/{o}/{r}/actions/runners/generate-jitconfig", post(register))
            .route("/repos/{o}/{r}/actions/runners/{id}", delete(delete_runner))
            .route("/repos/{o}/{r}/actions/runs", get(list_runs))
            .route("/repos/{o}/{r}/actions/runs/{run}/jobs", get(list_jobs))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (fake, url)
    }

    pub fn hub(&self) -> std::sync::MutexGuard<'_, Hub> {
        self.0.lock().unwrap()
    }

    /// Queues a job asking for `labels`; returns its id.
    pub fn queue(&self, labels: &[&str]) -> u64 {
        let mut h = self.hub();
        h.next_id += 1;
        let id = h.next_id;
        h.jobs.push(FakeJob {
            id,
            run_id: 5000 + id,
            status: "queued".into(),
            labels: labels.iter().map(|s| s.to_string()).collect(),
            runner: None,
            started_at: None,
        });
        id
    }

    pub fn add_runner(&self, name: &str, status: &str, busy: bool) -> u64 {
        let mut h = self.hub();
        h.next_id += 1;
        let id = 1000 + h.next_id;
        h.runners.push(GhRunner { id, name: name.into(), status: status.into(), busy });
        id
    }

    pub fn runner(&self, name: &str) -> Option<GhRunner> {
        self.hub().runners.iter().find(|r| r.name == name).cloned()
    }

    /// The worker's runner connects to GitHub.
    pub fn come_online(&self, name: &str) {
        let mut h = self.hub();
        let r = h.runners.iter_mut().find(|r| r.name == name).expect("registered");
        r.status = "online".into();
    }

    /// GitHub hands the oldest queued job with `label` to `name`.
    pub fn assign(&self, name: &str, label: &str) {
        self.assign_at(name, label, T0);
    }

    pub fn assign_at(&self, name: &str, label: &str, now: u64) {
        let mut h = self.hub();
        let j = h.jobs.iter_mut().find(|j| j.status == "queued" && j.labels == [label]).expect("a queued job");
        j.status = "in_progress".into();
        j.runner = Some(name.into());
        j.started_at = Some(chrono::DateTime::from_timestamp(now as i64, 0).unwrap().to_rfc3339());
        let r = h.runners.iter_mut().find(|r| r.name == name).expect("registered");
        r.busy = true;
    }

    pub fn writes(&self) -> Vec<String> {
        self.hub().writes.clone()
    }
}

// ---------------------------------------------------------------------------------------
// Simulated worker host

#[derive(Debug, Clone)]
pub struct SimColabRuntime {
    pub endpoint: String,
    pub pool: String,
    pub shape: ColabShape,
    pub created_at: u64,
    pub last_active_at: u64,
    pub max_workers: u32,
    pub workers: Vec<String>,
}

#[derive(Debug, Default)]
pub struct HostState {
    pub units: Vec<Unit>,
    pub fail_list: bool,
    pub fail_launch: bool,
    /// Secrets handed to launches, by worker name.
    pub secrets: HashMap<String, String>,
    /// The repository each launch was told, by worker name.
    pub launch_repos: HashMap<String, String>,
    pub stops: Vec<String>,
    pub vm_memory: Option<VmMemorySnapshot>,
    // Simulated Colab state
    pub colab_balance: f64,
    pub colab_fail_snapshot: bool,
    pub colab_throttle_assign: Option<u16>,
    pub colab_max_runtime_s: u64,
    pub colab_runtimes: Vec<SimColabRuntime>,
    pub colab_foreign_endpoints: Vec<String>,
    pub colab_assign_calls: usize,
    pub colab_drains: Vec<String>,
    pub colab_next_ep: u64,
    pub colab_throttled_until: Option<u64>,
    pub colab_state_writes: usize,
}

#[derive(Clone)]
pub struct SimHost {
    pub state: Arc<Mutex<HostState>>,
    pub clock: ManualClock,
}

impl SimHost {
    pub fn new(clock: ManualClock) -> Self {
        let state = HostState {
            vm_memory: Some(VmMemorySnapshot { linux_available_bytes: 32 * 1024 * 1024 * 1024, ..Default::default() }),
            colab_balance: 390.0,
            colab_max_runtime_s: 28_800,
            ..HostState::default()
        };
        SimHost { state: Arc::new(Mutex::new(state)), clock }
    }
    pub fn st(&self) -> std::sync::MutexGuard<'_, HostState> {
        self.state.lock().unwrap()
    }
    pub fn names(&self) -> Vec<String> {
        self.st().units.iter().map(|u| u.name.full.clone()).collect()
    }
    /// A unit started by someone else (`runnerpool spawn`, another controller).
    pub fn add_unit(&self, name: &str, state: UnitState) {
        let since = Some(self.clock.now());
        self.st().units.push(Unit { name: WorkerName::parse(name).unwrap(), state, since });
    }
    /// The ephemeral runner finished its job and exited: the unit is gone.
    pub fn exit(&self, name: &str) {
        self.st().units.retain(|u| u.name.full != name);
    }
}

impl Backend for SimHost {
    async fn list(&self) -> Result<Vec<Unit>> {
        let s = self.st();
        if s.fail_list {
            bail!("systemctl: simulated failure");
        }
        Ok(s.units.clone())
    }
    async fn launch(&self, pool: &Pool, name: &WorkerName, jit: &Secret, now: u64) -> Result<(), LaunchError> {
        let mut s = self.st();
        assert_eq!(pool.kind, name.kind);
        if s.fail_launch {
            return Err(LaunchError::Other(anyhow::anyhow!("launcher: simulated failure")));
        }
        if pool.kind == Kind::Colab {
            let shape = pool.colab_shape();
            let max_workers = pool.colab_workers_per_runtime();
            let max_runtime_s = s.colab_max_runtime_s;
            let live_names: std::collections::HashSet<String> =
                s.units.iter().filter(|u| u.state != UnitState::Failed).map(|u| u.name.full.clone()).collect();
            for rt in &mut s.colab_runtimes {
                rt.workers.retain(|w| live_names.contains(w));
            }
            let warm_idx = s
                .colab_runtimes
                .iter()
                .enumerate()
                .filter(|(_, rt)| {
                    rt.pool == pool.name
                        && rt.shape == shape
                        && now.saturating_sub(rt.created_at) < max_runtime_s
                        && (rt.workers.len() as u32) < rt.max_workers
                })
                .max_by_key(|(_, rt)| (rt.workers.len(), std::cmp::Reverse(rt.created_at)))
                .map(|(i, _)| i);
            if let Some(idx) = warm_idx {
                s.colab_runtimes[idx].workers.push(name.full.clone());
                s.colab_runtimes[idx].last_active_at = now;
            } else {
                s.colab_assign_calls += 1;
                if let Some(status) = s.colab_throttle_assign {
                    return Err(LaunchError::Throttled { status, detail: "simulated throttle".into() });
                }
                s.colab_next_ep += 1;
                let ep = format!("m-s-sim{}", s.colab_next_ep);
                s.colab_runtimes.push(SimColabRuntime {
                    endpoint: ep,
                    pool: pool.name.clone(),
                    shape,
                    created_at: now,
                    last_active_at: now,
                    max_workers,
                    workers: vec![name.full.clone()],
                });
            }
        }
        s.launch_repos.insert(name.full.clone(), pool.repo.clone());
        s.secrets.insert(name.full.clone(), jit.expose().to_string());
        s.units.push(Unit { name: name.clone(), state: UnitState::Running, since: Some(now) });
        Ok(())
    }
    async fn stop(&self, name: &WorkerName) -> Result<()> {
        let mut s = self.st();
        s.stops.push(name.full.clone());
        s.units.retain(|u| u.name != *name);
        for rt in &mut s.colab_runtimes {
            rt.workers.retain(|w| w != &name.full);
        }
        Ok(())
    }
    async fn reset_failed(&self, name: &WorkerName) -> Result<()> {
        self.st().units.retain(|u| !(u.name == *name && u.state == UnitState::Failed));
        Ok(())
    }
    async fn vm_memory_snapshot(&self) -> Result<Option<VmMemorySnapshot>> {
        Ok(self.st().vm_memory.clone())
    }
    async fn colab_snapshot(&self, live_units: &[Unit], now: u64, read_only: bool) -> Result<Option<ColabSnapshot>> {
        let mut s = self.st();
        if s.colab_fail_snapshot {
            bail!("colab: simulated telemetry failure");
        }
        let live_names: std::collections::HashSet<&str> =
            live_units.iter().filter(|u| u.state != UnitState::Failed).map(|u| u.name.full.as_str()).collect();
        let owned_runtimes: Vec<OwnedRuntimeInfo> = if read_only {
            s.colab_runtimes
                .iter()
                .map(|rt| {
                    let live_workers = rt.workers.iter().filter(|w| live_names.contains(w.as_str())).count() as u32;
                    let last_active_at = if live_workers > 0 { now } else { rt.last_active_at };
                    OwnedRuntimeInfo {
                        endpoint: rt.endpoint.clone(),
                        pool: rt.pool.clone(),
                        shape: rt.shape,
                        created_at: rt.created_at,
                        last_active_at,
                        live_workers,
                        max_workers: rt.max_workers,
                    }
                })
                .collect()
        } else {
            s.colab_state_writes += 1;
            for rt in &mut s.colab_runtimes {
                rt.workers.retain(|w| live_names.contains(w.as_str()));
                if !rt.workers.is_empty() {
                    rt.last_active_at = now;
                }
            }
            if s.colab_throttled_until.is_some_and(|u| u <= now) {
                s.colab_throttled_until = None;
            }
            s.colab_runtimes
                .iter()
                .map(|rt| OwnedRuntimeInfo {
                    endpoint: rt.endpoint.clone(),
                    pool: rt.pool.clone(),
                    shape: rt.shape,
                    created_at: rt.created_at,
                    last_active_at: rt.last_active_at,
                    live_workers: rt.workers.len() as u32,
                    max_workers: rt.max_workers,
                })
                .collect()
        };
        let foreign = s.colab_foreign_endpoints.len() as u32;
        let total = owned_runtimes.len() as u32 + foreign;
        let throttled_until = s.colab_throttled_until.filter(|&u| u > now);
        Ok(Some(ColabSnapshot {
            balance: s.colab_balance,
            consumption_rate_hourly: 0.08 * owned_runtimes.len() as f64,
            total_remote_assignments: total,
            foreign_assignments: foreign,
            owned_runtimes,
            throttled_until,
        }))
    }
    async fn record_colab_throttle(&self, until: u64) -> Result<()> {
        let mut s = self.st();
        s.colab_state_writes += 1;
        s.colab_throttled_until = Some(s.colab_throttled_until.map_or(until, |p| p.max(until)));
        Ok(())
    }
    async fn drain_colab_runtime(&self, endpoint: &str) -> Result<()> {
        let mut s = self.st();
        let Some(pos) = s.colab_runtimes.iter().position(|r| r.endpoint == endpoint) else {
            bail!("refusing to drain unowned endpoint {endpoint}");
        };
        let live_names: std::collections::HashSet<String> =
            s.units.iter().filter(|u| u.state != UnitState::Failed).map(|u| u.name.full.clone()).collect();
        s.colab_runtimes[pos].workers.retain(|w| live_names.contains(w));
        if !s.colab_runtimes[pos].workers.is_empty() {
            bail!("refusing to drain busy runtime {endpoint}");
        }
        s.colab_runtimes.remove(pos);
        s.colab_drains.push(endpoint.to_string());
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------

pub const LABEL: &str = "runnerpool-exp";
pub const VM_LABEL: &str = "runnerpool-vm";

pub fn config(api_url: &str, extra_pools: &str) -> Config {
    let text = format!(
        r#"
instance = "p70a"
repo = "o/r"
api_url = "{api_url}"
[budget]
cpus = 6
memory_mib = 12288
memory_reserve_mib = 4096
[timeouts]
register_s = 300
scale_in_idle_s = 300
[[pool]]
name = "ct"
kind = "container"
label = "{LABEL}"
capabilities = ["self-hosted", "linux", "x64"]
max = 2
cpus = 3
memory_mib = 5120
{extra_pools}
"#
    );
    Config::parse(&text).unwrap()
}

fn client(url: &str, repo: &str) -> GitHub {
    GitHub::new(url, repo, Secret::new("test-token".into())).unwrap()
}

pub type TestController = Controller<GitHub, SimHost, ManualClock>;

pub struct World {
    pub gh: FakeGitHub,
    pub host: SimHost,
    pub clock: ManualClock,
    pub url: String,
}

impl World {
    pub async fn new() -> World {
        let (gh, url) = FakeGitHub::start().await;
        let clock = ManualClock::new();
        World { gh, host: SimHost::new(clock.clone()), clock, url }
    }

    /// A fresh controller process: same host and GitHub, empty memory.
    pub fn controller(&self, extra_pools: &str) -> TestController {
        let cfg = config(&self.url, extra_pools);
        let forges = HashMap::from([("o/r".to_string(), client(&self.url, "o/r"))]);
        Controller::new(cfg, forges, self.host.clone(), self.clock.clone())
    }

    /// A controller with one container pool per `(pool, repo, github, max)`, each worker taking
    /// 3 CPUs of a `cpus` budget. Every pool uses the same label: labels are per repository.
    pub fn multi(&self, cpus: u32, pools: &[(&str, &str, &str, u32)]) -> TestController {
        let mut text = format!("instance = \"p70a\"\n[budget]\ncpus = {cpus}\nmemory_mib = 65536\n");
        let mut forges = HashMap::new();
        for (name, repo, url, max) in pools {
            text += &format!(
                "[[pool]]\nname = \"{name}\"\nrepo = \"{repo}\"\nkind = \"container\"\nlabel = \"{LABEL}\"\nmax = {max}\ncpus = 3\nmemory_mib = 5120\n"
            );
            forges.insert(repo.to_string(), client(url, repo));
        }
        Controller::new(Config::parse(&text).unwrap(), forges, self.host.clone(), self.clock.clone())
    }

    /// Names of our workers on the host.
    pub fn ours(&self) -> Vec<String> {
        self.host
            .names()
            .into_iter()
            .filter(|n| n.starts_with("rp-w-p70a-") || n.starts_with("rp-v-p70a-") || n.starts_with("rp-c-p70a-"))
            .collect()
    }
}
