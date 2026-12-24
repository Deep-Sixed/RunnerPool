//! One reconciliation pass: observe, plan, act. And the service loop around it.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use tracing::{info, warn};

use crate::backend::Backend;
use crate::config::Config;
use crate::forge::{Deleted, Forge, ForgeError};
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

pub struct Controller<F, B, C> {
    pub cfg: Config,
    /// One client per repository in the config.
    pub forges: HashMap<String, F>,
    pub backend: B,
    pub clock: C,
    pub memory: Memory,
    /// Plan only; change nothing.
    pub dry_run: bool,
}

impl<F: Forge, B: Backend, C: Clock> Controller<F, B, C> {
    /// `forges` must hold a client for every repository in [`Config::repos`].
    pub fn new(cfg: Config, forges: HashMap<String, F>, backend: B, clock: C) -> Self {
        Controller { cfg, forges, backend, clock, memory: Memory::default(), dry_run: false }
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
        Observation { now: self.clock.now(), units, repos, vm_memory }
    }

    fn forge(&self, repo: &str) -> &F {
        self.forges.get(repo).expect("a client for every configured repository")
    }

    pub async fn tick(&mut self) -> Pass {
        let obs = self.observe().await;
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
            for a in &plan.actions {
                let o = self.apply(a).await;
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
            Action::Launch { pool, kind, name } => {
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
                let launched = self
                    .backend
                    .launch(*kind, name, &jit.encoded, &resources.repo, resources.cpus, resources.memory_mib)
                    .await;
                match launched {
                    Ok(()) => {
                        self.memory.launch_succeeded(pool);
                        Outcome::Done
                    }
                    Err(e) => {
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
