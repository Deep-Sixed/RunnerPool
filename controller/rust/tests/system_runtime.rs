#![cfg(unix)]

use anyhow::Result;
use runnerpool_controller::{Kind, SystemRuntime, WorkerRuntime};
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

fn fake_systemctl(timestamp: &str, show_exit: i32) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("systemctl");
    let source = dir.path().join("systemctl.rs");
    fs::write(
        &source,
        r#"
use std::{env, fs, process};
fn main() {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("list-units") => println!("rp-w-rust-test.service loaded active running test"),
        Some("show") => {
            let response = fs::read_to_string(env::current_exe().unwrap().with_file_name("response")).unwrap();
            let mut lines = response.lines();
            let exit: i32 = lines.next().unwrap().parse().unwrap();
            println!("{}", lines.next().unwrap_or_default());
            if exit != 0 { process::exit(exit); }
        }
        _ => process::exit(2),
    }
}
"#,
    )
    .unwrap();
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let compile = Command::new(rustc)
        .arg("--edition=2021")
        .arg(&source)
        .arg("-o")
        .arg(&path)
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "compile fake systemctl: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    fs::write(
        dir.path().join("response"),
        format!("{show_exit}\n{timestamp}"),
    )
    .unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).unwrap();
    (dir, path.to_string_lossy().into_owned())
}

fn runtime(systemctl: String) -> SystemRuntime {
    SystemRuntime {
        runnerpool: "unused".into(),
        systemctl,
    }
}

#[tokio::test]
async fn parses_valid_systemd_monotonic_output() -> Result<()> {
    let (_dir, systemctl) = fake_systemctl("1", 0);
    let workers = runtime(systemctl).workers(&Kind::Container).await?;
    assert_eq!(workers.len(), 1);
    assert_eq!(workers[0].name, "rp-w-rust-test");
    assert!(workers[0].age.is_some());
    Ok(())
}

#[tokio::test]
async fn missing_timestamp_for_active_worker_fails_inventory() {
    let (_dir, systemctl) = fake_systemctl("", 0);
    let error = runtime(systemctl)
        .workers(&Kind::Container)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("no monotonic state-change timestamp")
    );
}

#[tokio::test]
async fn malformed_timestamp_fails_inventory() {
    let (_dir, systemctl) = fake_systemctl("not-a-timestamp", 0);
    let error = runtime(systemctl)
        .workers(&Kind::Container)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid systemd monotonic timestamp")
    );
}

#[tokio::test]
async fn systemctl_show_failure_fails_inventory() {
    let (_dir, systemctl) = fake_systemctl("1", 1);
    let error = runtime(systemctl)
        .workers(&Kind::Container)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("systemctl show failed"));
}
