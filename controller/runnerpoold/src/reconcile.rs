//! Reconciliation: from one observation of the host and GitHub to a list of actions.
//!
//! [`plan`] is a pure function. It keeps nothing about workers between passes except the
//! small [`Memory`] below, which only makes it more conservative; everything else is rebuilt
//! from what systemd and GitHub report, so a restarted controller picks up where the last
//! one stopped. The rules:
//!
//! * **Unknown is not empty.** If the unit list is unknown, nothing happens. If the runner
//!   list is unknown, nothing is started, stopped or deregistered. If a pool's demand is
//!   unknown, that pool neither grows nor shrinks.
//! * **Starting workers are supply.** A worker whose runner is not online yet still counts
//!   against queued jobs, so a job seen on several passes gets one worker, not several.
//! * **Caps count every worker.** Pool limits and the host budget include workers this
//!   controller does not own (for example ones started with `runnerpool spawn`).
//! * **Only owned workers are touched**: those whose name carries this controller's
//!   instance id.
//! * **Idle workers are deregistered before they are stopped**, so a job cannot be handed
//!   to a worker that is being retired (GitHub refuses to delete a busy runner).

use std::collections::{HashMap, HashSet};

use crate::config::{Config, Pool};
use crate::forge::job_matches;
use crate::model::{GhRunner, Kind, Unit, UnitState, WorkerName, new_id};

/// One pass's view of the world. `None` means unknown (the read failed or was incomplete).
#[derive(Debug, Clone, Default)]
pub struct Observation {
    pub now: u64,
    pub units: Option<Vec<Unit>>,
    pub runners: Option<Vec<GhRunner>>,
    /// Label sets of the queued jobs.
    pub queued: Option<Vec<Vec<String>>>,
}

/// What the controller remembers between passes. Losing it (a restart) only delays
/// scale-in and timeouts; it never causes a wrong stop.
#[derive(Debug, Default)]
pub struct Memory {
    /// When each pool last had queued jobs or busy workers. Starts at the first pass.
    pub last_demand: HashMap<String, u64>,
    /// When a unit with no start time from systemd was first seen.
    pub first_seen: HashMap<String, u64>,
    /// Consecutive failed launches per pool, and the time before which the pool waits.
    pub failures: HashMap<String, (u32, u64)>,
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Register a runner and start a worker for it.
    Launch { pool: String, kind: Kind, label: String, name: WorkerName },
    /// Stop a worker (timeout), then delete its registration unless GitHub says it is busy.
    Stop { name: WorkerName, runner_id: Option<u64>, reason: Reason },
    /// Scale in: delete the idle worker's registration first, and stop it only if that worked.
    Retire { name: WorkerName, runner_id: u64 },
    /// Delete a registration that has no local worker.
    Deregister { name: String, runner_id: u64 },
    /// Clear a failed unit's record.
    ResetFailed { name: WorkerName },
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
    /// Being stopped this pass.
    Doomed,
}

struct Worker<'a> {
    unit: &'a Unit,
    pool: Option<&'a Pool>,
    phase: Phase,
    age: u64,
    runner: Option<&'a GhRunner>,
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
    let mut cpus_used: u64 = 0;
    let mut mem_used: u64 = 0;
    let mut of_kind: HashMap<Kind, u32> = HashMap::new();
    for u in &live {
        let (c, m) = match u.name.owned_pool(&cfg.instance).and_then(|n| cfg.pool(n)) {
            Some(pool) if pool.kind == u.name.kind => (pool.cpus, pool.memory_mib),
            _ => cfg.foreign_size(u.name.kind),
        };
        cpus_used += c as u64;
        mem_used += m;
        *of_kind.entry(u.name.kind).or_default() += 1;
    }

    let Some(runners) = obs.runners.as_ref() else {
        p.notes.push("runner list unknown: no launches, stops or deregistrations this pass".into());
        return p;
    };
    let by_name: HashMap<&str, &GhRunner> = runners.iter().map(|r| (r.name.as_str(), r)).collect();
    let t = cfg.timeouts;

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
            (_, Some(r)) if r.busy => Phase::Busy,
            (_, Some(r)) if r.online() => Phase::Idle,
            _ => Phase::Starting,
        };
        let reason = match phase {
            Phase::Busy | Phase::Idle if age >= t.max_job_s => Some(Reason::MaxJobTime),
            Phase::Starting if age >= t.register_s => {
                Some(if runner.is_some() { Reason::WentOffline } else { Reason::NeverOnline })
            }
            _ => None,
        };
        if let Some(reason) = reason {
            phase = Phase::Doomed;
            p.actions.push(Action::Stop { name: u.name.clone(), runner_id: runner.map(|r| r.id), reason });
        }
        workers.push(Worker { unit: u, pool, phase, age, runner });
    }

    // Registrations of ours with no live worker: delete, unless busy (GitHub would refuse;
    // it goes offline and is deleted on a later pass).
    let live_names: HashSet<&str> = live.iter().map(|u| u.name.full.as_str()).collect();
    for r in runners {
        let ours = WorkerName::parse(&r.name).is_some_and(|n| n.owned_pool(&cfg.instance).is_some());
        if !ours || live_names.contains(r.name.as_str()) {
            continue;
        }
        if r.busy {
            p.notes.push(format!("{} is busy on GitHub with no local worker; left until it goes offline", r.name));
        } else {
            p.actions.push(Action::Deregister { name: r.name.clone(), runner_id: r.id });
        }
    }

    // Per pool: grow to demand, or shrink after a quiet period.
    for pool in &cfg.pools {
        let mine: Vec<&Worker> = workers.iter().filter(|w| w.pool.is_some_and(|pl| pl.name == pool.name)).collect();
        let count = |ph: Phase| mine.iter().filter(|w| w.phase == ph).count() as u32;
        let queued = obs.queued.as_ref().map(|q| q.iter().filter(|l| job_matches(l, &pool.label)).count() as u32);
        let mut st = PoolStatus {
            pool: pool.name.clone(),
            queued,
            starting: count(Phase::Starting),
            idle: count(Phase::Idle),
            busy: count(Phase::Busy),
            stopping: count(Phase::Stopping) + count(Phase::Doomed),
            others_of_kind: of_kind.get(&pool.kind).copied().unwrap_or(0) - mine.len() as u32,
            ..Default::default()
        };
        let Some(queued) = queued else {
            p.notes.push(format!("pool {}: queued jobs unknown; not scaling", pool.name));
            p.pools.push(st);
            continue;
        };
        if queued > 0 || st.busy > 0 {
            mem.last_demand.insert(pool.name.clone(), now);
        }
        let want = queued + pool.min_idle;
        let supply = st.starting + st.idle;
        if want > supply {
            if let Some(&(n, until)) = mem.failures.get(&pool.name).filter(|f| f.1 > now) {
                p.notes.push(format!("pool {}: {n} failed launches; waiting {} s", pool.name, until - now));
            } else {
                let used = of_kind.entry(pool.kind).or_default();
                let room_pool = pool.max.saturating_sub(*used);
                let room_cpu = (cfg.budget.cpus as u64).saturating_sub(cpus_used) / pool.cpus as u64;
                let room_mem = cfg.budget.memory_mib.saturating_sub(mem_used) / pool.memory_mib;
                let n = (want - supply).min(room_pool).min(room_cpu.min(room_mem) as u32);
                if n < want - supply {
                    p.notes.push(format!(
                        "pool {}: {} more wanted, {n} fit (pool max {}, {} of kind running, budget {}/{} cpus {}/{} MiB used)",
                        pool.name,
                        want - supply,
                        pool.max,
                        *used,
                        cpus_used,
                        cfg.budget.cpus,
                        mem_used,
                        cfg.budget.memory_mib
                    ));
                }
                for _ in 0..n {
                    let name = WorkerName::new(pool.kind, &cfg.instance, &pool.name, &new_id());
                    p.actions.push(Action::Launch {
                        pool: pool.name.clone(),
                        kind: pool.kind,
                        label: pool.label.clone(),
                        name,
                    });
                    *used += 1;
                    cpus_used += pool.cpus as u64;
                    mem_used += pool.memory_mib;
                }
                st.launch = n;
            }
        } else if supply > want && st.idle > 0 {
            let quiet = now.saturating_sub(mem.last_demand[&pool.name]);
            if quiet >= t.scale_in_idle_s {
                let excess = (supply - want).min(st.idle) as usize;
                let mut idle: Vec<&&Worker> = mine.iter().filter(|w| w.phase == Phase::Idle).collect();
                idle.sort_by_key(|w| std::cmp::Reverse(w.age)); // oldest first
                for w in idle.into_iter().take(excess) {
                    let runner_id = w.runner.expect("idle workers have a runner").id;
                    p.actions.push(Action::Retire { name: w.unit.name.clone(), runner_id });
                }
                st.retire = excess as u32;
            }
        }
        p.pools.push(st);
    }
    p
}
