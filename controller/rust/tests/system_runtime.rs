#![cfg(unix)]

use anyhow::Result;
use runnerpool_controller::{Kind, SystemRuntime, WorkerRuntime};
use std::{fs, io::Write, os::unix::fs::PermissionsExt};

fn fake_systemctl(timestamp: &str, show_exit: i32) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("systemctl");
    let script = format!(
        "#!/bin/sh\ncase \"$1\" in\n  list-units) printf '%s\\n' 'rp-w-rust-test.service loaded active running test' ;;\n  show) printf '%s\\n' '{timestamp}'; exit {show_exit} ;;\n  *) exit 2 ;;\nesac\n"
    );
    let mut pending = tempfile::NamedTempFile::new_in(&dir).unwrap();
    pending.write_all(script.as_bytes()).unwrap();
    pending.as_file().sync_all().unwrap();
    let mut permissions = fs::metadata(pending.path()).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(pending.path(), permissions).unwrap();
    drop(pending.persist(&path).unwrap());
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
