//! Standalone jobs against a fake Colab: a runtime is always found and released, and nothing
//! else is touched.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use runnerpoold::colab::{AuthorizedUserCreds, ColabClient, ColabError, RuntimeSpec};
use runnerpoold::config::Config;
use runnerpoold::job::{JobRecord, JobStore, parse_gpu, release, usage_line};
use runnerpoold::model::ColabShape;
use serde_json::{Value, json};

#[derive(Default)]
struct Fake {
    /// (notebook id, endpoint)
    live: Vec<(String, String)>,
    /// Appears in `live` only on the nth lookup: a grant that lands after the job died.
    late: Option<(u32, String, String)>,
    lookups: u32,
    posted: Vec<HashMap<String, String>>,
    unassigned: Vec<String>,
    refuse_unassign: bool,
    list_down: bool,
}
type Shared = Arc<Mutex<Fake>>;
type Reply = (StatusCode, String);

fn ok(v: Value) -> Reply {
    (StatusCode::OK, format!(")]}}'\n{v}"))
}
fn proxy() -> Value {
    json!({"token": "tok", "tokenExpiresInSeconds": 3600, "url": "https://vm.example"})
}

async fn lookup(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Reply {
    let mut s = s.lock().unwrap();
    s.lookups += 1;
    if let Some((nth, nbh, ep)) = s.late.clone() {
        if s.lookups >= nth {
            s.late = None;
            s.live.push((nbh, ep));
        }
    }
    match s.live.iter().find(|(n, _)| *n == q["nbh"]) {
        Some((_, ep)) => ok(json!({"endpoint": ep, "runtimeProxyInfo": proxy()})),
        None => ok(json!({"token": "xsrf"})),
    }
}
async fn assign(State(s): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Reply {
    let mut s = s.lock().unwrap();
    s.live.push((q["nbh"].clone(), "gpu-t4-new".into()));
    s.posted.push(q);
    ok(json!({"endpoint": "gpu-t4-new", "runtimeProxyInfo": proxy()}))
}
async fn list(State(s): State<Shared>) -> Reply {
    let s = s.lock().unwrap();
    if s.list_down {
        return (StatusCode::BAD_GATEWAY, String::new());
    }
    let live = s.live.iter().map(|(_, ep)| {
        json!({"accelerator": "T4", "endpoint": ep, "variant": 1, "machineShape": 0, "runtimeProxyInfo": proxy()})
    });
    ok(json!({"assignments": live.collect::<Vec<_>>()}))
}
async fn unassign(State(s): State<Shared>, Path(ep): Path<String>) -> Reply {
    let mut s = s.lock().unwrap();
    if s.refuse_unassign {
        return (StatusCode::BAD_GATEWAY, String::new());
    }
    s.live.retain(|(_, e)| *e != ep);
    s.unassigned.push(ep);
    ok(json!({}))
}

struct Env {
    fake: Shared,
    client: ColabClient,
    store: JobStore,
    _dir: tempfile::TempDir,
}

async fn env(fake: Fake) -> Env {
    let fake = Arc::new(Mutex::new(fake));
    let app = Router::new()
        .route("/token", post(|| async { r#"{"access_token":"at","expires_in":3600}"# }))
        .route("/tun/m/assign", get(lookup).post(assign))
        .route("/tun/m/assignments", get(list))
        .route("/tun/m/unassign/{ep}", get(|| async { ok(json!({"token": "x"})) }).post(unassign))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let creds = r#"{"type":"authorized_user","client_id":"c","client_secret":"s","refresh_token":"r"}"#;
    let client = ColabClient::new(&url, &format!("{url}/token"), AuthorizedUserCreds::from_json(creds).unwrap());
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::parse(&format!(
        "instance = \"t\"\nrepo = \"o/r\"\n[budget]\ncpus = 1\nmemory_mib = 1024\n[colab]\nstate_file = \"{}\"\n\
         [[pool]]\nname = \"c\"\nkind = \"colab\"\nlabel = \"l\"\nmax = 1\n",
        dir.path().join("colab/state.json").display()
    ))
    .unwrap();
    Env { fake, client: client.unwrap(), store: JobStore::new(&cfg.colab.unwrap()), _dir: dir }
}

fn record(endpoint: Option<&str>) -> JobRecord {
    JobRecord {
        name: "runnerpool-job-1".into(),
        nbh: "nb-mine".into(),
        gpu: Some("T4".into()),
        shape: ColabShape::HighMem,
        max_minutes: 30,
        args: vec!["--x".into()],
        script_name: "a.py".into(),
        created_at: 1000,
        endpoint: endpoint.map(String::from),
        rate_ccu_hr: Some(1.2),
    }
}
fn others() -> (String, String) {
    ("nb-other".into(), "m-hm-controller".into())
}
fn mine() -> (String, String) {
    ("nb-mine".into(), "gpu-t4-mine".into())
}
const TICK: Duration = Duration::from_millis(1);

#[tokio::test]
async fn requests_the_gpu_and_shape_under_the_saved_notebook_id() {
    let e = env(Fake::default()).await;
    let spec = RuntimeSpec { gpu: Some("T4"), shape: ColabShape::HighMem };
    assert!(e.client.find_runtime("nb-mine", spec).await.unwrap().is_none());
    assert!(e.fake.lock().unwrap().posted.is_empty(), "looking up must not allocate");
    assert_eq!(e.client.assign_runtime("nb-mine", spec).await.unwrap().endpoint, "gpu-t4-new");
    // Asking again returns the same runtime instead of a second one.
    assert_eq!(e.client.assign_runtime("nb-mine", spec).await.unwrap().endpoint, "gpu-t4-new");
    let posted = e.fake.lock().unwrap().posted.clone();
    assert_eq!(posted.len(), 1);
    for (k, v) in [("nbh", "nb-mine"), ("variant", "GPU"), ("accelerator", "T4"), ("shape", "hm")] {
        assert_eq!(posted[0][k], v);
    }
}

#[tokio::test]
async fn releases_only_the_jobs_own_runtime() {
    let e = env(Fake { live: vec![others(), mine()], ..Fake::default() }).await;
    let released = release(&e.client, &e.store, &mut record(Some("gpu-t4-mine")), TICK).await.unwrap();
    assert_eq!(released.as_deref(), Some("gpu-t4-mine"));
    let f = e.fake.lock().unwrap();
    assert_eq!(f.unassigned, ["gpu-t4-mine"]);
    assert_eq!(f.live, [others()]);
}

#[tokio::test]
async fn finds_a_runtime_granted_as_the_job_died() {
    let late = Some((3, mine().0, mine().1));
    let e = env(Fake { live: vec![others()], late, ..Fake::default() }).await;
    let mut rec = record(None);
    assert_eq!(release(&e.client, &e.store, &mut rec, TICK).await.unwrap().as_deref(), Some("gpu-t4-mine"));
    assert_eq!(e.store.load(&rec.name).unwrap().unwrap().endpoint, rec.endpoint, "saved before releasing");
    assert_eq!(e.fake.lock().unwrap().live, [others()]);
}

#[tokio::test]
async fn nothing_granted_means_nothing_released() {
    let e = env(Fake { live: vec![others()], ..Fake::default() }).await;
    assert_eq!(release(&e.client, &e.store, &mut record(None), TICK).await.unwrap(), None);
    assert!(e.fake.lock().unwrap().unassigned.is_empty());
}

#[tokio::test]
async fn an_unconfirmed_release_is_an_error() {
    for fake in [Fake { refuse_unassign: true, ..Fake::default() }, Fake { list_down: true, ..Fake::default() }] {
        let e = env(Fake { live: vec![mine()], ..fake }).await;
        let err = release(&e.client, &e.store, &mut record(Some("gpu-t4-mine")), TICK).await.unwrap_err();
        assert!(err.to_string().contains("may still be running"), "{err}");
    }
}

#[tokio::test]
async fn an_unreadable_lookup_is_not_taken_for_no_runtime() {
    let mut e = env(Fake::default()).await;
    let creds = r#"{"type":"authorized_user","client_id":"c","client_secret":"s","refresh_token":"r"}"#;
    let creds = AuthorizedUserCreds::from_json(creds).unwrap();
    e.client = ColabClient::new("http://127.0.0.1:1", "http://127.0.0.1:1/token", creds).unwrap();
    let err = release(&e.client, &e.store, &mut record(None), TICK).await.unwrap_err();
    assert!(err.downcast_ref::<ColabError>().is_some(), "{err}");
}

#[tokio::test]
async fn records_survive_a_restart_and_a_damaged_one_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let e = env(Fake::default()).await;
    assert!(e.store.list().unwrap().is_empty());
    e.store.save(&record(None)).unwrap();
    assert_eq!(e.store.list().unwrap(), [record(None)]);
    let path = e._dir.path().join("colab/jobs/runnerpool-job-1.json");
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    std::fs::write(&path, "{").unwrap();
    assert!(e.store.list().is_err());
}

#[test]
fn gpu_names_are_checked_and_usage_time_is_bounded() {
    assert_eq!(parse_gpu("t4").unwrap(), "T4");
    for bad in ["", "T4&shape=hm", "a b"] {
        assert!(parse_gpu(bad).is_err());
    }
    let rec = record(None);
    assert!(usage_line(&rec, "ep", 1000 + 1800).contains("total_s=1800 rate_ccu_hr=\"1.2000\" calc_ccu=\"0.600000\""));
    // Swept a day late: the runtime released itself 5 minutes after its 30.
    assert!(usage_line(&rec, "ep", 1000 + 86_400).contains("total_s=2100 "));
}
