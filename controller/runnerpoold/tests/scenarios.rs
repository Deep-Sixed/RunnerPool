//! End-to-end controller scenarios against the fake GitHub API and the simulated host.

mod common;

use common::*;
use runnerpoold::controller::Outcome;
use runnerpoold::model::UnitState;
use runnerpoold::reconcile::{Action, Reason};

fn launches(p: &runnerpoold::controller::Pass) -> usize {
    p.plan.actions.iter().filter(|a| matches!(a, Action::Launch { .. })).count()
}

#[tokio::test]
async fn one_queued_job_gets_one_worker_across_passes() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);

    let p = c.tick().await;
    assert_eq!(launches(&p), 1);
    assert_eq!(p.outcomes, vec![Outcome::Done]);
    let name = w.ours().pop().unwrap();

    // The job is still queued and the runner not yet online: the starting worker is
    // supply, so later passes start nothing more.
    for _ in 0..4 {
        w.clock.advance(15);
        assert_eq!(launches(&c.tick().await), 0, "no duplicate worker while the first one starts");
    }
    w.gh.come_online(&name);
    assert_eq!(launches(&c.tick().await), 0);
    w.gh.assign(&name, LABEL);
    let p = c.tick().await;
    assert!(p.plan.actions.is_empty(), "busy worker, no queue: nothing to do: {:?}", p.plan.actions);
    assert_eq!(p.plan.pools[0].busy, 1);

    // The ephemeral runner finishes and deregisters itself; the unit exits.
    w.gh.hub().runners.retain(|r| r.name != name);
    w.host.exit(&name);
    w.clock.advance(1000);
    assert!(c.tick().await.plan.actions.is_empty());
    assert_eq!(w.gh.writes(), vec![format!("POST {name}")], "one registration, no deletes");
}

/// A push that replaces a run in progress can leave the new run `pending` with its jobs
/// queued; nothing else would ever start a worker for them.
#[tokio::test]
async fn queued_jobs_of_a_pending_run_get_a_worker() {
    let w = World::new().await;
    let mut c = w.controller("");
    let job = w.gh.queue(&[LABEL]);
    w.gh.hub().pending_runs.push(5000 + job);
    assert_eq!(launches(&c.tick().await), 1);
}

#[tokio::test]
async fn a_pending_run_without_jobs_is_not_demand() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.hub().pending_runs.push(5999);
    assert!(c.tick().await.plan.actions.is_empty());
}

#[tokio::test]
async fn a_run_that_changes_status_during_a_pass_is_counted_once() {
    let w = World::new().await;
    let mut c = w.controller("");
    let job = w.gh.queue(&[LABEL]);
    w.gh.hub().moving_runs.push(5000 + job);
    let p = c.tick().await;
    assert_eq!(p.plan.pools[0].queued, Some(1));
    assert_eq!(launches(&p), 1);
}

#[tokio::test]
async fn the_jit_config_reaches_the_launcher_and_nothing_else() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);
    let p = c.tick().await;
    let name = w.ours().pop().unwrap();
    assert_eq!(w.host.st().secrets[&name], format!("JIT-SECRET-{name}"));
    assert!(!format!("{:?}", p.plan.actions).contains("JIT-SECRET"), "never in actions (they are logged)");
}

#[tokio::test]
async fn jit_registration_contains_pool_label_and_all_configured_capabilities() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&["self-hosted", "linux", "x64", LABEL]);
    let p = c.tick().await;
    assert_eq!(launches(&p), 1);
    let registrations = w.gh.hub().registration_labels.clone();
    assert_eq!(registrations.len(), 1);
    assert_eq!(registrations[0].1, [LABEL, "self-hosted", "linux", "x64"]);
}

#[tokio::test]
async fn a_pool_without_capabilities_registers_only_its_label() {
    let w = World::new().await;
    let mut c = w.controller(
        "[[pool]]\nname = \"bare\"\nkind = \"container\"\nlabel = \"runnerpool-bare\"\nmax = 1\ncpus = 1\nmemory_mib = 1024\n",
    );
    // A job that also asks for default labels cannot use a bare worker: not demand.
    w.gh.queue(&["self-hosted", "linux", "x64", "runnerpool-bare"]);
    assert_eq!(launches(&c.tick().await), 0);
    w.gh.queue(&["runnerpool-bare"]);
    assert_eq!(launches(&c.tick().await), 1);
    let registrations = w.gh.hub().registration_labels.clone();
    assert_eq!(registrations.len(), 1);
    assert_eq!(registrations[0].1, ["runnerpool-bare"]);
}

#[tokio::test]
async fn pool_max_counts_workers_the_controller_does_not_own() {
    let w = World::new().await;
    let mut c = w.controller("");
    for _ in 0..5 {
        w.gh.queue(&[LABEL]);
    }
    // A worker from `runnerpool spawn`: not ours, but it holds a slot.
    w.host.add_unit("rp-w-061134-1234", UnitState::Running);
    let p = c.tick().await;
    assert_eq!(launches(&p), 1, "max 2 minus the foreign worker");
    assert_eq!(p.plan.pools[0].others_of_kind, 1);
    assert!(p.plan.notes.iter().any(|n| n.contains("5 more wanted, 1 fit")), "{:?}", p.plan.notes);
    w.clock.advance(15);
    assert_eq!(launches(&c.tick().await), 0, "at the cap");
}

#[tokio::test]
async fn the_budget_is_shared_across_pools_and_kinds() {
    let w = World::new().await;
    let vm = r#"
[[pool]]
name = "vm"
kind = "vm"
label = "runnerpool-vm"
max = 2
cpus = 3
memory_mib = 4224
"#;
    let mut c = w.controller(vm);
    for _ in 0..2 {
        w.gh.queue(&[LABEL]);
        w.gh.queue(&[VM_LABEL]);
    }
    // 6 CPUs in all, 3 per worker: two workers fit, whatever their pools' own max.
    let p = c.tick().await;
    assert_eq!(launches(&p), 2);
    let ct = w.ours().iter().filter(|n| n.starts_with("rp-w-")).count();
    assert_eq!(ct, 1, "one each: neither pool takes the whole budget");
    assert!(p.plan.notes.iter().any(|n| n.starts_with("pool vm: 2 more wanted, 1 fit")), "{:?}", p.plan.notes);
}

#[tokio::test]
async fn a_worker_that_never_comes_online_is_stopped_and_replaced() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);
    c.tick().await;
    let stuck = w.ours().pop().unwrap();
    let stuck_id = w.gh.runner(&stuck).unwrap().id;

    w.clock.advance(299);
    assert!(c.tick().await.plan.actions.is_empty(), "within register_s: still starting");
    w.clock.advance(1);
    let p = c.tick().await;
    assert!(p.plan.actions.contains(&Action::Stop {
        name: runnerpoold::model::WorkerName::parse(&stuck).unwrap(),
        repo: "o/r".into(),
        runner_id: Some(stuck_id),
        reason: Reason::WentOffline,
    }));
    assert_eq!(launches(&p), 1, "the job still needs a worker");
    assert!(w.gh.runner(&stuck).is_none(), "registration deleted");
    assert!(!w.host.names().contains(&stuck), "unit stopped");
    assert_eq!(w.ours().len(), 1, "one replacement");
}

#[tokio::test]
async fn registration_timeout_does_not_stop_a_runner_that_became_busy() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);
    c.tick().await;
    let name = w.ours().pop().unwrap();
    w.clock.advance(300);
    w.gh.hub().busy_on_delete.push(name.clone());
    let p = c.tick().await;
    assert!(matches!(p.outcomes.first(), Some(Outcome::Skipped(_))));
    assert!(w.host.st().stops.is_empty(), "busy refusal prevents stopping the unit");
    assert!(w.host.names().contains(&name));
}

#[tokio::test]
async fn a_unit_with_no_registration_at_all_is_stopped_after_the_timeout() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.host.add_unit("rp-w-p70a-ct-aaaaaaaa", UnitState::Running);
    w.clock.advance(300);
    let p = c.tick().await;
    assert!(matches!(p.plan.actions.as_slice(), [Action::Stop { runner_id: None, reason: Reason::NeverOnline, .. }]));
    assert!(w.ours().is_empty());
}

#[tokio::test]
async fn a_unit_running_a_job_is_kept_even_if_its_registration_is_missing() {
    let w = World::new().await;
    let mut c = w.controller("");
    let name = "rp-w-p70a-ct-bbbbbbbb";
    w.host.add_unit(name, UnitState::Running);
    // GitHub reports a job running on the worker, but its runner list omits it.
    let id = w.gh.queue(&[LABEL]);
    {
        let mut h = w.gh.hub();
        let j = h.jobs.iter_mut().find(|j| j.id == id).unwrap();
        j.status = "in_progress".into();
        j.runner = Some(name.into());
    }
    w.clock.advance(300);
    let p = c.tick().await;
    assert!(!p.plan.actions.iter().any(|a| matches!(a, Action::Stop { .. })), "{:?}", p.plan.actions);
    assert_eq!(p.plan.pools[0].busy, 1, "counted as busy, not as supply");
    assert!(w.host.st().stops.is_empty());

    // The job list cannot be read: unknown is not empty, so the worker is still kept.
    w.gh.hub().fail_jobs = true;
    w.clock.advance(15);
    let p = c.tick().await;
    assert!(!p.plan.actions.iter().any(|a| matches!(a, Action::Stop { .. })), "{:?}", p.plan.actions);

    // The job finishes; the worker, still unregistered, is now stopped.
    w.gh.hub().fail_jobs = false;
    w.gh.hub().jobs.iter_mut().for_each(|j| j.status = "completed".into());
    w.clock.advance(15);
    let p = c.tick().await;
    assert!(matches!(p.plan.actions.as_slice(), [Action::Stop { runner_id: None, reason: Reason::NeverOnline, .. }]));
}

#[tokio::test]
async fn a_restarted_controller_adopts_workers_and_does_not_duplicate() {
    let w = World::new().await;
    let mut first = w.controller("");
    w.gh.queue(&[LABEL]);
    w.gh.queue(&[LABEL]);
    assert_eq!(launches(&first.tick().await), 2);
    let names = w.ours();
    w.gh.come_online(&names[0]);
    w.gh.assign(&names[0], LABEL);
    drop(first); // crash

    let mut second = w.controller("");
    w.clock.advance(15);
    let p = second.tick().await;
    assert!(p.plan.actions.is_empty(), "{:?}", p.plan.actions);
    assert_eq!((p.plan.pools[0].busy, p.plan.pools[0].starting), (1, 1));
    // And it still enforces timeouts on what it adopted.
    w.clock.advance(300);
    let p = second.tick().await;
    assert!(p.plan.actions.iter().any(|a| matches!(a, Action::Stop { name, .. } if name.full == names[1])));
}

#[tokio::test]
async fn a_crash_between_registering_and_launching_leaves_nothing_behind() {
    let w = World::new().await;
    // The previous controller registered this runner and died before starting its unit.
    let id = w.gh.add_runner("rp-w-p70a-ct-deadbeef", "offline", false);
    let mut c = w.controller("");
    let p = c.tick().await;
    assert_eq!(
        p.plan.actions,
        vec![Action::Deregister { name: "rp-w-p70a-ct-deadbeef".into(), repo: "o/r".into(), runner_id: id }]
    );
    assert!(w.gh.runner("rp-w-p70a-ct-deadbeef").is_none());
}

#[tokio::test]
async fn a_busy_registration_without_a_worker_is_left_alone() {
    let w = World::new().await;
    w.gh.add_runner("rp-w-p70a-ct-cafecafe", "online", true);
    let mut c = w.controller("");
    let p = c.tick().await;
    assert!(p.plan.actions.is_empty());
    assert!(p.plan.notes.iter().any(|n| n.contains("busy on GitHub with no local worker")));
}

#[tokio::test]
async fn only_owned_workers_and_registrations_are_touched() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.host.add_unit("rp-w-061134-1234", UnitState::Running); // runnerpool spawn
    w.host.add_unit("rp-v-p70b-vm-bbbbbbbb", UnitState::Running); // another controller
    w.host.add_unit("rp-w-061200-9", UnitState::Failed);
    w.gh.add_runner("omnilink-prod-1", "offline", false); // production runner
    w.gh.add_runner("rp-w-p70b-ct-bbbbbbbb", "offline", false); // another controller's
    w.gh.add_runner("rp-w-070000-1", "offline", false); // runnerpool spawn's
    w.clock.advance(100_000);
    let p = c.tick().await;
    assert!(p.plan.actions.is_empty(), "{:?}", p.plan.actions);
    assert!(w.gh.writes().is_empty());
    assert_eq!(w.host.names().len(), 3);
}

#[tokio::test]
async fn an_incomplete_runner_list_defers_every_destructive_action() {
    let w = World::new().await;
    let mut c = w.controller("");
    // 150 registrations: two pages. Our stale registration and stuck unit are both present.
    for i in 0..149 {
        w.gh.add_runner(&format!("omnilink-prod-{i}"), "online", false);
    }
    let stale = w.gh.add_runner("rp-w-p70a-ct-0000aaaa", "offline", false);
    w.host.add_unit("rp-w-p70a-ct-1111bbbb", UnitState::Running);
    w.host.add_unit("rp-w-p70a-ct-2222cccc", UnitState::Failed);
    w.gh.queue(&[LABEL]);
    w.clock.advance(10_000);

    w.gh.hub().fail_runners_page = Some(2);
    let p = c.tick().await;
    assert_eq!(
        p.plan.actions.iter().map(|a| matches!(a, Action::ResetFailed { .. })).collect::<Vec<_>>(),
        vec![true],
        "only the local failed-unit record is cleared: {:?}",
        p.plan.actions
    );
    assert!(p.plan.notes.iter().any(|n| n.contains("runner list unknown")));
    assert!(w.gh.writes().is_empty(), "no registration, no delete");

    // The full list reads fine on the next pass: now the cleanup and the launch happen.
    w.gh.hub().fail_runners_page = None;
    let p = c.tick().await;
    assert!(p.plan.actions.contains(&Action::Deregister {
        name: "rp-w-p70a-ct-0000aaaa".into(),
        repo: "o/r".into(),
        runner_id: stale
    }));
    assert!(
        p.plan.actions.iter().any(|a| matches!(a, Action::Stop { name, .. } if name.full == "rp-w-p70a-ct-1111bbbb"))
    );
    assert_eq!(launches(&p), 1);
}

#[tokio::test]
async fn unknown_demand_holds_scaling_but_not_cleanup() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);
    w.host.add_unit("rp-w-p70a-ct-1111bbbb", UnitState::Running);
    // Registered but offline: its stop deletes the registration first, which GitHub refuses
    // for a busy runner, so it needs no job list. (An unregistered worker is kept instead.)
    w.gh.add_runner("rp-w-p70a-ct-1111bbbb", "offline", false);
    w.gh.hub().fail_jobs = true;
    w.clock.advance(300);
    let p = c.tick().await;
    assert_eq!(p.plan.pools[0].queued, None);
    assert_eq!(launches(&p), 0, "no launch on unknown demand");
    assert!(matches!(p.plan.actions.as_slice(), [Action::Stop { .. }]), "timeouts still apply: {:?}", p.plan.actions);
}

#[tokio::test]
async fn an_unknown_unit_list_changes_nothing() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);
    w.gh.add_runner("rp-w-p70a-ct-0000aaaa", "offline", false);
    w.host.st().fail_list = true;
    let p = c.tick().await;
    assert!(p.plan.actions.is_empty());
    assert!(w.gh.writes().is_empty());
}

#[tokio::test]
async fn idle_workers_are_deregistered_before_they_are_stopped() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);
    c.tick().await;
    let name = w.ours().pop().unwrap();
    w.gh.come_online(&name);
    // The job is cancelled before it starts: demand gone, an idle worker remains.
    w.gh.hub().jobs.clear();
    w.clock.advance(299);
    assert!(c.tick().await.plan.actions.is_empty(), "not yet quiet for scale_in_idle_s");
    w.clock.advance(1);
    let p = c.tick().await;
    assert!(matches!(p.plan.actions.as_slice(), [Action::Retire { .. }]));
    let writes = w.gh.writes();
    assert!(writes.last().unwrap().starts_with("DELETE "), "deregistered: {writes:?}");
    assert!(w.ours().is_empty(), "then stopped");
}

#[tokio::test]
async fn a_worker_that_takes_a_job_while_being_retired_is_kept() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);
    c.tick().await;
    let name = w.ours().pop().unwrap();
    w.gh.come_online(&name);
    w.gh.hub().jobs.clear();
    w.clock.advance(300);
    // GitHub hands it a job between the observation and the delete: the delete is refused.
    w.gh.hub().busy_on_delete.push(name.clone());
    let p = c.tick().await;
    assert!(matches!(p.outcomes.as_slice(), [Outcome::Skipped(_)]));
    assert_eq!(w.ours(), vec![name.clone()], "not stopped");
    assert!(w.host.st().stops.is_empty());
}

#[tokio::test]
async fn min_idle_keeps_warm_workers() {
    let w = World::new().await;
    let mut c = w.controller("");
    c.cfg.pools[0].min_idle = 1;
    assert_eq!(launches(&c.tick().await), 1);
    let name = w.ours().pop().unwrap();
    w.gh.come_online(&name);
    w.clock.advance(3000);
    assert!(c.tick().await.plan.actions.is_empty(), "the warm worker is kept");
    // Idle warm workers are not terminated based on worker age.
    w.clock.advance(600);
    let p = c.tick().await;
    assert!(p.plan.actions.is_empty());
}

#[tokio::test]
async fn a_job_past_max_job_s_is_stopped() {
    let w = World::new().await;
    let mut c = w.controller("");
    c.cfg.timeouts.max_job_s = Some(3600);
    c.cfg.timeouts.force_max_job = true;
    w.gh.queue(&[LABEL]);
    c.tick().await;
    let name = w.ours().pop().unwrap();
    w.gh.come_online(&name);
    w.gh.assign(&name, LABEL);
    w.clock.advance(3599);
    assert!(c.tick().await.plan.actions.is_empty());
    w.clock.advance(1);
    let p = c.tick().await;
    assert!(
        matches!(p.plan.actions.as_slice(), [Action::Stop { reason: Reason::MaxJobTime, .. }]),
        "{:?}",
        p.plan.actions
    );
    assert!(w.ours().is_empty());
    // GitHub still says busy until it notices; the registration is deleted once it does.
    assert!(w.gh.runner(&name).is_some());
    {
        let mut h = w.gh.hub();
        let r = h.runners.iter_mut().find(|r| r.name == name).unwrap();
        r.busy = false;
        r.status = "offline".into();
    }
    w.clock.advance(15);
    let p = c.tick().await;
    assert!(p.plan.actions.iter().any(|a| matches!(a, Action::Deregister { name: n, .. } if *n == name)));
}

#[tokio::test]
async fn max_job_duration_uses_job_start_not_worker_start() {
    let w = World::new().await;
    let mut c = w.controller("");
    c.cfg.timeouts.max_job_s = Some(3600);
    c.cfg.timeouts.force_max_job = true;
    w.gh.queue(&[LABEL]);
    c.tick().await;
    let name = w.ours().pop().unwrap();
    w.gh.come_online(&name);
    w.clock.advance(7200);
    w.gh.queue(&[LABEL]);
    w.gh.assign_at(&name, LABEL, w.clock.0.load(std::sync::atomic::Ordering::SeqCst));
    let p = c.tick().await;
    assert!(p.plan.actions.iter().all(|a| !matches!(a, Action::Stop { reason: Reason::MaxJobTime, .. })));
    assert!(w.host.names().contains(&name));
}

#[tokio::test]
async fn vm_memory_admission_defers_and_resumes_without_stopping_workers() {
    let w = World::new().await;
    let vm = r#"
[[pool]]
name = "vm"
kind = "vm"
label = "runnerpool-vm"
max = 2
cpus = 3
memory_mib = 4224
"#;
    let mut c = w.controller(vm);
    w.gh.queue(&[VM_LABEL]);
    w.gh.queue(&[VM_LABEL]);
    w.host.st().vm_memory = Some(runnerpoold::backend::VmMemorySnapshot {
        linux_available_bytes: 9 * 1024 * 1024 * 1024,
        windows_available_bytes: None,
        cgroup_used_bytes: 0,
        cgroup_count: 0,
    });
    let p = c.tick().await;
    assert_eq!(launches(&p), 1, "reserve leaves room for exactly one VM");
    assert!(p.plan.notes.iter().any(|n| n.contains("memory admission allows 1 of 2")));
    let name = w.ours().into_iter().find(|n| n.starts_with("rp-v-")).unwrap();
    w.host.st().vm_memory = Some(runnerpoold::backend::VmMemorySnapshot {
        linux_available_bytes: 16 * 1024 * 1024 * 1024,
        windows_available_bytes: None,
        cgroup_used_bytes: 0,
        cgroup_count: 1,
    });
    w.clock.advance(15);
    assert_eq!(launches(&c.tick().await), 1, "capacity return starts one replacement");
    assert!(w.host.st().stops.is_empty(), "memory admission never stops a running worker");
    assert!(w.host.names().contains(&name));
}

#[tokio::test]
async fn unavailable_vm_memory_telemetry_defers_new_workers() {
    let w = World::new().await;
    let vm = r#"
[[pool]]
name = "vm"
kind = "vm"
label = "runnerpool-vm"
max = 2
cpus = 3
memory_mib = 4224
"#;
    let mut c = w.controller(vm);
    w.gh.queue(&[VM_LABEL]);
    w.host.st().vm_memory = None;
    let p = c.tick().await;
    assert_eq!(launches(&p), 0);
    assert!(p.plan.notes.iter().any(|n| n.contains("telemetry unavailable")));
}

#[tokio::test]
async fn failed_launches_delete_the_registration_and_back_off() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);
    w.host.st().fail_launch = true;
    let p = c.tick().await;
    assert!(matches!(p.outcomes.as_slice(), [Outcome::Failed(_)]));
    assert!(w.gh.hub().runners.is_empty(), "registration removed after the failed launch");
    w.clock.advance(14);
    let p = c.tick().await;
    assert_eq!(launches(&p), 0, "backing off");
    assert!(p.plan.notes.iter().any(|n| n.contains("1 failed launches")));
    w.clock.advance(1);
    w.host.st().fail_launch = false;
    assert_eq!(launches(&c.tick().await), 1, "retried after 15 s");
    assert_eq!(w.ours().len(), 1);
}

#[tokio::test]
async fn failed_registrations_back_off_too() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&[LABEL]);
    w.gh.hub().fail_register = true;
    assert!(matches!(c.tick().await.outcomes.as_slice(), [Outcome::Failed(_)]));
    assert!(w.ours().is_empty());
    w.clock.advance(5);
    assert_eq!(launches(&c.tick().await), 0);
}

#[tokio::test]
async fn jobs_asking_for_more_than_the_pool_label_are_not_demand() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.gh.queue(&["self-hosted", "linux", "x64", LABEL]);
    w.gh.queue(&["self-hosted", "linux", "x64", LABEL, "gpu"]);
    w.gh.queue(&["ubuntu-latest"]);
    let p = c.tick().await;
    assert_eq!(p.plan.pools[0].queued, Some(1));
    assert_eq!(launches(&p), 1);
}

#[tokio::test]
async fn dry_run_changes_nothing() {
    let w = World::new().await;
    let mut c = w.controller("");
    c.dry_run = true;
    w.gh.queue(&[LABEL]);
    w.gh.add_runner("rp-w-p70a-ct-0000aaaa", "offline", false);
    let p = c.tick().await;
    assert_eq!(p.plan.actions.len(), 2, "it plans a deregistration and a launch");
    assert!(p.outcomes.is_empty());
    assert!(w.gh.writes().is_empty());
    assert!(w.host.names().is_empty());
}

#[tokio::test]
async fn failed_units_of_ours_are_cleared_and_their_registrations_deleted() {
    let w = World::new().await;
    let mut c = w.controller("");
    w.host.add_unit("rp-w-p70a-ct-2222cccc", UnitState::Failed);
    let id = w.gh.add_runner("rp-w-p70a-ct-2222cccc", "offline", false);
    let p = c.tick().await;
    assert_eq!(p.plan.actions.len(), 2, "{:?}", p.plan.actions);
    assert!(w.host.names().is_empty());
    assert!(w.gh.runner("rp-w-p70a-ct-2222cccc").is_none());
    assert!(w.gh.writes().contains(&format!("DELETE {id}")));
}
