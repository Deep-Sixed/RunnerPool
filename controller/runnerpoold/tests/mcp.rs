//! `runnerpoold mcp` as a client sees it: the protocol over a pipe, against a fake GitHub and
//! a simulated host. Nothing here may change either of them.

mod common;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use common::{LABEL, TestController, VM_LABEL, World};
use runnerpoold::mcp::{LEGACY_VERSIONS, MODERN_VERSION, serve};
use runnerpoold::model::{Kind, UnitState, WorkerName};
use runnerpoold::redact::Redactor;
use runnerpoold::status::{Host, Status};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf};
use tokio::task::LocalSet;

const OURS: &str = "rp-w-p70a-ct-ab12cd34";

/// The host reads of [`Host`], scripted.
#[derive(Default)]
struct Script {
    units: BTreeMap<String, Vec<(&'static str, &'static str)>>,
    journal: Vec<String>,
    events: Vec<String>,
    journal_reads: u32,
    journal_delay: Duration,
    /// Journal reads running now, and the most at once.
    reading: (u32, u32),
    fail: bool,
}
#[derive(Clone, Default)]
struct FakeHost(Arc<Mutex<Script>>);

impl Host for FakeHost {
    async fn controller(&self) -> Result<BTreeMap<String, String>> {
        if self.0.lock().unwrap().fail {
            bail!("systemctl failed near ghp_{}", "a1B2".repeat(9));
        }
        let p = [("LoadState", "loaded"), ("ActiveState", "active"), ("ActiveEnterTimestamp", "@1765999000")];
        Ok(p.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }
    async fn worker(&self, name: &WorkerName) -> Result<BTreeMap<String, String>> {
        let s = self.0.lock().unwrap();
        let gone = vec![("LoadState", "not-found"), ("ActiveState", "inactive")];
        let p = s.units.get(&name.full).unwrap_or(&gone);
        Ok(p.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
    }
    async fn journal(&self, _: &WorkerName, lines: u64) -> Result<Vec<String>> {
        let delay = {
            let mut s = self.0.lock().unwrap();
            s.journal_reads += 1;
            s.reading.0 += 1;
            s.reading.1 = s.reading.1.max(s.reading.0);
            s.journal_delay
        };
        tokio::time::sleep(delay).await;
        let mut s = self.0.lock().unwrap();
        s.reading.0 -= 1;
        if s.fail {
            bail!("journalctl failed");
        }
        let skip = s.journal.len().saturating_sub(lines as usize);
        Ok(s.journal[skip..].to_vec())
    }
    async fn events(&self, _: &WorkerName) -> Result<Vec<String>> {
        Ok(self.0.lock().unwrap().events.clone())
    }
    async fn shared_cgroup(&self, kind: Kind, file: &str) -> Option<u64> {
        (kind == Kind::Container && file == "pids.current").then_some(321)
    }
}

struct Client {
    to: Option<WriteHalf<DuplexStream>>,
    from: Lines<BufReader<ReadHalf<DuplexStream>>>,
    next_id: u64,
}

impl Client {
    async fn send(&mut self, line: &str) {
        let to = self.to.as_mut().unwrap();
        to.write_all(line.as_bytes()).await.unwrap();
        to.write_all(b"\n").await.unwrap();
    }
    async fn recv(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.from.next_line()).await.expect("an answer");
        serde_json::from_str(&line.unwrap().expect("still open")).expect("one JSON message per line")
    }
    async fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()).await;
        let r = self.recv().await;
        assert_eq!((&r["jsonrpc"], &r["id"]), (&json!("2.0"), &json!(id)), "{r}");
        r
    }
    async fn call_raw(&mut self, tool: &str, args: Value) -> Value {
        self.ask("tools/call", json!({"name": tool, "arguments": args})).await["result"].clone()
    }
    async fn call(&mut self, tool: &str, args: Value) -> Value {
        let r = self.call_raw(tool, args).await;
        assert_eq!(r["isError"], false, "{r}");
        let text: Value = serde_json::from_str(r["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, r["structuredContent"], "text and structured content agree");
        text
    }
    async fn call_error(&mut self, tool: &str, args: Value) -> String {
        let r = self.call_raw(tool, args).await;
        assert_eq!(r["isError"], true, "{r}");
        r["content"][0]["text"].as_str().unwrap().to_string()
    }
}

/// Runs `test` against a server, then closes its input and checks that it ends by itself.
async fn session<T: Future<Output = Client>>(c: TestController, host: FakeHost, test: impl FnOnce(Client) -> T) {
    let status = Status::new(c, host, Redactor::new(["test-token".to_string()]));
    let (ours, theirs) = tokio::io::duplex(1 << 16);
    let (input, output) = tokio::io::split(theirs);
    let (from, to) = tokio::io::split(ours);
    let client = Client { to: Some(to), from: BufReader::new(from).lines(), next_id: 0 };
    LocalSet::new()
        .run_until(async {
            let server = tokio::task::spawn_local(serve(status, input, output));
            let mut client = test(client).await;
            if let Some(mut to) = client.to.take() {
                to.shutdown().await.unwrap();
            }
            while client.from.next_line().await.unwrap().is_some() {}
            tokio::time::timeout(Duration::from_secs(10), server).await.expect("ends with its input").unwrap().unwrap();
        })
        .await;
}

fn modern(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

fn assert_untouched(w: &World) {
    assert_eq!(w.gh.writes(), Vec::<String>::new(), "GitHub was only read");
    let s = w.host.st();
    assert!(s.stops.is_empty() && s.launch_repos.is_empty() && s.colab_state_writes == 0 && s.colab_drains.is_empty());
}

// --- Protocol ---------------------------------------------------------------------------

#[tokio::test]
async fn legacy_handshake_negotiates_a_version() {
    let w = World::new().await;
    session(w.controller(""), FakeHost::default(), async |mut c| {
        for (asked, given) in LEGACY_VERSIONS.iter().map(|v| (*v, *v)).chain([("2099-01-01", LEGACY_VERSIONS[0])]) {
            let r = c
                .ask(
                    "initialize",
                    json!({"protocolVersion": asked, "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
                )
                .await;
            assert_eq!(r["result"]["protocolVersion"], given);
            assert_eq!(r["result"]["capabilities"], json!({"tools": {}}));
            assert_eq!(r["result"]["serverInfo"]["name"], "runnerpool");
        }
        c.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await; // no answer
        assert_eq!(c.ask("ping", json!({})).await["result"], json!({}));
        assert_eq!(c.ask("server/discover", json!({})).await["error"]["code"], -32601);
        assert!(c.ask("tools/list", json!({})).await["result"].get("resultType").is_none());
        c
    })
    .await;
}

#[tokio::test]
async fn stateless_requests_need_no_handshake() {
    let w = World::new().await;
    session(w.controller(""), FakeHost::default(), async |mut c| {
        let meta = modern(MODERN_VERSION);
        let r = c.ask("server/discover", json!({"_meta": meta})).await["result"].clone();
        assert_eq!(r["supportedVersions"], json!([MODERN_VERSION]));
        for r in [r, c.ask("tools/list", json!({"_meta": meta})).await["result"].clone()] {
            assert_eq!(r["resultType"], "complete");
            assert_eq!(r["cacheScope"], "private");
            assert!(r["ttlMs"].is_u64());
            assert_eq!(r["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "runnerpool");
        }
        let r = c.ask("tools/call", json!({"name": "list_backends", "_meta": meta})).await;
        assert_eq!((&r["result"]["resultType"], &r["result"]["isError"]), (&json!("complete"), &json!(false)));
        // The handshake and ping are gone from this generation.
        for m in ["ping", "initialize"] {
            assert_eq!(c.ask(m, json!({"_meta": meta})).await["error"]["code"], -32601);
        }
        let e = c.ask("tools/list", json!({"_meta": modern("2099-01-01")})).await["error"].clone();
        assert_eq!(e["code"], -32022);
        assert_eq!(e["data"], json!({"supported": [MODERN_VERSION], "requested": "2099-01-01"}));
        let no_caps = json!({"_meta": {"io.modelcontextprotocol/protocolVersion": MODERN_VERSION}});
        assert_eq!(c.ask("tools/list", no_caps).await["error"]["code"], -32602);
        c
    })
    .await;
}

#[tokio::test]
async fn lists_exactly_the_approved_read_only_tools() {
    let w = World::new().await;
    session(w.controller(""), FakeHost::default(), async |mut c| {
        let r = c.ask("tools/list", json!({})).await;
        let tools = r["result"]["tools"].as_array().unwrap();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "get_pool_capacity",
                "get_pool_status",
                "get_queue_status",
                "get_worker_health",
                "get_worker_logs",
                "list_backends",
                "list_workers"
            ]
        );
        for t in tools {
            assert_eq!(t["inputSchema"]["type"], "object");
            assert_eq!(t["inputSchema"]["additionalProperties"], false);
            assert_eq!(t["annotations"]["readOnlyHint"], true);
        }
        c
    })
    .await;
}

#[tokio::test]
async fn bad_messages_get_errors_and_the_session_goes_on() {
    let w = World::new().await;
    session(w.controller(""), FakeHost::default(), async |mut c| {
        let too_long = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{}"}}"#, "x".repeat(600 * 1024));
        for (line, id, code) in [
            ("{not json", json!(null), -32700),
            ("[]", json!(null), -32600),
            (r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#, json!(null), -32600),
            (r#"{"id":1,"method":"ping"}"#, json!(1), -32600),
            (r#"{"jsonrpc":"2.0","id":2}"#, json!(2), -32600),
            (r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#, json!(null), -32600),
            (r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#, json!(null), -32600),
            (r#"{"jsonrpc":"2.0","id":"a","method":7}"#, json!("a"), -32600),
            (r#"{"jsonrpc":"2.0","id":3,"method":"ping","params":[]}"#, json!(3), -32602),
            (r#"{"jsonrpc":"2.0","id":4,"method":"resources/list"}"#, json!(4), -32601),
            (r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"stop_worker"}}"#, json!(5), -32602),
            (r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{}}"#, json!(6), -32602),
            (
                r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"list_workers","arguments":[]}}"#,
                json!(7),
                -32602,
            ),
            (r#"{"jsonrpc":"2.0","id":8,"method":"tools/list","params":{"cursor":"x"}}"#, json!(8), -32602),
            (r#"{"jsonrpc":"2.0","id":9,"method":"initialize","params":{}}"#, json!(9), -32602),
            (&too_long, json!(null), -32600),
        ] {
            c.send(line).await;
            let r = c.recv().await;
            let shown = &line[..line.len().min(90)];
            assert_eq!((&r["id"], &r["error"]["code"]), (&id, &json!(code)), "{shown}: {r}");
        }
        // None of these is answered.
        for line in [
            "",
            r#"{"jsonrpc":"2.0","method":"notifications/whatever"}"#,
            r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"list_workers"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
            r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99}}"#,
        ] {
            c.send(line).await;
        }
        assert_eq!(c.ask("ping", json!({})).await["result"], json!({}));
        c
    })
    .await;
}

// --- Concurrency ------------------------------------------------------------------------

fn slow_logs(ms: u64) -> FakeHost {
    let h = FakeHost::default();
    let mut s = h.0.lock().unwrap();
    s.journal = vec!["line".into()];
    s.journal_delay = Duration::from_millis(ms);
    drop(s);
    h
}

fn logs_request(id: u64) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "get_worker_logs", "arguments": {"worker": OURS}}})
    .to_string()
}

#[tokio::test]
async fn calls_overlap_and_do_not_block_the_connection() {
    let w = World::new().await;
    let host = slow_logs(300);
    let script = host.0.clone();
    session(w.controller(""), host, async |mut c| {
        for id in 101..=108 {
            c.send(&logs_request(id)).await;
        }
        assert_eq!(c.ask("ping", json!({})).await["result"], json!({}), "answered before the calls");
        let mut ids: Vec<u64> = Vec::new();
        for _ in 0..8 {
            ids.push(c.recv().await["id"].as_u64().unwrap());
        }
        ids.sort();
        assert_eq!(ids, (101..=108).collect::<Vec<_>>(), "each answered once");
        c
    })
    .await;
    assert_eq!(script.lock().unwrap().reading, (0, 8));
}

#[tokio::test]
async fn too_many_calls_and_reused_ids_are_refused() {
    let w = World::new().await;
    session(w.controller(""), slow_logs(300), async |mut c| {
        for id in 101..=117 {
            c.send(&logs_request(id)).await;
        }
        let r = c.recv().await;
        assert_eq!((&r["id"], &r["error"]["code"]), (&json!(117), &json!(-32000)));
        c.send(&logs_request(101)).await;
        let r = c.recv().await;
        assert_eq!((&r["id"], &r["error"]["code"]), (&json!(101), &json!(-32600)));
        for _ in 0..16 {
            assert_eq!(c.recv().await["result"]["isError"], false);
        }
        c.send(&logs_request(101)).await;
        assert_eq!(c.recv().await["result"]["isError"], false, "the id is free again");
        c
    })
    .await;
}

#[tokio::test]
async fn a_cancelled_call_is_dropped_without_an_answer() {
    let w = World::new().await;
    session(w.controller(""), slow_logs(200), async |mut c| {
        c.send(&logs_request(101)).await;
        c.send(&logs_request(102)).await;
        c.send(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":101}}"#).await;
        assert_eq!(c.recv().await["id"], 102);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(c.ask("ping", json!({})).await["result"], json!({}), "nothing for 101 in between");
        c
    })
    .await;
}

#[tokio::test]
async fn calls_running_when_the_input_ends_are_answered() {
    let w = World::new().await;
    session(w.controller(""), slow_logs(200), async |mut c| {
        c.send(&logs_request(101)).await;
        c.to.take().unwrap().shutdown().await.unwrap();
        assert_eq!(c.recv().await["id"], 101);
        c
    })
    .await;
}

#[tokio::test]
async fn ends_when_the_client_stops_reading() {
    let w = World::new().await;
    let status = Status::new(w.controller(""), FakeHost::default(), Redactor::new([]));
    // Input stays open; only the output is closed.
    let (mut to, input) = tokio::io::duplex(1024);
    let (gone, output) = tokio::io::duplex(1024);
    drop(gone);
    to.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n").await.unwrap();
    let local = LocalSet::new();
    let served = local.run_until(tokio::time::timeout(Duration::from_secs(5), serve(status, input, output)));
    assert!(served.await.expect("does not hang").is_err());
}

#[tokio::test]
async fn simultaneous_and_repeated_calls_share_one_read_of_github() {
    let w = World::new().await;
    session(w.controller(""), FakeHost::default(), async |mut c| {
        w.host.add_unit(OURS, UnitState::Running);
        for id in 101..=110 {
            c.send(
                &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "list_workers"}})
                    .to_string(),
            )
            .await;
        }
        for _ in 0..10 {
            assert_eq!(c.recv().await["result"]["structuredContent"]["count"], 1);
        }
        // Within the poll interval the answer is the old one, and says how old.
        w.host.add_unit("rp-w-p70a-ct-second00", UnitState::Running);
        w.clock.advance(14);
        let r = c.call("list_workers", json!({})).await;
        assert_eq!((&r["count"], &r["age_s"]), (&json!(1), &json!(14)));
        w.clock.advance(1);
        let r = c.call("list_workers", json!({})).await;
        assert_eq!((&r["count"], &r["age_s"]), (&json!(2), &json!(0)));
        c
    })
    .await;
    assert_untouched(&w);
}

// --- What the tools say -----------------------------------------------------------------

const VM_POOL: &str =
    "[[pool]]\nname = \"vm\"\nkind = \"vm\"\nlabel = \"runnerpool-vm\"\nmax = 1\ncpus = 3\nmemory_mib = 4096\n";
const COLAB_POOL: &str = "[[pool]]\nname = \"co\"\nkind = \"colab\"\nlabel = \"runnerpool-co\"\nmax = 4\n[colab]\n";

#[tokio::test]
async fn workers_are_reported_in_every_state() {
    let w = World::new().await;
    let name = |id: &str| format!("rp-w-p70a-ct-{id}");
    for (id, state) in
        [("late0000", UnitState::Running), ("idle0000", UnitState::Running), ("busy0000", UnitState::Running)]
    {
        w.host.add_unit(&name(id), state);
    }
    w.clock.advance(301);
    for (id, state) in
        [("new00000", UnitState::Running), ("stop0000", UnitState::Stopping), ("fail0000", UnitState::Failed)]
    {
        w.host.add_unit(&name(id), state);
    }
    w.host.add_unit("rp-w-061134-1234", UnitState::Running);
    w.gh.add_runner(&name("idle0000"), "online", false);
    w.gh.add_runner(&name("busy0000"), "online", false);
    w.gh.queue(&[LABEL]);
    w.gh.assign(&name("busy0000"), LABEL);
    session(w.controller(""), FakeHost::default(), async |mut c| {
        let r = c.call("list_workers", json!({})).await;
        let got: BTreeMap<&str, &str> = r["workers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| (w["worker"].as_str().unwrap(), w["state"].as_str().unwrap()))
            .collect();
        for (id, state) in [
            ("late0000", "not_online"),
            ("idle0000", "idle"),
            ("busy0000", "busy"),
            ("new00000", "starting"),
            ("stop0000", "stopping"),
            ("fail0000", "failed"),
        ] {
            assert_eq!(got[name(id).as_str()], state);
        }
        assert_eq!(got["rp-w-061134-1234"], "unknown");
        let busy = c.call("list_workers", json!({"pool": "ct", "state": "busy"})).await;
        assert_eq!(busy["count"], 1);
        assert!(busy["workers"][0]["job"]["run_id"].is_u64());
        let status = c.call("get_pool_status", json!({})).await;
        assert_eq!(status["controller"]["running"], true);
        assert_eq!(status["pools"][0]["workers"]["idle"], 1);
        assert_eq!(status["workers_of_no_pool"]["unknown"], 1);
        c
    })
    .await;
    assert_untouched(&w);
}

/// The figures come from the planner's own accounting, so the two must agree: a pool with
/// more than enough jobs gets exactly the workers that were said to fit.
#[tokio::test]
async fn capacity_matches_what_the_planner_admits() {
    for (units, extra) in [
        (vec![], ""),
        (vec![OURS], ""),
        (vec!["rp-w-061134-1234"], ""),
        (vec!["rp-w-p70a-old-ab12cd34"], ""),
        (vec!["rp-v-p70a-vm-ab12cd34"], VM_POOL),
        (vec![OURS, "rp-v-p70a-vm-ab12cd34"], VM_POOL),
    ] {
        let w = World::new().await;
        for u in &units {
            w.host.add_unit(u, UnitState::Running);
        }
        let mut room = 0;
        session(w.controller(extra), FakeHost::default(), async |mut c| {
            let r = c.call("get_pool_capacity", json!({})).await;
            assert_eq!(r["budget"]["cpus"]["reserved"], 3 * units.len());
            let p = &r["pools"][0];
            room = p["room_under_max"].as_u64().unwrap().min(p["room_in_budget"].as_u64().unwrap());
            c
        })
        .await;
        for _ in 0..9 {
            w.gh.queue(&[LABEL]);
        }
        let mut c = w.controller(extra);
        c.dry_run = true;
        let plan = c.tick().await.plan;
        assert_eq!(plan.pools[0].launch as u64, room, "{units:?}");
    }
}

#[tokio::test]
async fn capacity_shows_shared_process_use_and_colab() {
    let w = World::new().await;
    w.host.st().colab_throttled_until = Some(common::T0 + 60);
    session(w.controller(COLAB_POOL), FakeHost::default(), async |mut c| {
        let r = c.call("get_pool_capacity", json!({})).await;
        assert_eq!(r["measured_all_workers_of_kind"]["container"]["pids"], 321);
        assert_eq!(r["measured_all_workers_of_kind"]["vm"]["pids"], json!(null));
        assert_eq!(r["colab"]["compute_units"], 390.0);
        assert!(r["colab"]["paused_until"].is_string());
        assert_eq!(r["pools"][1]["room_in_budget"], json!(null), "Colab uses no host budget");
        let b = c.call("list_backends", json!({})).await;
        assert_eq!(b["backends"][2]["reachable"], true);
        assert_eq!(b["backends"][1]["configured"], false);
        c
    })
    .await;
    assert_untouched(&w);
}

#[tokio::test]
async fn the_queue_shows_pressure_and_what_limits_it() {
    let w = World::new().await;
    for id in ["aaaaaaaa", "bbbbbbbb"] {
        w.host.add_unit(&format!("rp-w-p70a-ct-{id}"), UnitState::Running);
    }
    for _ in 0..3 {
        w.gh.queue(&[LABEL]);
    }
    w.gh.queue(&[VM_LABEL]);
    w.gh.queue(&["ubuntu-24.04"]);
    session(w.controller(VM_POOL), FakeHost::default(), async |mut c| {
        let r = c.call("get_queue_status", json!({})).await;
        let ct = &r["pools"][0];
        assert_eq!(
            (&ct["queued_jobs"], &ct["ready_workers"], &ct["jobs_without_a_worker"]),
            (&json!(3), &json!(2), &json!(1))
        );
        assert_eq!(ct["limited_by"], json!(["pool max", "CPU budget", "memory budget"]));
        assert_eq!(r["pools"][1]["limited_by"], json!(["CPU budget", "memory budget"]));
        assert_eq!(r["repositories"][0]["queued_for_our_pools"], 4);
        assert_eq!(r["repositories"][0]["queued_for_other_runners"], 1);
        c
    })
    .await;
    assert_untouched(&w);
}

#[tokio::test]
async fn worker_health_names_the_problem() {
    let w = World::new().await;
    w.host.add_unit(OURS, UnitState::Running);
    w.host.add_unit("rp-w-p70a-ct-fail0000", UnitState::Failed);
    w.clock.advance(400);
    let host = FakeHost::default();
    let running =
        vec![("LoadState", "loaded"), ("ActiveState", "active"), ("SubState", "running"), ("Result", "success")];
    let failed =
        vec![("LoadState", "loaded"), ("ActiveState", "failed"), ("Result", "oom-kill"), ("ExecMainStatus", "137")];
    host.0.lock().unwrap().units.insert(OURS.into(), running);
    host.0.lock().unwrap().units.insert("rp-w-p70a-ct-fail0000".into(), failed);
    let script = host.0.clone();
    session(w.controller(""), host, async |mut c| {
        let r = c.call("get_worker_health", json!({"worker": OURS})).await;
        assert_eq!(r["health"], "problem");
        assert!(r["problems"][0].as_str().unwrap().contains("not online 400 s"), "{r}");
        w.gh.add_runner(OURS, "online", false);
        w.clock.advance(15);
        assert_eq!(c.call("get_worker_health", json!({"worker": OURS})).await["health"], "ok");
        let r = c.call("get_worker_health", json!({"worker": "rp-w-p70a-ct-fail0000"})).await;
        assert_eq!((&r["health"], &r["unit"]["exit_status"]), (&json!("problem"), &json!("137")));
        assert!(r["problems"][0].as_str().unwrap().contains("oom-kill"));
        let gone = json!({"worker": "rp-w-p70a-ct-gone0000"});
        assert!(c.call_error("get_worker_health", gone.clone()).await.contains("no record"));
        script.lock().unwrap().events = vec!["t exited rp-w-p70a-ct-gone0000 result=success".into()];
        let r = c.call("get_worker_health", gone).await;
        assert_eq!((&r["health"], &r["unit"]), (&json!("exited"), &json!(null)));
        assert!(r["last_event"].as_str().unwrap().contains("result=success"));
        c
    })
    .await;
    assert_untouched(&w);
}

// --- Failures and secrets ---------------------------------------------------------------

#[tokio::test]
async fn unknown_is_reported_as_unknown_not_as_zero() {
    let w = World::new().await;
    w.host.add_unit(OURS, UnitState::Running);
    w.gh.queue(&[LABEL]);
    w.gh.hub().fail_runners_page = Some(1);
    w.gh.hub().fail_jobs = true;
    w.host.st().vm_memory = None;
    w.host.st().colab_fail_snapshot = true;
    let host = FakeHost::default();
    host.0.lock().unwrap().fail = true;
    session(w.controller(COLAB_POOL), host, async |mut c| {
        let r = c.call("get_queue_status", json!({})).await;
        for f in ["queued_jobs", "running_jobs", "jobs_without_a_worker"] {
            assert_eq!(r["pools"][0][f], json!(null), "{f}");
        }
        assert_eq!(r["unknown"].as_array().unwrap().len(), 4, "{}", r["unknown"]);
        assert_eq!(c.call("list_workers", json!({})).await["workers"][0]["state"], "unknown");
        assert_eq!(c.call("list_backends", json!({})).await["backends"][2]["reachable"], false);
        let r = c.call("get_pool_status", json!({})).await;
        assert_eq!(r["controller"]["running"], json!(null));
        assert!(!r.to_string().contains("ghp_"), "error text is redacted: {r}");
        assert_eq!(c.call_error("get_worker_logs", json!({"worker": OURS})).await, "journalctl failed");

        // The host's units too; and it recovers by itself.
        w.host.st().fail_list = true;
        w.clock.advance(15);
        let r = c.call("get_pool_capacity", json!({})).await;
        assert_eq!((&r["budget"]["cpus"]["free"], &r["pools"][0]["room_under_max"]), (&json!(null), &json!(null)));
        assert_eq!(c.call("list_workers", json!({})).await["workers"], json!(null));
        w.host.st().fail_list = false;
        w.gh.hub().fail_jobs = false;
        w.clock.advance(15);
        assert_eq!(c.call("get_queue_status", json!({})).await["pools"][0]["queued_jobs"], 1);
        c
    })
    .await;
    assert_untouched(&w);
}

#[tokio::test]
async fn bad_arguments_are_tool_errors() {
    let w = World::new().await;
    let host = slow_logs(0);
    let script = host.0.clone();
    session(w.controller(""), host, async |mut c| {
        for (tool, args) in [
            ("list_workers", json!({"pool": "nope"})),
            ("list_workers", json!({"state": "sleeping"})),
            ("list_workers", json!({"pool": 3})),
            ("list_backends", json!({"extra": 1})),
            ("get_worker_health", json!({})),
            ("get_worker_health", json!({"worker": "rp-w-*"})),
            ("get_worker_logs", json!({"worker": "sshd"})),
            ("get_worker_logs", json!({"worker": OURS, "lines": 0})),
            ("get_worker_logs", json!({"worker": OURS, "lines": 501})),
            ("get_worker_logs", json!({"worker": OURS, "lines": "5"})),
        ] {
            assert!(!c.call_error(tool, args).await.is_empty());
        }
        c
    })
    .await;
    assert_eq!(script.lock().unwrap().journal_reads, 0, "no bad name or count reaches journalctl");
}

#[tokio::test]
async fn logs_are_redacted_and_bounded() {
    let w = World::new().await;
    let host = FakeHost::default();
    let jit = format!("ey{}{}", "J", "hZ2VudCI6".repeat(20));
    let pat = format!("ghs{}{}", "_", "a1B2".repeat(9));
    host.0.lock().unwrap().journal = vec![
        "first".into(),
        format!("ACTIONS_RUNNER_INPUT_JITCONFIG={jit}"),
        format!("using {pat} and test-token"),
        "Running job: build".into(),
    ];
    host.0.lock().unwrap().events = vec![format!("t failed {OURS} token={pat}")];
    session(w.controller(""), host, async |mut c| {
        let r = c.call("get_worker_logs", json!({"worker": OURS, "lines": 3})).await;
        assert_eq!(r["journal"].as_array().unwrap().len(), 3);
        assert_eq!(r["journal"][2], "Running job: build");
        for secret in [jit.as_str(), pat.as_str(), "test-token"] {
            assert!(!r.to_string().contains(secret), "{r}");
        }
        c
    })
    .await;
}

/// The workers' one-time registrations and the token never show up, whatever is asked.
#[tokio::test]
async fn no_tool_reveals_a_registration_or_the_token() {
    let w = World::new().await;
    w.gh.queue(&[LABEL]);
    w.controller("").tick().await; // the real controller launches one
    let name = w.ours()[0].clone();
    let secret = w.host.st().secrets[&name].clone();
    let writes = w.gh.writes();
    let host = slow_logs(0);
    host.0.lock().unwrap().units.insert(name.clone(), vec![("LoadState", "loaded"), ("ActiveState", "active")]);
    session(w.controller(""), host, async |mut c| {
        for (tool, args) in [
            ("list_backends", json!({})),
            ("list_workers", json!({})),
            ("get_pool_capacity", json!({})),
            ("get_pool_status", json!({})),
            ("get_queue_status", json!({})),
            ("get_worker_health", json!({"worker": name})),
            ("get_worker_logs", json!({"worker": name})),
        ] {
            let r = c.call(tool, args).await.to_string();
            assert!(!r.contains(&secret) && !r.contains("test-token"), "{tool}: {r}");
        }
        c
    })
    .await;
    assert_eq!(w.gh.writes(), writes, "only the controller wrote");
}
