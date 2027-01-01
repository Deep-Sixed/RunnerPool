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
use runnerpoold::job::{Jobs, parse_gpu};
use runnerpoold::mcp;
use runnerpoold::model::{ColabShape, Secret};
use runnerpoold::redact::Redactor;
use runnerpoold::security::{lock_host_launcher, lock_instance, read_root_secret};
use runnerpoold::status::{LocalHost, Status};
use runnerpoold::usage::{
    UsageQuery, UsageWindow, build_report, default_unit_for_config, fetch_live_ccu, format_text, read_log_lines,
    resolve_window,
};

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
    /// On-demand Colab usage and cost report from existing systemd journal logs.
    Usage {
        /// Report usage since local midnight today.
        #[arg(long, conflicts_with_all = ["month", "since"])]
        today: bool,
        /// Report usage since the 1st of the current local month.
        #[arg(long, conflicts_with_all = ["today", "since"])]
        month: bool,
        /// Custom journalctl --since window (e.g. "7 days ago" or "2026-12-24 00:00:00").
        #[arg(long, conflicts_with_all = ["today", "month"])]
        since: Option<String>,
        /// Filter by repository (full "owner/name" or short repo name, case-insensitive).
        #[arg(long)]
        repo: Option<String>,
        /// Emit machine-readable JSON instead of a formatted table.
        #[arg(long)]
        json: bool,
        /// Systemd unit to query with journalctl (defaults to runnerpoold-<config-stem>.service).
        #[arg(long)]
        unit: Option<String>,
        /// Read log lines from a plain text file instead of running journalctl.
        #[arg(long)]
        journal_file: Option<PathBuf>,
        /// Skip querying Google Colab for live balance and consumption rate.
        #[arg(long)]
        no_live: bool,
        /// Override jobs-per-workflow used to estimate remaining workflow capacity.
        #[arg(long)]
        jobs_per_workflow: Option<f64>,
    },
    /// Run a script on a Colab runtime of its own, without GitHub.
    Job {
        #[command(subcommand)]
        cmd: JobCmd,
    },
    /// Serve read-only status tools over MCP on stdin/stdout, until stdin closes.
    Mcp {
        /// Systemd unit of the controller (defaults to runnerpoold-<config-stem>.service).
        #[arg(long)]
        unit: Option<String>,
    },
}

#[derive(Subcommand)]
enum JobCmd {
    /// Run a Python script and release the runtime when it ends, however it ends.
    Run {
        /// T4, L4, A100, ... Leave out for a CPU runtime.
        #[arg(long, value_parser = parse_gpu)]
        gpu: Option<String>,
        /// Ask for the high-memory machine shape.
        #[arg(long)]
        high_mem: bool,
        /// Stop the job after this long.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=1440))]
        max_minutes: u64,
        /// The script's path, or `-` to read it from standard input.
        script: PathBuf,
        /// Passed to the script.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List jobs that are running or were left over.
    List,
    /// Release runtimes of jobs that are no longer running.
    Sweep,
    #[command(hide = true)]
    Exec { name: String },
    #[command(hide = true)]
    Release { name: String },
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
    let cli = Cli::parse();
    let log = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_target(false);
    if matches!(cli.cmd, Cmd::Mcp { .. }) {
        // stdout carries the protocol and nothing else.
        log.with_ansi(false).with_writer(std::io::stderr).init();
    } else {
        log.with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout())).init();
    }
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
        Cmd::Job { cmd } => {
            let jobs = Jobs::new(cfg, &cli.config)?;
            let code = match cmd {
                JobCmd::Run { gpu, high_mem, max_minutes, script, args } => {
                    let shape = if high_mem { ColabShape::HighMem } else { ColabShape::Standard };
                    jobs.run(gpu, shape, max_minutes, &script, args).await?
                }
                JobCmd::Exec { name } => jobs.exec(&name).await?,
                JobCmd::Release { name } => jobs.release(&name).await.map(|()| 0)?,
                JobCmd::Sweep => jobs.sweep().await.map(|()| 0)?,
                JobCmd::List => jobs.print_list().await.map(|()| 0)?,
            };
            std::process::exit(code);
        }
        Cmd::Mcp { unit } => {
            let redactor = Redactor::new([read_root_secret(&cfg.token_file)?]);
            let host = LocalHost { controller_unit: unit.unwrap_or_else(|| default_unit_for_config(&cli.config)) };
            let status = Status::new(controller(cfg)?, host, redactor);
            let serving = mcp::serve(status, tokio::io::stdin(), tokio::io::stdout());
            let served = tokio::task::LocalSet::new().run_until(serving).await;
            if let Err(e) = &served {
                tracing::error!(error = %e, "MCP session failed");
            }
            // Not a return: a read still blocked on stdin would hold the runtime open.
            std::process::exit(served.is_err() as i32);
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
        Cmd::Usage { today, month, since, repo, json, unit, journal_file, no_live, jobs_per_workflow } => {
            let window = if today {
                UsageWindow::Today
            } else if month {
                UsageWindow::Month
            } else if let Some(s) = since {
                UsageWindow::Since(s)
            } else {
                UsageWindow::All
            };
            let bounds = resolve_window(&window);
            let unit_name = unit.unwrap_or_else(|| default_unit_for_config(&cli.config));
            let query = UsageQuery {
                window,
                unit: unit_name,
                repo_filter: repo,
                jobs_per_workflow_override: jobs_per_workflow,
                include_live: !no_live,
                journal_file,
            };
            let lines = read_log_lines(&query, bounds.since.as_deref()).await?;
            let live_ccu = if query.include_live { fetch_live_ccu(&cfg).await } else { Ok(None) };
            let report = build_report(&lines, &cfg, live_ccu, &query, bounds);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_text(&report));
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
