//! Reconciliation: from one observation of the host and GitHub to a list of actions.
//!
//! [`plan`] is a pure function. It keeps nothing about workers between passes except the
//! small [`Memory`] below, which only makes it more conservative; everything else is rebuilt
//! from what systemd and GitHub report, so a restarted controller picks up where the last
//! one stopped. The rules:
//!
//! * **Unknown is not empty.** If the unit list is unknown, nothing happens. If a
//!   repository's runner list is unknown, nothing is started, stopped or deregistered for it.
//!   If a pool's demand is unknown, that pool neither grows nor shrinks. Other repositories
//!   carry on: every worker holds its share of the budget whatever GitHub says.
//! * **Starting workers are supply.** A worker whose runner is not online yet still counts
//!   against queued jobs, so a job seen on several passes gets one worker, not several.
//! * **Caps count every worker.** Pool limits and the host budget include workers this
//!   controller does not own (for example ones started with `runnerpool spawn`).
//! * **The budget is shared fairly.** Each free slot goes to the waiting pool with the fewest
//!   workers, then the one that launched least recently, so a busy repository cannot starve
//!   a quiet one.
//! * **Only owned workers are touched**: those whose name carries this controller's
//!   instance id.
//! * **Idle workers are deregistered before they are stopped**, so a job cannot be handed
//!   to a worker that is being retired (GitHub refuses to delete a busy runner).

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::backend::VmMemorySnapshot;
use crate::colab::ColabSnapshot;
use crate::config::{Config, Pool};
use crate::forge::ForgeJob;
use crate::model::{GhRunner, Kind, Unit, UnitState, WorkerName, new_id};

/// One pass's view of the world. `None` means unknown (the read failed or was incomplete).
#[derive(Debug, Clone, Default)]
pub struct Observation {
    pub now: u64,
    pub units: Option<Vec<Unit>>,
    /// By repository. One that is missing here is unknown.
    pub repos: BTreeMap<String, RepoState>,
    /// Host telemetry required for VM admission. None means unknown and fails closed.
    pub vm_memory: Option<VmMemorySnapshot>,
    /// Colab account & runtime telemetry. None means unconfigured or unknown (fails closed).
    pub colab: Option<ColabSnapshot>,
}

/// One repository as GitHub reported it. `None` means unknown.
#[derive(Debug, Clone, Default)]
pub struct RepoState {
    pub runners: Option<Vec<GhRunner>>,
    /// Complete queued and in-progress jobs.
    pub jobs: Option<Vec<ForgeJob>>,
}

/// Grace window after an ephemeral JIT worker's registration disappears following a completed
/// job, allowing `Runner.Listener` and remote `cleanup_user()` to exit cleanly before reaping.
const POST_JOB_EXIT_GRACE_S: u64 = 60;

/// What the controller remembers between passes. Losing it (a restart) only delays
/// scale-in and timeouts, and forgets whose turn it is; it never causes a wrong stop.
#[derive(Debug, Default)]
pub struct Memory {
    /// When each pool last had queued jobs or busy workers. Starts at the first pass.
    pub last_demand: HashMap<String, u64>,
    /// When a unit with no start time from systemd was first seen.
    pub first_seen: HashMap<String, u64>,
    /// Units that have been observed online/busy at least once (used to distinguish post-job
    /// JIT teardown from a worker that never registered).
    pub seen_online: HashSet<String>,
    /// When a previously online unit's registration first disappeared (start of exit grace).
    pub exiting_since: HashMap<String, u64>,
    /// Consecutive failed launches per pool, and the time before which the pool waits.
    pub failures: HashMap<String, (u32, u64)>,
    /// When a launch was last planned for each pool, to share a full budget in turn.
    pub last_launch: HashMap<String, u64>,
    /// Circuit breaker: do not allocate new Colab runtimes before this Unix timestamp
    /// (set immediately on HTTP 503/412 from `/tun/m/assign`).
    pub colab_throttled_until: Option<u64>,
}

impl Memory {
    pub fn launch_failed(&mut self, pool: &str, now: u64) {
        let e = self.failures.entry(pool.to_string()).or_insert((0, 0));
        e.0 += 1;
        let delay = (15u64 << (e.0 - 1).min(6)).min(600);
        e.1 = now + delay;
    }
    pub fn launch_succeeded(&mut self, pool: &str) {
        self.failures.remove(pool);
    }
    pub fn colab_throttled(&mut self, now: u64, cooldown_s: u64) {
        self.colab_throttled_until = Some(now.saturating_add(cooldown_s));
    }
    pub fn is_colab_throttled(&self, now: u64) -> bool {
        self.colab_throttled_until.is_some_and(|until| until > now)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Register a runner and start a worker for it.
    Launch { pool: String, kind: Kind, name: WorkerName },
    /// Stop a worker (timeout), then delete its registration unless GitHub says it is busy.
    Stop { name: WorkerName, repo: String, runner_id: Option<u64>, reason: Reason },
    /// Scale in: delete the idle worker's registration first, and stop it only if that worked.
    Retire { name: WorkerName, repo: String, runner_id: u64 },
    /// Delete a registration that has no local worker.
    Deregister { name: String, repo: String, runner_id: u64 },
    /// Clear a failed unit's record.
    ResetFailed { name: WorkerName },
    /// Unassign an owned Colab runtime that has zero live workers and is idle or past max_runtime_s.
    DrainColabRuntime { endpoint: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    NeverOnline,
    WentOffline,
    MaxJobTime,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::NeverOnline => "runner never came online",
            Reason::WentOffline => "runner offline and not busy",
            Reason::MaxJobTime => "worker exceeded max_job_s",
        }
    }
}

/// Per-pool counts for logs and `runnerpoold plan`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PoolStatus {
    pub pool: String,
    pub repo: String,
    pub queued: Option<u32>,
    pub starting: u32,
    pub idle: u32,
    pub busy: u32,
    pub stopping: u32,
    /// Workers of this pool's kind that this controller does not own, or owns under a pool
    /// no longer in the config.
    pub others_of_kind: u32,
    pub launch: u32,
    pub retire: u32,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub actions: Vec<Action>,
    pub pools: Vec<PoolStatus>,
    /// Why something was held back.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Idle,
    Busy,
    Stopping,
    /// The repository's runner list is unknown.
    Unknown,
    /// Being stopped this pass.
    Doomed,
}

struct Worker<'a> {
    unit: &'a Unit,
    pool: Option<&'a Pool>,
    phase: Phase,
    age: u64,
    /// The registration, and the repository it is in.
    runner: Option<(&'a str, &'a GhRunner)>,
}

/// A pool that wants more workers this pass.
struct Need<'a> {
    pool: &'a Pool,
    /// Index of its status in the plan.
    status: usize,
    wanted: u32,
    /// Most this pass may start, from the pool's own `max`.
    room: u32,
    /// Workers it already has.
    live: u32,
    granted: u32,
}

/// What live workers, owned or not, hold of the host budget.
#[derive(Debug, Default)]
pub struct Held {
    pub cpus: u64,
    pub memory_mib: u64,
    /// Workers that belong to no configured pool; they count against every pool of their kind.
    pub foreign: HashMap<Kind, u32>,
}

/// The budget accounting [`plan`] admits workers against; also what `runnerpoold mcp` reports.
pub fn held(cfg: &Config, units: &[Unit]) -> Held {
    let mut h = Held::default();
    for u in units.iter().filter(|u| u.state != UnitState::Failed) {
        let (c, m) = match u.name.owned_pool(&cfg.instance).and_then(|n| cfg.pool(n)) {
            Some(pool) if pool.kind == u.name.kind => (pool.cpus, pool.memory_mib),
            _ => {
                *h.foreign.entry(u.name.kind).or_default() += 1;
                cfg.foreign_size(u.name.kind)
            }
        };
        h.cpus += c as u64;
        h.memory_mib += m;
    }
    h
}

pub fn plan(cfg: &Config, obs: &Observation, mem: &mut Memory) -> Plan {
    let mut p = Plan::default();
    let now = obs.now;
    let Some(units) = obs.units.as_ref() else {
        p.notes.push("worker units unknown: no changes this pass".into());
        return p;
    };

    // Memory upkeep: start times for units systemd gave none for.
    let present: HashSet<&str> = units.iter().map(|u| u.name.full.as_str()).collect();
    mem.first_seen.retain(|n, _| present.contains(n.as_str()));
    mem.seen_online.retain(|n| present.contains(n.as_str()));
    mem.exiting_since.retain(|n, _| present.contains(n.as_str()));
    for u in units {
        if u.since.is_none() {
            mem.first_seen.entry(u.name.full.clone()).or_insert(now);
        }
    }
    for pool in &cfg.pools {
        mem.last_demand.entry(pool.name.clone()).or_insert(now);
    }

    // Failed units of ours: clear the record. Their registrations are handled below.
    for u in units.iter().filter(|u| u.state == UnitState::Failed) {
        if u.name.owned_pool(&cfg.instance).is_some() {
            p.actions.push(Action::ResetFailed { name: u.name.clone() });
        }
    }

    // Capacity held by every live worker, owned or not.
    let live: Vec<&Unit> = units.iter().filter(|u| u.state != UnitState::Failed).collect();
    let Held { cpus: mut cpus_used, memory_mib: mut mem_used, foreign } = held(cfg, units);

    let runners_of = |repo: &str| obs.repos.get(repo).and_then(|s| s.runners.as_ref());
    let jobs_of = |repo: &str| obs.repos.get(repo).and_then(|s| s.jobs.as_ref());
    for repo in cfg.repos() {
        if runners_of(repo).is_none() {
            p.notes
                .push(format!("{repo}: runner list unknown: no launches, stops or deregistrations for it this pass"));
        }
    }
    let mut by_name: HashMap<&str, (&str, &GhRunner)> = HashMap::new();
    for (repo, state) in &obs.repos {
        for r in state.runners.iter().flatten() {
            by_name.insert(r.name.as_str(), (repo.as_str(), r));
        }
    }
    let t = cfg.timeouts;

    // Runners GitHub reports as running a job. A worker named here is never stopped for a
    // missing registration: GitHub's runner list can lag or omit a runner mid-job.
    let running_jobs: HashSet<&str> = obs
        .repos
        .values()
        .flat_map(|s| s.jobs.iter().flatten())
        .filter(|j| j.status == "in_progress")
        .filter_map(|j| j.runner_name.as_deref())
        .collect();

    // Classify our live workers.
    let mut workers: Vec<Worker> = Vec::new();
    for u in &live {
        let Some(pool_name) = u.name.owned_pool(&cfg.instance) else { continue };
        let pool = cfg.pool(pool_name).filter(|pl| pl.kind == u.name.kind);
        let since = u.since.or_else(|| mem.first_seen.get(&u.name.full).copied()).unwrap_or(now);
        let age = now.saturating_sub(since);
        let runner = by_name.get(u.name.full.as_str()).copied();
        let mut phase = match (u.state, runner) {
            (UnitState::Stopping, _) => Phase::Stopping,
            (_, Some((_, r))) if r.busy => Phase::Busy,
            (_, Some((_, r))) if r.online() => Phase::Idle,
            (_, None) if pool.is_some_and(|pl| runners_of(&pl.repo).is_none()) => Phase::Unknown,
            _ => Phase::Starting,
        };
        if matches!(phase, Phase::Busy | Phase::Idle) {
            mem.seen_online.insert(u.name.full.clone());
            mem.exiting_since.remove(&u.name.full);
        }
        let reason = if phase == Phase::Starting
            && runner.is_none()
            && !running_jobs.contains(u.name.full.as_str())
            && mem.seen_online.contains(&u.name.full)
        {
            match pool {
                Some(pl) if jobs_of(&pl.repo).is_some() => {
                    let exited_at = *mem.exiting_since.entry(u.name.full.clone()).or_insert(now);
                    if now.saturating_sub(exited_at) < POST_JOB_EXIT_GRACE_S {
                        phase = Phase::Stopping;
                        None
                    } else {
                        Some((Reason::WentOffline, pl.repo.as_str()))
                    }
                }
                _ => None,
            }
        } else {
            match phase {
                Phase::Starting if age >= t.register_s => match (runner, pool) {
                    // Offline but registered: the stop deletes the registration first, and GitHub
                    // refuses that for a busy runner.
                    (Some((repo, _)), _) => Some((Reason::WentOffline, repo)),
                    // No registration to protect it: stop only if GitHub's job list is complete and
                    // names no running job on this worker.
                    (None, _) if running_jobs.contains(u.name.full.as_str()) => {
                        p.notes.push(format!("{} has no registration but is running a job; kept", u.name.full));
                        phase = Phase::Busy;
                        None
                    }
                    // Its repository may no longer be in the config, so its state is unknown.
                    (None, None) => {
                        p.notes
                            .push(format!("{} has no registration and its pool is not configured; kept", u.name.full));
                        None
                    }
                    (None, Some(pl)) if jobs_of(&pl.repo).is_some() => Some((Reason::NeverOnline, pl.repo.as_str())),
                    (None, Some(_)) => {
                        p.notes.push(format!("{} has no registration and the job list is unknown; kept", u.name.full));
                        None
                    }
                },
                _ => None,
            }
        };
        if let Some((reason, repo)) = reason {
            phase = Phase::Doomed;
            p.actions.push(Action::Stop {
                name: u.name.clone(),
                repo: repo.to_string(),
                runner_id: runner.map(|(_, r)| r.id),
                reason,
            });
        }
        workers.push(Worker { unit: u, pool, phase, age, runner });
    }

    // Registrations of ours with no live worker: delete, unless busy (GitHub would refuse;
    // it goes offline and is deleted on a later pass).
    let live_names: HashSet<&str> = live.iter().map(|u| u.name.full.as_str()).collect();
    let registered = obs.repos.iter().flat_map(|(repo, s)| s.runners.iter().flatten().map(move |r| (repo, r)));
    for (repo, r) in registered {
        let ours = WorkerName::parse(&r.name).is_some_and(|n| n.owned_pool(&cfg.instance).is_some());
        if !ours || live_names.contains(r.name.as_str()) {
            continue;
        }
        if r.busy {
            p.notes.push(format!("{} is busy on GitHub with no local worker; left until it goes offline", r.name));
        } else {
            p.actions.push(Action::Deregister { name: r.name.clone(), repo: repo.clone(), runner_id: r.id });
        }
    }

    // Dynamic VM memory starts from host availability, then subtracts only each live VM's
    // expected growth above current cgroup use (current use is already reflected in MemAvailable).
    let mut vm_memory_remaining = obs.vm_memory.as_ref().map(|memory| {
        let reserve = cfg.budget.memory_reserve_mib.saturating_mul(1024 * 1024);
        let expected: u64 = live
            .iter()
            .filter(|u| u.name.kind == Kind::Vm)
            .map(|u| {
                u.name
                    .owned_pool(&cfg.instance)
                    .and_then(|name| cfg.pool(name))
                    .filter(|p| p.kind == Kind::Vm)
                    .map(|p| p.memory_mib)
                    .unwrap_or_else(|| cfg.foreign_size(Kind::Vm).1)
            })
            .fold(0u64, u64::saturating_add)
            .saturating_mul(1024 * 1024);
        let live_vm_count = live.iter().filter(|u| u.name.kind == Kind::Vm).count();
        let foreign_mib = cfg.foreign_size(Kind::Vm).1;
        let extra_cgroup_commitment = (memory.cgroup_count.saturating_sub(live_vm_count) as u64)
            .saturating_mul(foreign_mib)
            .saturating_mul(1024 * 1024);
        let expected = expected.saturating_add(extra_cgroup_commitment);
        memory
            .available_bytes()
            .saturating_sub(reserve)
            .saturating_sub(expected.saturating_sub(memory.cgroup_used_bytes))
    });

    // Phase 1: Observe every pool and plan local pools first (container/vm).
    // Local pools absorb queued jobs first; Colab overflow pools plan only for unserved
    // overflow demand in Phase 2.
    let mut local_needs: Vec<Need> = Vec::new();
    let mut pool_workers: Vec<Vec<&Worker>> = Vec::with_capacity(cfg.pools.len());
    // Workers that GitHub's /actions/runners already reports as `busy` before the eventually
    // consistent /actions/runs/.../jobs endpoint flips their job from `queued` to `in_progress`.
    let mut unaccounted_busy_by_pool: Vec<u32> = vec![0; cfg.pools.len()];
    for (idx, pool) in cfg.pools.iter().enumerate() {
        let mine: Vec<&Worker> = workers.iter().filter(|w| w.pool.is_some_and(|pl| pl.name == pool.name)).collect();
        let count = |ph: Phase| mine.iter().filter(|w| w.phase == ph).count() as u32;
        let jobs = jobs_of(&pool.repo);
        let pool_jobs: Vec<&ForgeJob> =
            jobs.into_iter().flatten().filter(|j| cfg.job_matches(pool, &j.labels)).collect();
        let queued = jobs.map(|_| pool_jobs.iter().filter(|j| j.status == "queued").count() as u32);
        let mine_names: HashSet<&str> = mine.iter().map(|w| w.unit.name.full.as_str()).collect();
        let in_progress_on_pool = pool_jobs
            .iter()
            .filter(|j| j.status == "in_progress" && j.runner_name.as_deref().is_some_and(|n| mine_names.contains(n)))
            .count() as u32;
        let others = foreign.get(&pool.kind).copied().unwrap_or(0);
        let busy_count = count(Phase::Busy);
        let unaccounted_busy = busy_count.saturating_sub(in_progress_on_pool);
        unaccounted_busy_by_pool[idx] = unaccounted_busy;
        let mut st = PoolStatus {
            pool: pool.name.clone(),
            repo: pool.repo.clone(),
            queued,
            starting: count(Phase::Starting),
            idle: count(Phase::Idle),
            busy: busy_count,
            stopping: count(Phase::Stopping) + count(Phase::Doomed),
            others_of_kind: others,
            ..Default::default()
        };
        if runners_of(&pool.repo).is_none() {
            p.pools.push(st);
            pool_workers.push(mine);
            continue;
        }
        let Some(queued) = queued else {
            p.notes.push(format!("pool {}: queued jobs unknown; not scaling", pool.name));
            p.pools.push(st);
            pool_workers.push(mine);
            continue;
        };
        // Max-job duration is measured from the actual GitHub job start, not worker boot.
        if t.force_max_job {
            if let Some(max_job_s) = t.max_job_s {
                for job in pool_jobs.iter().filter(|j| j.status == "in_progress") {
                    if let (Some(name), Some(started_at)) = (&job.runner_name, job.started_at) {
                        let elapsed = now.saturating_sub(started_at.timestamp().max(0) as u64);
                        if elapsed >= max_job_s {
                            if let Some(worker) =
                                mine.iter().find(|w| w.unit.name.full == *name && w.phase == Phase::Busy)
                            {
                                if !p
                                    .actions
                                    .iter()
                                    .any(|a| matches!(a, Action::Stop { name: n, .. } if n == &worker.unit.name))
                                {
                                    p.actions.push(Action::Stop {
                                        name: worker.unit.name.clone(),
                                        repo: pool.repo.clone(),
                                        runner_id: worker.runner.map(|(_, r)| r.id),
                                        reason: Reason::MaxJobTime,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        if pool.kind.is_local() {
            let effective_queued = queued.saturating_sub(unaccounted_busy);
            if effective_queued > 0 || st.busy > 0 {
                mem.last_demand.insert(pool.name.clone(), now);
            }
            let want = effective_queued + pool.min_idle;
            let supply = st.starting + st.idle;
            if want > supply {
                if let Some(&(n, until)) = mem.failures.get(&pool.name).filter(|f| f.1 > now) {
                    p.notes.push(format!("pool {}: {n} failed launches; waiting {} s", pool.name, until - now));
                } else {
                    let live = mine.len() as u32;
                    local_needs.push(Need {
                        pool,
                        status: p.pools.len(),
                        wanted: want - supply,
                        room: pool.max.saturating_sub(live + others),
                        live,
                        granted: 0,
                    });
                }
            } else if supply > want && st.idle > 0 {
                let quiet = now.saturating_sub(mem.last_demand[&pool.name]);
                if quiet >= t.scale_in_idle_s {
                    let excess = (supply - want).min(st.idle) as usize;
                    let mut idle: Vec<&&Worker> = mine.iter().filter(|w| w.phase == Phase::Idle).collect();
                    idle.sort_by_key(|w| std::cmp::Reverse(w.age)); // oldest first
                    for w in idle.into_iter().take(excess) {
                        let (repo, r) = w.runner.expect("idle workers have a runner");
                        p.actions.push(Action::Retire {
                            name: w.unit.name.clone(),
                            repo: repo.to_string(),
                            runner_id: r.id,
                        });
                    }
                    st.retire = excess as u32;
                }
            }
        }
        p.pools.push(st);
        pool_workers.push(mine);
    }

    // Share the host budget one local worker at a time. A pool whose next worker does not fit
    // is passed over, so capacity is not held empty for it.
    let mib = |m: u64| m.saturating_mul(1024 * 1024);
    let budget_fits = |pool: &Pool, cpus_used: u64, mem_used: u64| {
        cpus_used + pool.cpus as u64 <= cfg.budget.cpus as u64 && mem_used + pool.memory_mib <= cfg.budget.memory_mib
    };
    while let Some(n) = local_needs
        .iter_mut()
        .filter(|n| n.granted < n.wanted.min(n.room) && budget_fits(n.pool, cpus_used, mem_used))
        .filter(|n| n.pool.kind != Kind::Vm || vm_memory_remaining.is_some_and(|left| left >= mib(n.pool.memory_mib)))
        .min_by_key(|n| (n.live + n.granted, mem.last_launch.get(&n.pool.name).copied().unwrap_or(0)))
    {
        let pool = n.pool;
        let name = WorkerName::new(pool.kind, &cfg.instance, &pool.name, &new_id());
        p.actions.push(Action::Launch { pool: pool.name.clone(), kind: pool.kind, name });
        n.granted += 1;
        cpus_used += pool.cpus as u64;
        mem_used += pool.memory_mib;
        if pool.kind == Kind::Vm {
            vm_memory_remaining = vm_memory_remaining.map(|left| left - mib(pool.memory_mib));
        }
        p.pools[n.status].launch = n.granted;
    }
    for n in &local_needs {
        let pool = n.pool;
        if n.granted > 0 {
            mem.last_launch.insert(pool.name.clone(), now);
        }
        if n.granted == n.wanted {
            continue;
        }
        let vm_limited = pool.kind == Kind::Vm && n.granted < n.room && budget_fits(pool, cpus_used, mem_used);
        p.notes.push(match (&obs.vm_memory, vm_limited) {
            (None, true) => format!("pool {}: VM memory telemetry unavailable; deferring provisioning", pool.name),
            (Some(memory), true) => format!(
                "pool {}: VM memory admission allows {} of {} starts (available={}MiB reserve={}MiB remaining_commitment={}MiB next_commitment={}MiB)",
                pool.name,
                n.granted,
                n.wanted,
                memory.available_bytes() / (1024 * 1024),
                cfg.budget.memory_reserve_mib,
                vm_memory_remaining.unwrap_or(0) / (1024 * 1024),
                pool.memory_mib
            ),
            (_, false) => format!(
                "pool {}: {} more wanted, {} fit (pool max {}, {} running, {} not ours, budget {}/{} cpus {}/{} MiB used)",
                pool.name,
                n.wanted,
                n.granted,
                pool.max,
                n.live,
                p.pools[n.status].others_of_kind,
                cpus_used,
                cfg.budget.cpus,
                mem_used,
                cfg.budget.memory_mib
            ),
        });
    }

    // Phase 2: Colab overflow pools. Compute how many queued jobs each (repo, label) local pool
    // already absorbs (starting + idle + newly planned launches) so Colab launches strictly for
    // unserved overflow demand.
    if let Some(colab_cfg) = cfg.colab.as_ref() {
        let mut local_covered: HashMap<(String, String), u32> = HashMap::new();
        for (idx, pool) in cfg.pools.iter().enumerate() {
            if pool.kind.is_local() {
                let st = &p.pools[idx];
                let absorbed = st
                    .starting
                    .saturating_add(st.idle)
                    .saturating_add(st.launch)
                    .saturating_add(unaccounted_busy_by_pool[idx]);
                let key = (pool.repo.clone(), pool.label.to_ascii_lowercase());
                *local_covered.entry(key).or_default() += absorbed;
            }
        }

        let mut colab_needs: Vec<Need> = Vec::new();
        for (idx, pool) in cfg.pools.iter().enumerate() {
            if pool.kind != Kind::Colab {
                continue;
            }
            if runners_of(&pool.repo).is_none() {
                continue;
            }
            let Some(queued) = p.pools[idx].queued else {
                continue;
            };
            let key = (pool.repo.clone(), pool.label.to_ascii_lowercase());
            let absorbed = local_covered.get(&key).copied().unwrap_or(0);
            let overflow_queued = queued.saturating_sub(absorbed).saturating_sub(unaccounted_busy_by_pool[idx]);
            let st = &mut p.pools[idx];
            if overflow_queued > 0 || st.busy > 0 {
                mem.last_demand.insert(pool.name.clone(), now);
            }
            let want = overflow_queued; // min_idle is always 0 for Colab
            let supply = st.starting + st.idle;
            if want > supply {
                if let Some(&(n, until)) = mem.failures.get(&pool.name).filter(|f| f.1 > now) {
                    p.notes.push(format!("pool {}: {n} failed launches; waiting {} s", pool.name, until - now));
                } else {
                    let live = pool_workers[idx].len() as u32;
                    colab_needs.push(Need {
                        pool,
                        status: idx,
                        wanted: want - supply,
                        room: pool.max.saturating_sub(live + st.others_of_kind),
                        live,
                        granted: 0,
                    });
                }
            } else if supply > want && st.idle > 0 {
                let quiet = now.saturating_sub(mem.last_demand[&pool.name]);
                if quiet >= t.scale_in_idle_s {
                    let excess = (supply - want).min(st.idle) as usize;
                    let mut idle: Vec<&&Worker> = pool_workers[idx].iter().filter(|w| w.phase == Phase::Idle).collect();
                    idle.sort_by_key(|w| std::cmp::Reverse(w.age)); // oldest first
                    for w in idle.into_iter().take(excess) {
                        let (repo, r) = w.runner.expect("idle workers have a runner");
                        p.actions.push(Action::Retire {
                            name: w.unit.name.clone(),
                            repo: repo.to_string(),
                            runner_id: r.id,
                        });
                    }
                    st.retire = excess as u32;
                }
            }
        }

        let mut launched_colab_pools: HashSet<&str> = HashSet::new();
        match obs.colab.as_ref() {
            None => {
                for n in &colab_needs {
                    p.notes.push(format!("pool {}: Colab telemetry unavailable; deferring provisioning", n.pool.name));
                }
            }
            Some(snap) => {
                if snap.balance < colab_cfg.min_compute_units {
                    for n in &colab_needs {
                        p.notes.push(format!(
                            "pool {}: Colab balance {:.2} below min_compute_units {:.2}; deferring provisioning",
                            n.pool.name, snap.balance, colab_cfg.min_compute_units
                        ));
                    }
                } else {
                    // Warm free slots on non-expired owned runtimes, keyed by pool name.
                    let mut warm_free_slots: HashMap<&str, u32> = HashMap::new();
                    for rt in &snap.owned_runtimes {
                        if now.saturating_sub(rt.created_at) < colab_cfg.max_runtime_s {
                            let free = rt.max_workers.saturating_sub(rt.live_workers);
                            *warm_free_slots.entry(rt.pool.as_str()).or_default() += free;
                        }
                    }
                    let mut runtimes_used = snap.owned_runtimes.len() as u32;
                    let throttled_until = [mem.colab_throttled_until, snap.throttled_until]
                        .into_iter()
                        .flatten()
                        .max()
                        .filter(|&u| u > now);

                    while let Some(n) = colab_needs
                        .iter_mut()
                        .filter(|n| n.granted < n.wanted.min(n.room))
                        .filter(|n| {
                            warm_free_slots.get(n.pool.name.as_str()).copied().unwrap_or(0) > 0
                                || (throttled_until.is_none() && runtimes_used < colab_cfg.max_runtimes)
                        })
                        .min_by_key(|n| (n.live + n.granted, mem.last_launch.get(&n.pool.name).copied().unwrap_or(0)))
                    {
                        let pool = n.pool;
                        let free = warm_free_slots.entry(pool.name.as_str()).or_default();
                        if *free > 0 {
                            *free -= 1;
                        } else {
                            runtimes_used += 1;
                            *free += pool.colab_workers_per_runtime().saturating_sub(1);
                        }
                        let name = WorkerName::new(Kind::Colab, &cfg.instance, &pool.name, &new_id());
                        p.actions.push(Action::Launch { pool: pool.name.clone(), kind: Kind::Colab, name });
                        n.granted += 1;
                        p.pools[n.status].launch = n.granted;
                        launched_colab_pools.insert(pool.name.as_str());
                    }

                    for n in &colab_needs {
                        if n.granted > 0 {
                            mem.last_launch.insert(n.pool.name.clone(), now);
                        }
                        if n.granted == n.wanted {
                            continue;
                        }
                        let note = if let Some(until) = throttled_until {
                            format!(
                                "pool {}: {} more wanted, {} fit (Colab allocation circuit breaker active for {} s)",
                                n.pool.name,
                                n.wanted,
                                n.granted,
                                until - now
                            )
                        } else if n.granted < n.room && runtimes_used >= colab_cfg.max_runtimes {
                            format!(
                                "pool {}: {} more wanted, {} fit (Colab max_runtimes {}/{} reached)",
                                n.pool.name, n.wanted, n.granted, runtimes_used, colab_cfg.max_runtimes
                            )
                        } else {
                            format!(
                                "pool {}: {} more wanted, {} fit (pool max {}, {} running, {} not ours)",
                                n.pool.name, n.wanted, n.granted, n.pool.max, n.live, p.pools[n.status].others_of_kind
                            )
                        };
                        p.notes.push(note);
                    }
                }

                // Drain owned Colab runtimes with zero live workers once idle past idle_drain_s
                // or expired past max_runtime_s (never interrupting active workers).
                for rt in &snap.owned_runtimes {
                    if rt.live_workers > 0 {
                        continue;
                    }
                    let expired = now.saturating_sub(rt.created_at) >= colab_cfg.max_runtime_s;
                    let idle_ready = now.saturating_sub(rt.last_active_at) >= colab_cfg.idle_drain_s
                        && !launched_colab_pools.contains(rt.pool.as_str());
                    if expired || idle_ready {
                        p.actions.push(Action::DrainColabRuntime { endpoint: rt.endpoint.clone() });
                    }
                }
            }
        }
    }
    p
}
