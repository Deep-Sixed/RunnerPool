use mockito::{Matcher, Server};
use runnerpool_controller::{Config, GitHub, GitHubApi, Kind};
use std::{fs, time::Duration};

fn config(server: &Server, token_file: &std::path::Path) -> Config {
    Config {
        repo: "owner/repo".into(),
        label: "runnerpool-exp".into(),
        max: 4,
        label_vm: "runnerpool-vm".into(),
        vm_max: 2,
        vm_mem_mib: 4096,
        vm_memory_reserve_mib: 4096,
        poll_interval: Duration::from_secs(10),
        online_timeout: Duration::from_secs(120),
        idle_timeout: Duration::from_secs(300),
        max_job_runtime: Duration::ZERO,
        runnerpool_command: "runnerpool".into(),
        token_file: token_file.display().to_string(),
        api_url: server.url(),
    }
}

fn runners(count: usize) -> String {
    let entries: Vec<_> = (0..count)
        .map(|i| {
            serde_json::json!({
                "id": i + 1,
                "name": format!("rp-w-rust-{i}"),
                "status": "online",
                "busy": false,
                "labels": [{"name": "runnerpool-exp"}]
            })
        })
        .collect();
    serde_json::json!({"total_count": count, "runners": entries}).to_string()
}

fn page(n: &str) -> Matcher {
    Matcher::AllOf(vec![
        Matcher::UrlEncoded("page".into(), n.into()),
        Matcher::UrlEncoded("per_page".into(), "100".into()),
    ])
}

#[tokio::test]
async fn snapshot_reads_every_runner_page_and_queued_runs() {
    let mut server = Server::new_async().await;
    let tmp = tempfile::tempdir().unwrap();
    let token = tmp.path().join("token");
    fs::write(&token, "fake-token\n").unwrap();

    let _r1 = server
        .mock("GET", "/repos/owner/repo/actions/runners")
        .match_query(page("1"))
        .match_header("authorization", "Bearer fake-token")
        .match_header("user-agent", "runnerpool-controller/0.1.0")
        .with_status(200)
        .with_body(runners(100))
        .create_async()
        .await;
    let _r2 = server
        .mock("GET", "/repos/owner/repo/actions/runners")
        .match_query(page("2"))
        .match_header("authorization", "Bearer fake-token")
        .match_header("user-agent", "runnerpool-controller/0.1.0")
        .with_status(200)
        .with_body(runners(2))
        .create_async()
        .await;
    for status in ["queued", "in_progress"] {
        let _ = server
            .mock("GET", "/repos/owner/repo/actions/runs")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("status".into(), status.into()),
                page("1"),
            ]))
            .match_header("user-agent", "runnerpool-controller/0.1.0")
            .with_status(200)
            .with_body(r#"{"total_count":0,"workflow_runs":[]}"#)
            .create_async()
            .await;
    }
    let gh = GitHub::new(&config(&server, &token)).unwrap();
    let snapshot = gh
        .snapshot(&Kind::Container, "runnerpool-exp")
        .await
        .unwrap();
    assert_eq!(snapshot.runners.len(), 102);
    assert!(snapshot.jobs.is_empty());
}

#[tokio::test]
async fn snapshot_returns_error_instead_of_using_partial_runner_pages() {
    let mut server = Server::new_async().await;
    let tmp = tempfile::tempdir().unwrap();
    let token = tmp.path().join("token");
    fs::write(&token, "fake-token\n").unwrap();
    let _r1 = server
        .mock("GET", "/repos/owner/repo/actions/runners")
        .match_query(page("1"))
        .match_header("user-agent", "runnerpool-controller/0.1.0")
        .with_status(200)
        .with_body(runners(100))
        .create_async()
        .await;
    let _r2 = server
        .mock("GET", "/repos/owner/repo/actions/runners")
        .match_query(page("2"))
        .match_header("user-agent", "runnerpool-controller/0.1.0")
        .with_status(502)
        .with_body("upstream error")
        .create_async()
        .await;
    let gh = GitHub::new(&config(&server, &token)).unwrap();
    assert!(
        gh.snapshot(&Kind::Container, "runnerpool-exp")
            .await
            .is_err()
    );
}
