//! One reconciliation pass: observe, plan, act. And the service loop around it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use tracing::{info, warn};

use crate::backend::{Backend, LaunchError};
use crate::config::Config;
use crate::forge::{Deleted, Forge, ForgeError};
use crate::model::{Kind, WorkerName};
use crate::reconcile::{Action, Memory, Observation, Plan, RepoState, plan};

/// The current time in Unix seconds. A trait so tests can drive time.
pub trait Clock {
    fn now(&self) -> u64;
}

pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }
}

/// What happened to one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// Deliberately not done (for example the runner turned busy before it was retired).
    Skipped(String),
    Failed(String),
}

#[derive(Debug, Default)]
pub struct Pass {
    pub plan: Plan,
    pub outcomes: Vec<Outcome>,
}

#[derive(Debug, Clone)]
struct ObservedJob {
    pool: String,
    repo: String,
    kind: &'static str,
    shape: &'static str,
    run_id: u64,
    started_at_unix: u64,
}

#[derive(Debug, Default)]
struct UsageObserver {
    last_balance: Option<(f64, f64, u32)>,
    logged_jobs: HashSet<String>,
    active_jobs: HashMap<String, ObservedJob>,
}

impl UsageObserver {
    fn observe(&mut self, cfg: &Config, obs: &Observation) {
        if let Some(snap) = &obs.colab {
            let changed = match self.last_balance {
                None => true,
                Some((bal, rate, count)) => {
                    (snap.balance - bal).abs() >= 0.005
                        || (snap.consumption_rate_hourly - rate).abs() >= 0.005
                        || snap.total_remote_assignments != count
                }
            };
            if changed {
                self.last_balance = Some((snap.balance, snap.consumption_rate_hourly, snap.total_remote_assignments));
                info!(
                    target: "runnerpoold::usage",
                    event = "balance",
                    balance_ccu = format!("{:.4}", snap.balance),
                    rate_ccu_hr = format!("{:.4}", snap.consumption_rate_hourly),
                    active_assignments = snap.total_remote_assignments,
                    owned_runtimes = snap.owned_runtimes.len(),
                    foreign_assignments = snap.foreign_assignments,
                    "colab_usage"
                );
            }
        }

        let mut all_active_workers: HashSet<String> = HashSet::new();
        for (repo, state) in &obs.repos {
            let Some(jobs) = &state.jobs else { continue };
            let mut repo_in_progress: HashSet<String> = HashSet::new();
            for job in jobs {
                if job.status != "in_progress" {
                    continue;
                }
                let Some(runner_name) = &job.runner_name else { continue };
                let Some(parsed) = WorkerName::parse(runner_name) else { continue };
                let Some(pool_name) = parsed.owned_pool(&cfg.instance) else { continue };
                let Some(pool) = cfg.pool(pool_name) else { continue };
                repo_in_progress.insert(runner_name.clone());
                all_active_workers.insert(runner_name.clone());
                let shape = if pool.kind == Kind::Colab { pool.colab_shape().as_str() } else { "local" };
                let run_id = job.run_id.unwrap_or(0);
                let started_at_unix = job.started_at.map_or(obs.now, |s| s.timestamp().max(0) as u64);
                self.active_jobs.entry(runner_name.clone()).or_insert(ObservedJob {
                    pool: pool.name.clone(),
                    repo: repo.clone(),
                    kind: pool.kind.as_str(),
                    shape,
                    run_id,
                    started_at_unix,
                });
                if !self.logged_jobs.insert(runner_name.clone()) {
                    continue;
                }
                let queue_wait_s = match (job.created_at, job.started_at) {
                    (Some(c), Some(s)) => (s - c).num_seconds().max(0),
                    _ => -1,
                };
                info!(
                    target: "runnerpoold::usage",
                    event = "job_started",
                    worker = %runner_name,
                    pool = %pool.name,
                    repo = %repo,
                    kind = pool.kind.as_str(),
                    shape,
                    run_id,
                    queue_wait_s,
                    "colab_usage"
                );
            }
            // Only emit job_completed when this repo's job list is known (unknown != empty).
            let finished: Vec<String> = self
                .active_jobs
                .iter()
                .filter(|(w, oj)| oj.repo == *repo && !repo_in_progress.contains(*w))
                .map(|(w, _)| w.clone())
                .collect();
            for worker in finished {
                if let Some(oj) = self.active_jobs.remove(&worker) {
                    let duration_s = obs.now.saturating_sub(oj.started_at_unix);
                    info!(
                        target: "runnerpoold::usage",
                        event = "job_completed",
                        worker = %worker,
                        pool = %oj.pool,
                        repo = %oj.repo,
                        kind = oj.kind,
                        shape = oj.shape,
                        run_id = oj.run_id,
                        duration_s,
                        "colab_usage"
                    );
                }
            }
        }
        if self.logged_jobs.len() > 256 {
            self.logged_jobs.retain(|w| all_active_workers.contains(w));
        }
    }
}

pub struct Controller<F, B, C> {
    pub cfg: Config,
    /// One client per repository in the config.
    pub forges: HashMap<String, F>,
    pub backend: B,
    pub clock: C,
    pub memory: Memory,
    /// Plan only; change nothing.
    pub dry_run: bool,
    usage: UsageObserver,
}

impl<F: Forge, B: Backend, C: Clock> Controller<F, B, C> {
    /// `forges` must hold a client for every repository in [`Config::repos`].
    pub fn new(cfg: Config, forges: HashMap<String, F>, backend: B, clock: C) -> Self {
        Controller {
            cfg,
            forges,
            backend,
            clock,
            memory: Memory::default(),
            dry_run: false,
            usage: UsageObserver::default(),
        }
    }

    pub async fn observe(&self) -> Observation {
        // Units first: a runner registered between the two reads then has no unit yet only if
        // something other than this (single-threaded) controller started it.
        let units = match self.backend.list().await {
            Ok(u) => Some(u),
            Err(e) => {
                warn!(error = %e, "listing worker units failed");
                None
            }
        };
        // Each repository is known or unknown by itself: a failure in one holds back only the
        // pools that serve it.
        let mut repos = BTreeMap::new();
        for repo in self.cfg.repos() {
            let forge = self.forge(repo);
            let runners = match forge.runners().await {
                Ok(r) => Some(r),
                Err(e) => {
                    warn!(repo, error = %e, "listing runners failed");
                    None
                }
            };
            let jobs = match forge.jobs().await {
                Ok(q) => Some(q),
                Err(e) => {
                    warn!(repo, error = %e, "listing queued jobs failed");
                    None
                }
            };
            repos.insert(repo.to_string(), RepoState { runners, jobs });
        }
        let vm_memory = match self.backend.vm_memory_snapshot().await {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "VM memory telemetry unavailable; new VM starts will be deferred");
                None
            }
        };
        let now = self.clock.now();
        let colab = if self.cfg.colab.is_some() {
            match units.as_deref() {
                Some(live_units) => match self.backend.colab_snapshot(live_units, now, self.dry_run).await {
                    Ok(snap) => snap,
                    Err(e) => {
                        warn!(error = %e, "Colab telemetry unavailable; Colab overflow deferred");
                        None
                    }
                },
                None => None,
            }
        } else {
            None
        };
        Observation { now, units, repos, vm_memory, colab }
    }

    fn forge(&self, repo: &str) -> &F {
        self.forges.get(repo).expect("a client for every configured repository")
    }

    pub async fn tick(&mut self) -> Pass {
        let obs = self.observe().await;
        if !self.dry_run {
            self.usage.observe(&self.cfg, &obs);
        }
        let plan = plan(&self.cfg, &obs, &mut self.memory);
        for st in &plan.pools {
            info!(
                pool = %st.pool, repo = %st.repo, queued = ?st.queued, starting = st.starting, idle = st.idle, busy = st.busy,
                stopping = st.stopping, others = st.others_of_kind, launch = st.launch, retire = st.retire, "pool"
            );
        }
        for n in &plan.notes {
            info!(note = %n);
        }
        let mut outcomes = Vec::new();
        if !self.dry_run {
            let mut colab_throttled_this_pass = false;
            for a in &plan.actions {
                let o = if colab_throttled_this_pass
                    && matches!(a, Action::Launch { kind: crate::model::Kind::Colab, .. })
                {
                    Outcome::Skipped("Colab allocation circuit breaker tripped earlier in pass".into())
                } else {
                    self.apply(a).await
                };
                if matches!(&o, Outcome::Failed(w) if w.starts_with("launch throttled")) {
                    colab_throttled_this_pass = true;
                }
                match &o {
                    Outcome::Done => info!(action = ?a, "done"),
                    Outcome::Skipped(why) => info!(action = ?a, why = %why, "skipped"),
                    Outcome::Failed(why) => warn!(action = ?a, why = %why, "failed"),
                }
                outcomes.push(o);
            }
        }
        Pass { plan, outcomes }
    }

    async fn apply(&mut self, action: &Action) -> Outcome {
        match action {
            Action::ResetFailed { name } => match self.backend.reset_failed(name).await {
                Ok(()) => Outcome::Done,
                Err(e) => Outcome::Failed(e.to_string()),
            },
            Action::Deregister { repo, runner_id, .. } => match self.forge(repo).delete_runner(*runner_id).await {
                Ok(_) => Outcome::Done,
                Err(ForgeError::Busy) => Outcome::Skipped("runner turned busy".into()),
                Err(e) => Outcome::Failed(e.to_string()),
            },
            Action::Stop { name, repo, runner_id, reason } => {
                // Max-job termination is an explicit force policy. Registration/offline
                // cleanup must first prove GitHub will let us remove the runner.
                let force_busy = matches!(reason, crate::reconcile::Reason::MaxJobTime);
                if !force_busy {
                    if let Some(id) = runner_id {
                        match self.forge(repo).delete_runner(*id).await {
                            Ok(_) => {}
                            Err(ForgeError::Busy) => return Outcome::Skipped("runner became busy; kept".into()),
                            Err(e) => return Outcome::Failed(format!("pre-stop deregistration: {e}")),
                        }
                    }
                }
                if let Err(e) = self.backend.stop(name).await {
                    return Outcome::Failed(format!("stop: {e}"));
                }
                if force_busy {
                    if let Some(id) = runner_id {
                        match self.forge(repo).delete_runner(*id).await {
                            Ok(_) | Err(ForgeError::Busy) => return Outcome::Done,
                            Err(e) => return Outcome::Failed(format!("stopped; deregister later: {e}")),
                        }
                    }
                }
                Outcome::Done
            }
            Action::Retire { name, repo, runner_id } => match self.forge(repo).delete_runner(*runner_id).await {
                Ok(Deleted::Yes) | Ok(Deleted::NotFound) => match self.backend.stop(name).await {
                    Ok(()) => Outcome::Done,
                    Err(e) => Outcome::Failed(format!("deregistered; stop failed (retried as a timeout): {e}")),
                },
                Err(ForgeError::Busy) => Outcome::Skipped("runner took a job; kept".into()),
                Err(e) => Outcome::Failed(e.to_string()),
            },
            Action::DrainColabRuntime { endpoint } => match self.backend.drain_colab_runtime(endpoint).await {
                Ok(()) => Outcome::Done,
                Err(e) => Outcome::Failed(format!("drain colab runtime {endpoint}: {e}")),
            },
            Action::Launch { pool, name, .. } => {
                let now = self.clock.now();
                let resources = self.cfg.pool(pool).expect("planned pool exists").clone();
                let registration_labels = self.cfg.registration_labels(&resources);
                let jit = match self.forge(&resources.repo).register(&name.full, &registration_labels).await {
                    Ok(j) => j,
                    Err(e) => {
                        self.memory.launch_failed(pool, now);
                        return Outcome::Failed(format!("register: {e}"));
                    }
                };
                let launched = self.backend.launch(&resources, name, &jit.encoded, now).await;
                match launched {
                    Ok(()) => {
                        self.memory.launch_succeeded(pool);
                        Outcome::Done
                    }
                    Err(LaunchError::Throttled { status, detail }) => {
                        if let Some(cc) = &self.cfg.colab {
                            let until = now.saturating_add(cc.throttle_cooldown_s);
                            self.memory.colab_throttled(now, cc.throttle_cooldown_s);
                            if let Err(pe) = self.backend.record_colab_throttle(until).await {
                                warn!(error = %pe, "failed to persist Colab cooldown deadline");
                            }
                        } else {
                            self.memory.launch_failed(pool, now);
                        }
                        let _ = self.forge(&resources.repo).delete_runner(jit.runner_id).await;
                        Outcome::Failed(format!("launch throttled (HTTP {status}): {detail}"))
                    }
                    Err(LaunchError::Other(e)) => {
                        self.memory.launch_failed(pool, now);
                        // Not left registered; if this fails too, the orphan rule deletes it.
                        let _ = self.forge(&resources.repo).delete_runner(jit.runner_id).await;
                        Outcome::Failed(format!("launch: {e}"))
                    }
                }
            }
        }
    }

    /// Runs passes every `poll_interval_s` until `shutdown` resolves. Workers are left
    /// running on shutdown: they are systemd units of their own, and the next controller
    /// picks them up.
    pub async fn run(&mut self, shutdown: impl std::future::Future<Output = ()>) {
        tokio::pin!(shutdown);
        let mut every = tokio::time::interval(Duration::from_secs(self.cfg.poll_interval_s));
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = &mut shutdown => { info!("shutting down; workers keep running"); return; }
                _ = every.tick() => { self.tick().await; }
            }
        }
    }
}
