//! End-to-end scenarios for the Google Colab CPU overflow backend:
//! local-first scheduling, decoupled runtime reuse & idle drain, fail-closed CCU floor &
//! telemetry, zero-retry throttle circuit breaker, restart adoption, and foreign-session safety.

mod common;

use common::*;
use runnerpoold::controller::{Clock, Outcome};
use runnerpoold::model::Kind;
use runnerpoold::reconcile::{Action, Reason};

const COLAB_OVERFLOW: &str = r#"
[colab]
min_compute_units = 50.0
max_runtimes = 3
idle_drain_s = 120
max_runtime_s = 3600
throttle_cooldown_s = 1800

[[pool]]
name = "cb"
kind = "colab"
label = "runnerpool-exp"
capabilities = ["self-hosted", "linux", "x64"]
max = 6
shape = "standard"
workers_per_runtime = 2
"#;

const COLAB_STANDALONE: &str = r#"
[colab]
min_compute_units = 50.0
max_runtimes = 2
idle_drain_s = 120
max_runtime_s = 600
throttle_cooldown_s = 1800

[[pool]]
name = "cb"
kind = "colab"
label = "runnerpool-colab-exp"
max = 6
shape = "standard"
workers_per_runtime = 2
"#;

fn count_launches(p: &runnerpoold::controller::Pass, kind: Kind) -> usize {
    p.plan.actions.iter().filter(|a| matches!(a, Action::Launch { kind: k, .. } if *k == kind)).count()
}

fn colab_workers(w: &World) -> Vec<String> {
    w.ours().into_iter().filter(|n| n.starts_with("rp-c-p70a-")).collect()
}

fn local_workers(w: &World) -> Vec<String> {
    w.ours().into_iter().filter(|n| n.starts_with("rp-w-p70a-")).collect()
}

#[tokio::test]
async fn local_first_absorbs_demand_and_colab_launches_strictly_for_overflow() {
    let w = World::new().await;
    let mut c = w.controller(COLAB_OVERFLOW);
    c.cfg.pools[0].min_idle = 1; // Local warm idle must NEVER trigger Colab overflow.

    // Empty queue: 1 local warm worker, 0 Colab workers, 0 Colab runtimes.
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Container), 1);
    assert_eq!(count_launches(&p, Kind::Colab), 0);
    assert_eq!(w.host.st().colab_assign_calls, 0);
    let first_local = local_workers(&w).pop().unwrap();
    w.gh.come_online(&first_local);

    // 2 jobs arrive: 1 absorbed by warm local idle + 1 new local launch = 0 overflow!
    w.gh.queue(&["self-hosted", "linux", "x64", LABEL]);
    w.gh.queue(&["self-hosted", "linux", "x64", LABEL]);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Container), 1);
    assert_eq!(count_launches(&p, Kind::Colab), 0, "local absorbs all 2 jobs");
    assert_eq!(w.host.st().colab_assign_calls, 0);

    // Both local workers become busy, then 3 overflow jobs arrive.
    for lw in local_workers(&w) {
        w.gh.come_online(&lw);
        let mut h = w.gh.hub();
        let j = h.jobs.iter_mut().find(|j| j.status == "queued").unwrap();
        j.status = "in_progress".into();
        j.runner = Some(lw.clone());
        let r = h.runners.iter_mut().find(|r| r.name == lw).unwrap();
        r.busy = true;
    }
    for _ in 0..3 {
        w.gh.queue(&["self-hosted", "linux", "x64", LABEL]);
    }
    w.clock.advance(15);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Container), 0, "local pool at max=2");
    assert_eq!(count_launches(&p, Kind::Colab), 3, "exact 3-job overflow goes to Colab");
    assert_eq!(w.host.st().colab_assign_calls, 2, "2 Standard runtimes (2+1 packing) for 3 workers");
    assert_eq!(colab_workers(&w).len(), 3);
}

#[tokio::test]
async fn reusable_runtime_replaces_workers_and_drains_only_when_idle_or_expired() {
    let w = World::new().await;
    w.host.st().colab_max_runtime_s = 600;
    let mut c = w.controller(COLAB_STANDALONE);

    // Wave 1: 2 jobs -> 1 runtime, 2 disposable workers.
    w.gh.queue(&["runnerpool-colab-exp"]);
    w.gh.queue(&["runnerpool-colab-exp"]);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 2);
    assert_eq!(w.host.st().colab_assign_calls, 1, "both workers share 1 runtime");
    let ws = colab_workers(&w);
    for name in &ws {
        w.gh.come_online(name);
        w.gh.assign(name, "runnerpool-colab-exp");
    }

    // Worker 0 completes while Worker 1 keeps running; Job 3 arrives -> reuses same runtime!
    w.gh.hub().runners.retain(|r| r.name != ws[0]);
    w.gh.hub().jobs.iter_mut().find(|j| j.runner.as_deref() == Some(ws[0].as_str())).unwrap().status =
        "completed".into();
    w.host.exit(&ws[0]);
    w.gh.queue(&["runnerpool-colab-exp"]);
    w.clock.advance(30);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 1, "fresh disposable worker replaces exited one");
    assert_eq!(w.host.st().colab_assign_calls, 1, "reused active runtime; zero new assign");
    assert!(w.host.st().colab_drains.is_empty());
    let w3 = colab_workers(&w).into_iter().find(|n| n != &ws[1]).unwrap();
    w.gh.come_online(&w3);
    w.gh.assign(&w3, "runnerpool-colab-exp");

    // Advance past max_runtime_s (600 s) while Worker 1 and Worker 3 are STILL BUSY: must NOT drain!
    w.clock.advance(600);
    let p = c.tick().await;
    assert!(
        !p.plan.actions.iter().any(|a| matches!(a, Action::DrainColabRuntime { .. })),
        "never interrupt an active worker on an expired runtime"
    );

    // Remaining workers finish and exit: expired runtime drains immediately.
    for name in colab_workers(&w) {
        w.gh.hub().runners.retain(|r| r.name != name);
        w.host.exit(&name);
    }
    w.gh.hub().jobs.clear();
    w.clock.advance(15);
    let p = c.tick().await;
    assert!(
        matches!(p.plan.actions.as_slice(), [Action::DrainColabRuntime { .. }]),
        "expired empty runtime drains cleanly: {:?}",
        p.plan.actions
    );
    assert!(w.host.st().colab_runtimes.is_empty());
    assert_eq!(w.host.st().colab_drains.len(), 1);
}

#[tokio::test]
async fn idle_runtime_waits_for_idle_drain_s_then_unassigns() {
    let w = World::new().await;
    let mut c = w.controller(COLAB_STANDALONE);
    w.gh.queue(&["runnerpool-colab-exp"]);
    c.tick().await;
    let name = colab_workers(&w).pop().unwrap();
    w.gh.come_online(&name);
    w.gh.assign(&name, "runnerpool-colab-exp");

    // Job finishes and worker exits at t+20; runtime stays warm during idle_drain_s (120 s).
    w.clock.advance(20);
    c.tick().await; // updates last_active_at = T0 + 20
    w.gh.hub().runners.retain(|r| r.name != name);
    w.gh.hub().jobs.clear();
    w.host.exit(&name);

    w.clock.advance(119);
    let p = c.tick().await;
    assert!(p.plan.actions.is_empty(), "still within idle_drain_s: {:?}", p.plan.actions);
    assert_eq!(w.host.st().colab_runtimes.len(), 1);

    w.clock.advance(1);
    let p = c.tick().await;
    assert!(matches!(p.plan.actions.as_slice(), [Action::DrainColabRuntime { .. }]));
    assert!(w.host.st().colab_runtimes.is_empty());
}

#[tokio::test]
async fn fail_closed_on_unknown_telemetry_and_below_ccu_floor() {
    let w = World::new().await;
    let mut c = w.controller(COLAB_STANDALONE);
    w.gh.queue(&["runnerpool-colab-exp"]);

    // Telemetry failure -> unknown != empty -> 0 launches.
    w.host.st().colab_fail_snapshot = true;
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 0);
    assert!(p.plan.notes.iter().any(|n| n.contains("Colab telemetry unavailable")));

    // Balance below min_compute_units (50.0) -> fail closed -> 0 launches.
    w.host.st().colab_fail_snapshot = false;
    w.host.st().colab_balance = 49.99;
    w.clock.advance(15);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 0);
    assert!(p.plan.notes.iter().any(|n| n.contains("below min_compute_units")));

    // Balance healthy -> launches normally.
    w.host.st().colab_balance = 100.0;
    w.clock.advance(15);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 1);
}

#[tokio::test]
async fn throttle_503_trips_zero_retry_circuit_breaker_and_preserves_warm_slots() {
    let w = World::new().await;
    let mut c = w.controller(COLAB_STANDALONE);

    // 4 jobs queued, assign returns HTTP 503: must make STRICTLY 1 assign call, clean up
    // the unused GitHub registration, skip remaining Colab launches in the pass, and hold off
    // for throttle_cooldown_s (1800 s).
    for _ in 0..4 {
        w.gh.queue(&["runnerpool-colab-exp"]);
    }
    w.host.st().colab_throttle_assign = Some(503);
    let p = c.tick().await;
    assert_eq!(w.host.st().colab_assign_calls, 1, "strictly zero retries on HTTP 503");
    assert!(w.gh.hub().runners.is_empty(), "unused GitHub JIT registration deleted");
    assert!(matches!(p.outcomes.first(), Some(Outcome::Failed(m)) if m.contains("throttled")));
    assert!(p.outcomes[1..].iter().all(|o| matches!(o, Outcome::Skipped(_))));

    // During cooldown, zero new assign attempts.
    w.clock.advance(1799);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 0);
    assert_eq!(w.host.st().colab_assign_calls, 1);
    assert!(p.plan.notes.iter().any(|n| n.contains("circuit breaker active")));

    // Cooldown expires -> allocation resumes.
    w.clock.advance(1);
    w.host.st().colab_throttle_assign = None;
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 4, "4 workers across 2 Standard runtimes");
    assert_eq!(w.host.st().colab_assign_calls, 3, "1 failed + 2 fresh runtimes");

    // If a warm runtime still has a free slot when throttling trips, warm slot placement still works!
    let ws = colab_workers(&w);
    w.gh.hub().runners.retain(|r| r.name != ws[0]);
    w.host.exit(&ws[0]);
    w.gh.queue(&["runnerpool-colab-exp"]);
    c.memory.colab_throttled(w.clock.now(), 1800);
    w.host.st().colab_throttle_assign = Some(503);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 1, "warm runtime slot usable even during assign cooldown");
    assert_eq!(w.host.st().colab_assign_calls, 3, "no new assign called");
}

#[tokio::test]
async fn restart_adopts_colab_runtimes_and_never_touches_foreign_sessions() {
    let w = World::new().await;
    w.host.st().colab_foreign_endpoints.push("m-s-browser-personal".into());
    let mut first = w.controller(COLAB_STANDALONE);
    w.gh.queue(&["runnerpool-colab-exp"]);
    first.tick().await;
    let worker = colab_workers(&w).pop().unwrap();
    let owned_ep = w.host.st().colab_runtimes[0].endpoint.clone();
    drop(first);

    // Restarted controller adopts existing runtime & worker without duplicating.
    let mut second = w.controller(COLAB_STANDALONE);
    w.clock.advance(15);
    let p = second.tick().await;
    assert!(p.plan.actions.is_empty(), "{:?}", p.plan.actions);

    // Worker exits and runtime sits idle past idle_drain_s: drains ONLY owned_ep.
    w.gh.hub().runners.retain(|r| r.name != worker);
    w.gh.hub().jobs.clear();
    w.host.exit(&worker);
    w.clock.advance(150);
    let p = second.tick().await;
    assert_eq!(p.plan.actions, vec![Action::DrainColabRuntime { endpoint: owned_ep.clone() }]);
    assert_eq!(w.host.st().colab_drains, vec![owned_ep]);
    assert_eq!(w.host.st().colab_foreign_endpoints, vec!["m-s-browser-personal"]);
}

#[tokio::test]
async fn colab_worker_cancellation_and_never_online_timeout_clean_up() {
    let w = World::new().await;
    let mut c = w.controller(COLAB_STANDALONE);

    // 1. Stuck worker never comes online -> stopped after register_s and replaced.
    w.gh.queue(&["runnerpool-colab-exp"]);
    c.tick().await;
    let stuck = colab_workers(&w).pop().unwrap();
    w.clock.advance(300);
    let p = c.tick().await;
    assert!(p.plan.actions.iter().any(|a| matches!(
        a,
        Action::Stop { name, reason: Reason::WentOffline, .. } if name.full == stuck
    )));
    assert_eq!(count_launches(&p, Kind::Colab), 1, "replacement launched on existing warm runtime");
    assert_eq!(w.host.st().colab_assign_calls, 1, "reused the same Colab runtime");

    // 2. Replacement comes online, then job is cancelled -> retired after scale_in_idle_s.
    let rep = colab_workers(&w).pop().unwrap();
    w.gh.come_online(&rep);
    w.gh.hub().jobs.clear();
    c.tick().await;
    w.clock.advance(300);
    let p = c.tick().await;
    assert!(matches!(p.plan.actions.as_slice(), [Action::Retire { name, .. }] if name.full == rep));
    assert!(colab_workers(&w).is_empty());
}

#[tokio::test]
async fn dry_run_is_strictly_read_only_for_colab_state() {
    let w = World::new().await;
    let mut c = w.controller(COLAB_STANDALONE);
    c.dry_run = true;
    w.gh.queue(&["runnerpool-colab-exp"]);

    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 1, "dry-run still plans");
    assert!(p.outcomes.is_empty(), "dry-run applies nothing");
    assert_eq!(w.host.st().colab_state_writes, 0, "dry-run must never write Colab state");
    assert_eq!(w.host.st().colab_assign_calls, 0);
}

#[tokio::test]
async fn provider_cooldown_persists_across_controller_restarts() {
    let w = World::new().await;
    let mut first = w.controller(COLAB_STANDALONE);
    w.gh.queue(&["runnerpool-colab-exp"]);
    w.host.st().colab_throttle_assign = Some(503);
    first.tick().await;
    assert_eq!(w.host.st().colab_assign_calls, 1);
    drop(first); // controller restarts with empty in-memory Memory

    let mut second = w.controller(COLAB_STANDALONE);
    w.clock.advance(600);
    let p = second.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 0, "persisted cooldown blocks new assign after restart");
    assert_eq!(w.host.st().colab_assign_calls, 1);
    assert!(p.plan.notes.iter().any(|n| n.contains("circuit breaker active")));

    // After cooldown expires, allocation resumes cleanly.
    w.clock.advance(1200);
    w.host.st().colab_throttle_assign = None;
    let p = second.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 1);
}

#[tokio::test]
async fn reboot_recovery_drains_owned_orphans_without_touching_personal_sessions() {
    let w = World::new().await;
    w.host.st().colab_foreign_endpoints.push("m-s-personal-colab".into());
    let mut before_reboot = w.controller(COLAB_STANDALONE);
    w.gh.queue(&["runnerpool-colab-exp"]);
    before_reboot.tick().await;
    let owned_ep = w.host.st().colab_runtimes[0].endpoint.clone();
    drop(before_reboot);

    // Simulate host reboot: systemd units vanish, queued job cancelled, persistent state survives.
    w.host.st().units.clear();
    w.gh.hub().jobs.clear();
    w.gh.hub().runners.clear();
    w.clock.advance(150);

    let mut after_reboot = w.controller(COLAB_STANDALONE);
    let p = after_reboot.tick().await;
    assert_eq!(p.plan.actions, vec![Action::DrainColabRuntime { endpoint: owned_ep.clone() }]);
    assert_eq!(w.host.st().colab_drains, vec![owned_ep]);
    assert_eq!(w.host.st().colab_foreign_endpoints, vec!["m-s-personal-colab"]);
}

#[tokio::test]
async fn runner_pickup_lag_between_runners_and_jobs_does_not_launch_extra_worker() {
    let w = World::new().await;
    let mut c = w.controller(COLAB_STANDALONE);
    w.gh.queue(&["runnerpool-colab-exp"]);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 1);
    let worker = colab_workers(&w).pop().unwrap();

    // Simulate GitHub's eventual consistency lag at job pickup: /actions/runners already reports
    // the worker as `busy = true`, while /actions/runs/.../jobs still lists the job as `queued`.
    {
        let mut h = w.gh.hub();
        let r = h.runners.iter_mut().find(|r| r.name == worker).unwrap();
        r.status = "online".into();
        r.busy = true;
    }
    w.clock.advance(5);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 0, "busy runner already covers the lagging queued job");
    assert_eq!(colab_workers(&w).len(), 1);

    // A genuinely second queued job arrives while the first is still lagging: launches exactly 1.
    w.gh.queue(&["runnerpool-colab-exp"]);
    w.clock.advance(5);
    let p = c.tick().await;
    assert_eq!(count_launches(&p, Kind::Colab), 1, "only the truly unserved second job gets a worker");
    assert_eq!(colab_workers(&w).len(), 2);
}

#[tokio::test]
async fn post_job_teardown_gets_grace_window_before_reaping() {
    let w = World::new().await;
    let mut c = w.controller(COLAB_STANDALONE);
    w.gh.queue(&["runnerpool-colab-exp"]);
    c.tick().await;
    let worker = colab_workers(&w).pop().unwrap();

    // Worker comes online, picks up the job, and runs past register_s (300 s).
    w.gh.come_online(&worker);
    w.gh.assign(&worker, "runnerpool-colab-exp");
    w.clock.advance(15);
    c.tick().await;
    w.clock.advance(600);
    c.tick().await;

    // Job finishes on GitHub (JIT runner registration removed), while the remote worker unit
    // is still running its final 10-20 s cleanup_user() teardown.
    {
        let mut h = w.gh.hub();
        h.jobs.clear();
        h.runners.clear();
    }
    w.clock.advance(15);
    let p = c.tick().await;
    assert!(
        !p.plan.actions.iter().any(|a| matches!(a, Action::Stop { .. })),
        "finishing worker must get exit grace window instead of immediate Stop: {:?}",
        p.plan.actions
    );
    assert_eq!(p.plan.pools[1].stopping, 1, "counted as stopping, not starting supply");

    // If teardown genuinely hangs past the 60 s grace window, controller reaps it.
    w.clock.advance(65);
    let p = c.tick().await;
    assert!(
        p.plan
            .actions
            .iter()
            .any(|a| matches!(a, Action::Stop { name, reason: Reason::WentOffline, .. } if name.full == worker)),
        "hung post-job worker should be stopped after exit grace: {:?}",
        p.plan.actions
    );
}
