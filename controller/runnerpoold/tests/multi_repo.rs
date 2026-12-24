//! One controller serving several repositories under one host budget. Each repository is its
//! own fake GitHub server, so a call sent to the wrong one is visible.

mod common;

use common::*;
use runnerpoold::model::UnitState;
use runnerpoold::reconcile::{Action, Reason};

/// Workers of `pool` on the host.
fn of(w: &World, pool: &str) -> Vec<String> {
    let prefix = format!("rp-w-p70a-{pool}-");
    w.ours().into_iter().filter(|n| n.starts_with(&prefix)).collect()
}

/// The worker takes a job, finishes it and is gone.
fn finish(w: &World, gh: &FakeGitHub, name: &str) {
    let mut h = gh.hub();
    let i = h.jobs.iter().position(|j| j.status == "queued").expect("a queued job");
    h.jobs.remove(i);
    h.runners.retain(|r| r.name != name);
    w.host.exit(name);
}

#[tokio::test]
async fn each_repository_gets_its_own_workers_registrations_and_deletes() {
    let w = World::new().await;
    let (gh2, url2) = FakeGitHub::start().await;
    let mut c = w.multi(6, &[("one", "o/one", &w.url, 2), ("two", "o/two", &url2, 2)]);
    gh2.queue(&[LABEL]);
    c.tick().await;
    // Same label in both repositories, but only the second has a job.
    assert!(of(&w, "one").is_empty());
    let name = of(&w, "two").pop().unwrap();
    assert_eq!(gh2.writes(), vec![format!("POST {name}")]);
    assert_eq!(w.host.st().launch_repos[&name], "o/two");

    // Cancelled before pickup: retired through its own repository.
    gh2.come_online(&name);
    gh2.hub().jobs.clear();
    let id = gh2.runner(&name).unwrap().id;
    c.tick().await;
    w.clock.advance(300);
    let p = c.tick().await;
    assert!(matches!(p.plan.actions.as_slice(), [Action::Retire { repo, .. }] if repo == "o/two"));
    assert_eq!(gh2.writes().last().unwrap(), &format!("DELETE {id}"));
    assert!(w.ours().is_empty());
    assert!(w.gh.writes().is_empty(), "the other repository was never written to");
}

#[tokio::test]
async fn a_pool_max_does_not_count_other_repositories_workers() {
    let w = World::new().await;
    let (gh2, url2) = FakeGitHub::start().await;
    let mut c = w.multi(12, &[("one", "o/one", &w.url, 1), ("two", "o/two", &url2, 1)]);
    w.gh.queue(&[LABEL]);
    c.tick().await;
    gh2.queue(&[LABEL]);
    gh2.queue(&[LABEL]);
    w.clock.advance(15);
    let p = c.tick().await;
    assert_eq!((of(&w, "one").len(), of(&w, "two").len()), (1, 1));
    assert!(p.plan.pools.iter().all(|s| s.others_of_kind == 0));
    // A worker of no configured pool does count against every pool.
    w.host.add_unit("rp-w-061134-1234", UnitState::Running);
    for n in of(&w, "one") {
        finish(&w, &w.gh, &n);
    }
    w.gh.queue(&[LABEL]);
    w.clock.advance(15);
    c.tick().await;
    assert!(of(&w, "one").is_empty());
}

#[tokio::test]
async fn a_busy_repository_cannot_starve_another() {
    let w = World::new().await;
    let (gh2, url2) = FakeGitHub::start().await;
    // Room for one worker in all, and the first pool always has more jobs.
    let mut c = w.multi(3, &[("one", "o/one", &w.url, 2), ("two", "o/two", &url2, 2)]);
    for _ in 0..6 {
        w.gh.queue(&[LABEL]);
    }
    gh2.queue(&[LABEL]);
    gh2.queue(&[LABEL]);
    let mut order = Vec::new();
    for _ in 0..5 {
        c.tick().await;
        assert_eq!(w.ours().len(), 1, "the budget holds one worker");
        let name = w.ours().pop().unwrap();
        let first = !of(&w, "one").is_empty();
        order.push(if first { "one" } else { "two" });
        finish(&w, if first { &w.gh } else { &gh2 }, &name);
        w.clock.advance(15);
    }
    assert_eq!(order, ["one", "two", "one", "two", "one"], "in turn, then all to the one still waiting");
}

#[tokio::test]
async fn the_budget_goes_to_whoever_needs_it() {
    let w = World::new().await;
    let (_gh2, url2) = FakeGitHub::start().await;
    let mut c = w.multi(6, &[("one", "o/one", &w.url, 2), ("two", "o/two", &url2, 2)]);
    w.gh.queue(&[LABEL]);
    w.gh.queue(&[LABEL]);
    c.tick().await;
    assert_eq!(of(&w, "one").len(), 2, "an idle repository reserves nothing");
}

#[tokio::test]
async fn an_outage_in_one_repository_does_not_hold_back_the_other() {
    let w = World::new().await;
    let (gh2, url2) = FakeGitHub::start().await;
    let mut c = w.multi(6, &[("one", "o/one", &w.url, 2), ("two", "o/two", &url2, 2)]);
    w.gh.queue(&[LABEL]);
    c.tick().await;
    let kept = of(&w, "one").pop().unwrap();
    let orphan = w.gh.add_runner("rp-w-p70a-one-0000aaaa", "offline", false);

    // Long past register_s, but nothing about this repository is known.
    w.gh.hub().fail_runners_page = Some(1);
    w.gh.hub().fail_jobs = true;
    for _ in 0..3 {
        gh2.queue(&[LABEL]);
    }
    w.clock.advance(1000);
    let p = c.tick().await;
    assert_eq!(of(&w, "one"), std::slice::from_ref(&kept), "kept while unknown");
    assert_eq!(of(&w, "two").len(), 1, "and it still holds its share of the budget");
    assert!(p.plan.notes.iter().any(|n| n.starts_with("o/one: runner list unknown")), "{:?}", p.plan.notes);
    assert_eq!(p.plan.pools[0].starting, 0, "not counted as anything");

    w.gh.hub().fail_runners_page = None;
    w.gh.hub().fail_jobs = false;
    let p = c.tick().await;
    assert!(
        p.plan
            .actions
            .iter()
            .any(|a| matches!(a, Action::Stop { name, repo, reason: Reason::WentOffline, .. } if name.full == kept && repo == "o/one"))
    );
    assert!(p.plan.actions.contains(&Action::Deregister {
        name: "rp-w-p70a-one-0000aaaa".into(),
        repo: "o/one".into(),
        runner_id: orphan
    }));
}

#[tokio::test]
async fn a_worker_whose_pool_left_the_config_is_kept_and_counted() {
    let w = World::new().await;
    let mut c = w.multi(6, &[("one", "o/one", &w.url, 2)]);
    // Its repository is not observed any more, so it may well be running a job.
    w.host.add_unit("rp-w-p70a-gone-1111bbbb", UnitState::Running);
    w.gh.queue(&[LABEL]);
    w.gh.queue(&[LABEL]);
    w.clock.advance(1000);
    let p = c.tick().await;
    assert_eq!(of(&w, "one").len(), 1, "it holds a slot");
    assert_eq!(of(&w, "gone").len(), 1);
    assert!(p.plan.notes.iter().any(|n| n.contains("its pool is not configured; kept")), "{:?}", p.plan.notes);
}

#[tokio::test]
async fn a_restarted_controller_adopts_workers_in_every_repository() {
    let w = World::new().await;
    let (gh2, url2) = FakeGitHub::start().await;
    let pools = [("one", "o/one", w.url.as_str(), 2), ("two", "o/two", url2.as_str(), 2)];
    w.gh.queue(&[LABEL]);
    gh2.queue(&[LABEL]);
    w.multi(6, &pools).tick().await;
    let before = w.ours();
    assert_eq!(before.len(), 2);
    let p = w.multi(6, &pools).tick().await;
    assert!(p.plan.actions.is_empty(), "{:?}", p.plan.actions);
    assert_eq!(w.ours(), before);
}
