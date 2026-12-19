use anyhow::Result;
use clap::Parser;
use fs2::FileExt;
use runnerpool_controller::{Config, Controller, GitHub, SystemRuntime, run};
use std::{
    fs::{File, OpenOptions},
    path::PathBuf,
};
use tracing::info;

#[derive(Parser)]
#[command(
    name = "runnerpool-controller",
    about = "Reconcile RunnerPool workers against GitHub Actions demand"
)]
struct Args {
    #[arg(long, default_value = "/etc/runnerpool/runnerpool.conf")]
    config: PathBuf,
    #[arg(long, default_value = "/etc/runnerpool/github.token")]
    token_file: String,
    #[arg(long, conflicts_with = "list_workers")]
    check: bool,
    /// Read-only inventory of local RunnerPool systemd units and their monotonic ages.
    #[arg(long, conflicts_with = "check")]
    list_workers: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();
    let args = Args::parse();
    let cfg = Config::load(&args.config, args.token_file)?;
    if args.check {
        println!(
            "config ok: repo={} container_label={} max={} vm_label={} vm_max={}",
            cfg.repo, cfg.label, cfg.max, cfg.label_vm, cfg.vm_max
        );
        return Ok(());
    }
    if args.list_workers {
        let runtime = SystemRuntime::new(&cfg);
        for kind in [
            runnerpool_controller::Kind::Container,
            runnerpool_controller::Kind::Vm,
        ] {
            let workers = runnerpool_controller::WorkerRuntime::workers(&runtime, &kind).await?;
            println!("kind={kind:?} discovered={}", workers.len());
            for worker in workers {
                let age = worker
                    .age
                    .map(|duration| format!("{:.3}s", duration.as_secs_f64()))
                    .unwrap_or_else(|| "unknown".into());
                println!(
                    "  name={} active={} age={}",
                    worker.name, worker.active, age
                );
            }
        }
        return Ok(());
    }
    // Share the Bash autoscaler's lock paths. Running both controllers for a pool
    // would duplicate demand, so the Rust service reserves both pool locks.
    let _locks = hold_autoscaler_locks()?;
    info!(repo=%cfg.repo, poll_seconds=cfg.poll_interval.as_secs(), "RunnerPool controller starting");
    let github = GitHub::new(&cfg)?;
    let controller = Controller::new(cfg.clone(), github, SystemRuntime::new(&cfg));
    run(controller).await
}

fn hold_autoscaler_locks() -> Result<Vec<File>> {
    let mut locks = Vec::new();
    for kind in ["container", "vm"] {
        let path = format!("/run/lock/runnerpool-autoscale-{kind}.lock");
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        file.try_lock_exclusive().map_err(|e| anyhow::anyhow!(
            "cannot acquire {path}; stop the Bash autoscaler before starting the Rust controller: {e}"
        ))?;
        locks.push(file);
    }
    Ok(locks)
}
