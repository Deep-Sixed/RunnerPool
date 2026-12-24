use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use runnerpoold::backend::Systemd;
use runnerpoold::colab::{AuthorizedUserCreds, ColabManager};
use runnerpoold::config::Config;
use runnerpoold::controller::{Controller, Outcome, SystemClock};
use runnerpoold::forge::GitHub;
use runnerpoold::model::Secret;
use runnerpoold::security::{lock_host_launcher, lock_instance, read_root_secret};

/// RunnerPool controller: keeps disposable GitHub Actions workers matched to queued jobs.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[arg(long, short, default_value = "/etc/runnerpool/runnerpoold.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run as a service: a reconciliation pass every poll_interval_s.
    Run {
        /// Log what would be done; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// One pass. With --apply it acts; without, it only prints the plan.
    Once {
        #[arg(long)]
        apply: bool,
    },
    /// Validate the config file and exit.
    CheckConfig,
}

fn controller(cfg: Config) -> Result<Controller<GitHub, Systemd, SystemClock>> {
    let token = read_root_secret(&cfg.token_file)?;
    let mut forges = HashMap::new();
    for repo in cfg.repos() {
        forges.insert(repo.to_string(), GitHub::new(&cfg.api_url, repo, Secret::new(token.clone()))?);
    }
    let colab = match &cfg.colab {
        Some(cc) => {
            let creds = AuthorizedUserCreds::load_root_file(&cc.credentials_file)?;
            Some(Arc::new(ColabManager::new(cfg.instance.clone(), cc.clone(), creds)?))
        }
        None => None,
    };
    let backend = Systemd {
        launcher: cfg.launcher.clone(),
        secret_dir: cfg.secret_dir.clone(),
        windows_memory_telemetry: cfg.windows_memory_telemetry,
        colab,
    };
    Ok(Controller::new(cfg, forges, backend, SystemClock))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_target(false)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    match cli.cmd {
        Cmd::CheckConfig => {
            let _ = read_root_secret(&cfg.token_file)?;
            if let Some(cc) = &cfg.colab {
                let _ = AuthorizedUserCreds::load_root_file(&cc.credentials_file)?;
            }
            println!(
                "{} ok: instance {}, {} pool(s), repositories: {}",
                cli.config.display(),
                cfg.instance,
                cfg.pools.len(),
                cfg.repos().join(", ")
            );
        }
        Cmd::Once { apply } => {
            let _locks = if apply {
                Some((
                    lock_instance(std::path::Path::new("/run/lock"), &cfg.instance)?,
                    lock_host_launcher(std::path::Path::new("/run/lock"))?,
                ))
            } else {
                None
            };
            let mut c = controller(cfg)?;
            c.dry_run = !apply;
            let pass = c.tick().await;
            for st in &pass.plan.pools {
                println!(
                    "pool {} ({}): queued={} starting={} idle={} busy={} stopping={} others={} -> launch {} retire {}",
                    st.pool,
                    st.repo,
                    st.queued.map_or("unknown".into(), |q| q.to_string()),
                    st.starting,
                    st.idle,
                    st.busy,
                    st.stopping,
                    st.others_of_kind,
                    st.launch,
                    st.retire
                );
            }
            for n in &pass.plan.notes {
                println!("note: {n}");
            }
            for (i, a) in pass.plan.actions.iter().enumerate() {
                let o = pass.outcomes.get(i).map_or("planned".to_string(), |o| match o {
                    Outcome::Done => "done".into(),
                    Outcome::Skipped(w) => format!("skipped: {w}"),
                    Outcome::Failed(w) => format!("FAILED: {w}"),
                });
                println!("action: {a:?} -> {o}");
            }
        }
        Cmd::Run { dry_run } => {
            let _locks = if dry_run {
                None
            } else {
                Some((
                    lock_instance(std::path::Path::new("/run/lock"), &cfg.instance)?,
                    lock_host_launcher(std::path::Path::new("/run/lock"))?,
                ))
            };
            let mut c = controller(cfg)?;
            c.dry_run = dry_run;
            let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let shutdown = async move {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            };
            c.run(shutdown).await;
        }
    }
    Ok(())
}
