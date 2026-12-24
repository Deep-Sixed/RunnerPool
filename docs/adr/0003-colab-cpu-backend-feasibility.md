# ADR 0003: Google Colab as an optional elastic CPU overflow backend

**Status:** Implemented (Draft PR on `feat/colab-cpu-backend`) — Gates G0, G1, G2, and G3 partial qualification completed on 2026-12-24; owner authorized moving from standalone synthetic harnesses directly into `runnerpoold` implementation so real RunnerPool workers serve as the live qualification environment (starting on private `Deep-Sixed/RunnerPool-Qualification`).

## Context

RunnerPool is a lightweight, demand-driven Rust control plane (`runnerpoold`, [ADR 0002](0002-controller-in-rust.md)) on P70-WSL (4 cores / 8 threads, 18 GB WSL cap), serving trusted private repositories with rootless Podman containers and Firecracker microVMs ([ADR 0001](0001-worker-isolation-backend.md)). Local hardware capacity bounds how many CI jobs can run in parallel before thermal or memory saturation.

**Primary objective:** Integrate an existing paid Google Colab subscription (subscription-first, no additional API billing, no GCP billing account creation) directly into `runnerpoold` as **optional, elastic CPU-only overflow capacity** for disposable GitHub Actions JIT runners when local compute is saturated.

## Decision

Implement `kind = "colab"` as an optional compute backend directly inside `runnerpoold` with **zero new Cargo dependencies** and **zero extra persistent daemons**:

1. **Local-first, demand-driven two-phase scheduling (`src/reconcile.rs`):**
   - Local pools (`container`, `vm`) absorb queued jobs first. A `kind = "colab"` pool may share `(repo, label)` (with identical `capabilities`) with one local pool; Colab provisions strictly for `overflow_queued = queued - (local_starting + local_idle + local_launched)`.
   - `min_idle` is forced to `0` for all Colab pools so idle burn is `0.00 CCU/hr`.
   - `pool.max` and `colab.max_runtimes` are configurable safety ceilings, never provisioning targets.
2. **Decoupled runtime & worker lifecycles (`src/colab.rs`, `controller/colab/runnerpool-colab-worker`):**
   - Each GitHub Actions runner remains a **single-use, disposable JIT worker** running under a fresh unprivileged Linux UID (`rp-w<seq>`) with `0700` home/runner/tmp, `0600` `.jit` shredded before `exec`, and immediate full process/workspace/user removal on exit or `SIGTERM`.
   - The underlying Colab CPU runtime (`standard` baseline `0.08 CCU/hr` or `highmem` `0.26 CCU/hr`) is **reused** across concurrent and sequential disposable workers while eligible overflow demand exists, avoiding VM-churn throttling observed in Gate 3.
   - Once all live workers on an owned runtime exit, `runnerpoold` drains and unassigns the runtime automatically after `idle_drain_s` (or immediately when past `max_runtime_s`) without ever interrupting an active job.
   - Each `rp-c-*` transient systemd unit runs a stdlib-only Python supervisor (`controller/colab/runnerpool-colab-worker`) on its own Jupyter kernel so sibling workers on the same runtime execute truly concurrently and delete only their own kernel on exit.
3. **Fail-closed safety, credential isolation, and throttling protection:**
   - **Pure-Rust Tunnel API client (`src/colab.rs`):** queries `/tun/m/assignments` and `/tun/m/ccu-info` directly (avoiding `colab-cli`'s defect where `colab sessions` exits `0` on auth failure), verifying `assignments.len() == ccu.assignmentsCount`. Any auth error, HTTP error, parse error, or count mismatch returns `Err` so reconciliation sees `obs.colab = None` (`unknown != empty`).
   - **Zero-retry `assign` + circuit breaker:** `/tun/m/assign` uses strictly 0 retries. HTTP `503` or `412` returns `LaunchError::Throttled`, skips remaining Colab launches in the pass, deletes the unused GitHub JIT registration, and pauses new runtime allocations for `throttle_cooldown_s` (default `1800 s`) while still allowing placement onto already-warm runtime slots.
   - **Strict positive CCU balance floor:** `min_compute_units` must be `> 0` (default `50.0`); below the floor, new provisioning fails closed so the account never drops to `0` and reverts to Colab free-tier restrictions.
   - **Foreign session non-interference & reboot durability:** owned endpoints and active provider cooldown deadlines are persisted atomically in a reboot-safe `0600` state file (`/var/lib/runnerpool/colab-runtimes.json`, `StateDirectory=runnerpool`) scoped by controller `instance`, and failed state persistence after a new `assign` immediately rolls back (`unassign`) only the newly created endpoint. Dry-run passes (`once` without `--apply`, `run --dry-run`) are strictly read-only. Personal Colab browser sessions are never used or unassigned.
   - **Credential isolation:** the root-owned `0400`/`0600` Google `authorized_user` OAuth2 JSON file stays strictly on the controller host and never enters worker units or Colab VMs. Only short-lived runtime proxy tokens and single-use GitHub JIT configs reach `rp-c-*` units via `0600` files shredded before network connect.

## Verified qualification evidence (Gates G0–G3)

All evidence below was verified on `LenovoP70` with zero modifications to production repositories or services (artifacts in `/home/jarvis/colab-t4-test/`):

### Gate 0 — Policy, auth, and `unknown != empty` (PASS)
- Google Colab ToS (`tos_v6.html`, 2026-08-13) and FAQ (`faq.html`): paid subscriptions with positive CCU balance explicitly lift free-tier restrictions on distributed computing workers and SSH; exhausting balance (`0`) immediately reverts to free-tier prohibitions; third-party access / account sharing is prohibited (trusted single-owner private repositories only); runtime deletion frequency is rate-limited by an unpublished threshold.
- Headless OAuth2 refresh via `0400`/`0600` `authorized_user` JSON works with zero D-Bus, display, or `gcloud` dependency; direct Tunnel API inventory passed 5/5 fail-closed checks (`g0_retest.json`). Public API (`colaboratory.googleapis.com`) returned `403` without separate GCP API activation; Tunnel API (`colab.research.google.com/tun/m/*`) succeeded.

### Gate 1 — Single CPU runtime hardware & isolation (PASS)

| Metric | Standard CPU (`standard`) | High-RAM CPU (`highmem`) |
|---|---|---|
| vCPUs / Model | 2 vCPUs (Intel Xeon 2.20 GHz) | 8 vCPUs (AMD EPYC 7B12 2.25 GHz) |
| Physical RAM / Disk | 12.67 GiB / 225.83 GiB | 50.99 GiB / 225.83 GiB |
| Quoted burn rate | `0.08 CCU/hr` | `0.26 CCU/hr` (`3.25×`) |
| `assign` / `unassign` latency | `~2.7 s` / `0.40 s` | `~2.7 s` / `0.38 s` |
| Namespace / container isolation | Blocked (`Seccomp: 2`, no `unshare`, read-only cgroups, no `hidepid`) | Same |
| Distinct Linux UIDs (`0700` homes) | Supported (`useradd` + `su`) | Supported |

### Gate 2 — Single disposable GitHub Actions JIT worker & workload audit (PASS)
- Private qualification repo `Deep-Sixed/RunnerPool-Qualification` (`runnerpool-colab-exp` label, `actions-runner v2.339.1`):
  - **Standard CPU (1 worker):** `28 s` job execution, `53.80 s` total runtime, `62.1%` avg CPU, `0.001196` est. CCU/job (`836 jobs/CCU`) — **53.3% cheaper** than High-RAM for 1 worker.
  - **High-RAM CPU (1 worker):** `20 s` job execution, `35.43 s` total runtime, `11.5%` avg CPU, `0.002558` est. CCU/job (`391 jobs/CCU`).
  - Mid-job cancellation and artifact retrieval passed with `0` leaked sessions or registrations.
- **Workload compatibility audit (8 private `Deep-Sixed` repos):**
  - Compatible unchanged: `Dreaming`, `CareerSignal-old` (Linux matrix), non-Docker `mcp-context-forge` jobs.
  - Incompatible unchanged (must remain local): `OmniLink` and `Nexus` (require `bwrap --unshare-all` / unprivileged user namespaces). Future workflow splitting may offload non-sandbox unit jobs while keeping sandbox/browser jobs pinned local.

### Gate 3 — Packing & VM-churn discovery (Partial Pass → architectural pivot)
- Standard CPU `2w` packing on 1 runtime vs `1w`:
  - Short jobs: `+40%` jobs/hr (`66.9 → 93.8`), `-35.4%` est. CCU/job (`0.001196 → 0.000772`).
  - Sustained CPU jobs: `+23%` jobs/hr (`39.8 → 48.9`), `-19.1%` est. CCU/job (`0.001920 → 0.001553`).
  - Active cross-worker isolation assertions (`/home/rp-w*`, `/proc/<pid>/environ`) passed 100%.
- Creating/deleting 12 ephemeral VMs in ~39 minutes triggered instant `0.44–0.82 s` `HTTP 503` refusals consistent with Google's unpublished runtime-deletion throttling — directly motivating the decoupled runtime-reuse lifecycle and zero-retry circuit breaker implemented in `runnerpoold`.
- Colab balance updates post asynchronously in delayed batches (`390.2610 → 390.2579` across short runs); operational telemetry on real workloads will reconcile long-run billing and determine when High-RAM outperforms Standard under multi-worker packing.

## Lightweight architecture audit (`AGENTS.md`)

- **Release binary size (`cargo build --release --locked`):** `7.94 MiB` (`8,320,464 bytes`, target `< 10 MiB`).
- **Measured daemon RSS during live qualification:** `10.0 MiB` idle (`10,236 KiB`), `10.2 MiB` post-load (`10,444 KiB`, target `< 20 MiB`).
- **New Cargo dependencies:** `0` (`Cargo.toml` and `Cargo.lock` unchanged; reuses existing `reqwest`, `serde`, `tokio`, `rand`, `thiserror`).
- **Extra persistent daemons / listening ports / external databases:** `0`.
- **Host Python dependencies for `runnerpool-colab-worker`:** `0` (uses Python 3 standard library only; transient per-worker systemd unit exits when the job ends).
- **Idle overhead when Colab is disabled (`[colab]` omitted):** `0` network calls, `0` resident state.
- **Idle overhead when Colab is enabled and queue is empty:** 2 tiny JSON HTTPS GETs per poll (`assignments` + `ccu-info`), `0.00 CCU/hr` (`min_idle = 0`).

## Live controller qualification (`Deep-Sixed/RunnerPool-Qualification`)

Verified on `LenovoP70` with the compiled `runnerpoold` release binary, `controller/runnerpool`, and `controller/colab/runnerpool-colab-worker` (evidence saved outside the repo at `/home/jarvis/colab-t4-test/live_runnerpoold_qual.json`):

- **`check-config` & `once` dry-run:** Passed (`rc=0`); verified strictly read-only (`state_file_created=false`, `state_dir_created=false`).
- **Wave 1 (2 concurrent `synth` jobs packed on 1 Standard CPU runtime `m-s-usw1c6-1pebvzadp0k8r`):** Runs `51625883750` (`rp-c-p70q-cb-qw3c729s`) and `51625889611` (`rp-c-p70q-cb-uzmniepr`) both completed `conclusion=success` concurrently (`queue_s = 32–34 s`, `exec_s = 40 s`).
- **Wave 2 (sequential job reusing the same warm runtime):** Run `51626116344` (`rp-c-p70q-cb-zwo74nlk`) reused `m-s-usw1c6-1pebvzadp0k8r` with zero new `/tun/m/assign` calls and completed `conclusion=success` with half the queue latency (`queue_s = 17 s`, `exec_s = 30 s`).
- **Live idle retirement & automatic runtime drain:** Excess idle worker `rp-c-p70q-cb-tnzxvf8v` was cleanly deregistered and stopped via `Action::Retire`, and after `idle_drain_s = 30 s` with zero live workers the controller automatically executed `Action::DrainColabRuntime` (`0.37 s`).
- **Post-run independent audit:** `0` Colab assignments (`count_consistent=true`, `rate_hourly=0.0`, balance `390.2579 → 390.2552` CCU), `0` GitHub runners, `0` systemd units, `0` leftover `.jit`/`.colab` files.

## Consequences & rollout

- **No production impact:** Production services, Dreaming's config, and production workflows remain untouched.
- **Rollout path:** Qualify live `runnerpoold` with `Deep-Sixed/RunnerPool-Qualification` first (`runnerpool-colab-exp`), verify real job throughput, runtime reuse, idle drain, and CCU reconciliation, then progressively opt in compatible private repository workloads with explicit owner approval.
