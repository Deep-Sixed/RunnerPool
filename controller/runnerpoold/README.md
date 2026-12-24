# runnerpoold — the RunnerPool controller

Keeps disposable GitHub Actions workers matched to queued jobs, for one or more repositories,
on one host. Written in Rust
([ADR 0002](../../docs/adr/0002-controller-in-rust.md)); the workers are still started by the
tested bash launchers.

## What one pass does

Every `poll_interval_s` (15 s by default):

1. **Observe.** List the worker units (`systemctl`), every runner registration (all pages
   of the GitHub API), queued and in-progress jobs, and VM host-memory telemetry.
2. **Plan** (`src/reconcile.rs`, a pure function).
3. **Act**, one action at a time, and log the outcome.

| Situation | Action |
|---|---|
| Queued jobs for a pool's label exceed its starting + idle workers | Register and launch, within the pool's `max` and the host `budget`. When not all fit, one at a time to the pool with the fewest workers, then the one that launched least recently |
| Worker's runner not online `register_s` after the unit started | Stop it, delete its registration. If it has no registration at all, keep it while GitHub lists it as running a job or the job list is unknown |
| A job exceeds explicitly enabled `max_job_s` | Force stop only if `force_max_job = true`; duration starts at GitHub `started_at` |
| Idle workers above `min_idle`, no demand for `scale_in_idle_s` | Delete the registration first; stop the worker only if that worked |
| Registration of ours with no worker | Delete it (unless busy; then later) |
| Failed unit of ours | Clear the record |

Safety rules:

- **Unknown is not empty.** If the unit list can't be read, nothing happens. If a
  repository's runner list is incomplete, nothing is started, stopped or deregistered for it. If
  its job queue can't be read, its pools neither grow nor shrink. Other repositories carry on.
- **Starting workers count as supply**, so a job seen on several passes gets one worker.
- **Only owned workers are touched.** Names are `rp-<w|v|c>-<instance>-<pool>-<id>`. Workers
  from `runnerpool spawn` (`rp-w-HHMMSS-N`), other instances, production runners and personal
  Colab browser sessions are counted against caps where applicable but never stopped or deregistered.
- **Restarts lose nothing.** State is rebuilt from systemd and GitHub every pass. Workers
  are systemd units of their own and keep running while the controller is down.
- **The JIT config never touches a command line or a log**: it goes to a root-only 0600
  file that the launcher consumes.

## Several repositories

Give a pool its own `repo`; pools without one use the top-level `repo`. One controller, one
token and one budget serve them all.

- **`max` is per pool.** Workers of other pools count only against the budget. Workers that
  belong to no configured pool still count against every pool of their kind.
- **Nothing is reserved.** A pool may use the whole budget while the others are quiet. A busy
  worker is never stopped to make room, so another repository can wait for one job to finish,
  and an idle worker holds its place until `scale_in_idle_s`.
- **Different sizes:** a pool whose next worker does not fit is passed over, so a pool with
  large workers can wait behind small ones on a full host. Same-sized workers avoid this.
- **Moving or removing a pool:** wait until it has no workers. To move it to another repository,
  rename it too. A worker whose pool is gone is kept and counted; `runnerpool stop-local NAME`
  stops it.
- **The token** needs access to every repository listed, so a leak would expose all of them. It
  stays on the host and never reaches a worker.

### GitHub API use

One pass makes 3 requests per repository, plus 1 per queued or running workflow run (more past
100 items). At the default 15 s that is 720 an hour for each repository and 240 for each active
run. GitHub allows a user 5,000 an hour across all of their tokens. Three repositories leave room
for about 11 active runs; `poll_interval_s = 30` halves the use. Past the limit GitHub's state is
unknown, so nothing is started or stopped until it resets.

## Layout

| File | Role |
|---|---|
| `src/reconcile.rs` | The planner: observation in, actions out (local-first + Colab overflow) |
| `src/controller.rs` | Observe, plan, act; the service loop |
| `src/forge.rs` | `Forge` trait (job source and runner registry) and the GitHub REST client |
| `src/backend.rs` | `Backend` trait and the systemd + launcher implementation |
| `src/colab.rs` | Optional Google Colab Tunnel API client, OAuth2 refresh, and durable runtime manager |
| `src/config.rs` | TOML config and its validation |
| `src/model.rs` | Worker names, units, runners, secrets |
| `tests/scenarios.rs` | End-to-end scenarios: fake GitHub over HTTP, simulated host |
| `tests/multi_repo.rs` | The same with several repositories |
| `tests/colab.rs` | Local-first overflow, runtime reuse/drain, CCU floor, and throttle circuit-breaker scenarios |

A second job source (QuorumGit) implements `Forge`; another worker backend implements
`Backend`. Reconciliation does not change.

Budgets and singleton locks are **host-local**. Multiple hosts must use distinct routing
labels/capabilities unless an external fleet allocator coordinates global demand and capacity.
No fleet-wide cap is provided by this controller.

Each pool registers its custom `label` plus every entry in `capabilities` with GitHub. Demand
matching uses that same configured set, so a job requesting `self-hosted`, `linux`, `x64`, and
the pool label can only be counted when the worker is registered with all four. The Bash
launcher uses `RUNNER_CAPABILITIES` for its direct spawn paths.

`capabilities` and `RUNNER_CAPABILITIES` are empty by default, so a worker carries only its
pool label and only workflows that ask for that label can reach it. GitHub gives a job to any
runner carrying every label the job asks for, so with `self-hosted` registered a workflow asking
only for `self-hosted` could land on an experimental worker. Add extra labels to a pool only
after checking that no workflow outside the pool asks for a subset of them.

VM admission always reads Linux `MemAvailable`. Windows free-memory telemetry is optional and
disabled by default with `windows_memory_telemetry = false`; enable it only where
`powershell.exe` interop is deliberately available. With WSL interop disabled, Linux telemetry
remains the admission source and reflects the WSL VM memory limit.

## Optional Google Colab CPU overflow

Add a `[colab]` section and one or more `kind = "colab"` pools to absorb burst demand when
local containers/microVMs are saturated ([ADR 0003](../../docs/adr/0003-colab-cpu-backend-feasibility.md)):

- **Local first:** a `kind = "colab"` pool may share `(repo, label)` (with identical
  `capabilities`) with one local pool; local workers are planned first and Colab launches
  strictly for `queued - local_absorbed`. `min_idle` is always `0`.
- **Decoupled lifecycle:** Colab runtimes (`standard` or `highmem`) are reused across
  disposable single-job UID-isolated JIT runners (`rp-w<seq>`) while demand persists, then
  unassigned automatically once idle past `idle_drain_s` or past `max_runtime_s` without
  interrupting active jobs.
- **Safety:** zero-retry `assign` with `throttle_cooldown_s` circuit breaker on HTTP 503/412,
  strict positive `min_compute_units` balance floor, fail-closed `unknown != empty` inventory
  check, durable `0600` owned-endpoint state (personal browser sessions are never touched),
  and host-only `0400`/`0600` Google OAuth2 credentials that never enter worker units or VMs.

## Build and test

```bash
cargo test
```

```bash
cargo build --release
```

The binary is `target/release/runnerpoold`.

## Qualify on a host (in this order)

Production workflows don't ask for the experimental labels in the example config, so none
of these steps can take a production job.

1. Install the binary to `/usr/local/sbin/runnerpoold`, the updated `controller/runnerpool`
   to `/usr/local/sbin/runnerpool`, and a config at `/etc/runnerpool/runnerpoold.toml`
   (from `runnerpoold.toml.example`).
2. Check the config:

   ```bash
   runnerpoold check-config
   ```

3. One read-only pass. It prints the plan and changes nothing:

   ```bash
   runnerpoold once
   ```

4. Run as a service in dry-run mode, and watch the plans in the journal:

   ```bash
   runnerpoold run --dry-run
   ```

5. Live, on the experimental labels: install `runnerpoold.service` and enable it.

Rollback at any point: `systemctl disable --now runnerpoold`, then use
`runnerpool autoscale` as before. Workers it started keep running until their job ends, and
`runnerpool stop NAME` stops one by hand.
