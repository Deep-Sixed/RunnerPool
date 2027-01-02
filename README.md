# RunnerPool

A control plane for elastic, isolated, self-hosted GitHub Actions runner pools on local compute infrastructure.

## Problem

A fixed runner fleet can serialize independent CI jobs and leave compute idle when demand drops. RunnerPool provisions disposable workers on demand, with bounded concurrency and predictable cleanup.

## Initial design

- Pool: a resource-budgeted collection of workers on a compute host.
- Bank: a logical subdivision of a pool with common OS, image, labels and trust policy.
- Worker: an isolated, preferably single-job GitHub Actions runner.
- Controller: reconciles queued demand, capacity, provisioning, registration, retirement and failures.

Here, **elastic** means the controller adds disposable workers when queued demand exceeds
available capacity and retires them after the configured idle timeout, within concurrency and
resource limits.

## Lightweight architecture constraint

RunnerPool must remain a lightweight, resource-efficient control plane for elastic, isolated,
self-hosted GitHub Actions runner pools. It manages compute resources; it must not become a
significant consumer of them. This is a permanent constraint; [AGENTS.md](AGENTS.md) carries
it for coding agents.

| Component | Direction |
|---|---|
| Controller | One compiled Rust binary |
| Configuration | One simple TOML file |
| State | Minimal local state; no external database |
| Scheduling | Driven by the GitHub Actions queue; [standalone Colab jobs](controller/runnerpoold/README.md#standalone-colab-jobs) are optional and started by hand or by a script |
| Container isolation | Podman |
| MicroVM isolation | Firecracker, optional |
| Resource management | CPU, memory and worker admission limits |
| Service management | Native systemd |
| Observability | Structured logs through journald |
| Dependencies | The absolute minimum |
| Management UI | None |
| Network services | No listening ports |
| AI assistants | [Read-only MCP](controller/runnerpoold/README.md#read-only-mcp-interface) on stdin/stdout, run on demand |

Not part of RunnerPool: Kubernetes or Kubernetes-style abstractions; Redis, PostgreSQL or
message brokers; web dashboards; additional daemons or background services; distributed
scheduling or consensus; mandatory monitoring infrastructure; plugin frameworks or other
abstraction layers without a concrete need.

- Reuse existing host infrastructure wherever possible.
- Prioritize correctness, security, predictable resource use, operational simplicity and
  maintainability over new features.
- Any architectural addition must show a concrete operational requirement and justify its
  resource and maintenance cost. Significant scope expansion needs explicit owner approval.
- The controller should use negligible resources when idle and leave the most CPU and memory
  for CI workloads, but never at the expense of security, isolation or lifecycle correctness.

Resource targets for the controller:

| Metric | Target | Measured |
|---|---|---|
| Idle memory (RSS) | under 20 MiB | 10.0 MiB |
| Average idle CPU | under 0.5 % of one logical core | 0.08 % |
| Release binary size | under 10 MiB | 8.69 MiB |
| Additional persistent daemons | 0 | 0 (`runnerpoold` itself only) |
| Listening network ports | 0 | 0 |
| External database dependencies | 0 | 0 |

The idle figures were measured on P70 on 2026-12-22: `run --dry-run` with 15 s polling of the
real GitHub API and the host's systemd, two pools, no jobs, over 180 s. CPU includes the
`systemctl` calls it makes. The binary was the earlier test build installed there on
2026-12-19, not current `main`; current `main` used 7.5 MiB in a local dry run without systemd.
The size is that of a local release build with the MCP interface, 2026-12-27. In service on P70 on 2026-12-23, `e2450ea` with
one pool used 7 MB of memory and 0.07 % of one core over about two hours, including several
worker launches.

## Investigation tracks

| # | Track | State |
|---|---|---|
| 1 | Host baseline: CPU, RAM, storage, virtualization, nested virtualization | **Done** ([Phase 0 audit](docs/phase-0-p70-audit.md)) |
| 2 | Compare runner services, rootless containers, VMs and microVMs | **Done for containers and Firecracker microVMs under WSL 2** ([ADR 0001](docs/adr/0001-worker-isolation-backend.md)); Windows-native virtualization not evaluated |
| 3 | GitHub job events, ephemeral registration, just-in-time runner config | **Done**: single-use JIT runners, one label each, deleted after the job |
| 4 | Bounded pool implementation and benchmarks | **Done** for containers (1–4 workers, [w1–w4](docs/benchmarks/)) and microVMs (single jobs, [micro-benchmarks](docs/benchmarks/)) |
| 5 | Failure recovery, cancellation, credential lifetime, isolation, resource exhaustion | **Partly done**: cleanup, egress and credential handling verified; cancellation and controller restart verified with real jobs; a host restart during a job and exhaustion not tested |
| 6 | Integration with existing projects | **Started**: Dreaming's CI and part of OmniLink's run on RunnerPool ([status](#qualification-status)) |
| 7 | Rust controller service | **Merged**; in production on P70 since 2026-12-24, for Dreaming and since 2026-12-25 also for OmniLink, and on a VPS since 2026-12-27 ([status](#qualification-status)) |

## Security boundaries

Public-repository code must be treated as potentially untrusted. Do not execute unreviewed fork jobs on a persistent or privileged runner. Prefer GitHub-hosted runners for public pull requests. Any local untrusted workload requires a separately validated disposable isolation boundary, restricted networking, no host credentials or sensitive mounts, and a tightly scoped registration mechanism. The controller and its credentials must remain outside worker environments. Containers alone are not assumed to provide a sufficient hostile-workload boundary.

## Qualification status

**As of 2027-01-01.** Two Rust controllers run as systemd services, each with its own pools. The one
on P70 serves two private repositories, Dreaming and OmniLink. Their local container workers share
one budget of 3 CPUs and 5 GiB, with none kept idle. OmniLink's worker takes `test-local` jobs (browser, sandbox and Vault
tests). The one on a small VPS, since 2026-12-27, starts the Colab workers for OmniLink's `test-core`
jobs ([ADR 0003](docs/adr/0003-colab-cpu-backend-feasibility.md)), so those do not need P70, and since
2027-01-01 has one 1 CPU, 1 GiB container worker for sync-type jobs. The controllers do not
coordinate: no label is served by both, and their `max_runtimes` add up to one more than the Colab
plan allows, so the later of two competing requests is refused and waits out the cooldown.
OmniLink's two fixed runners, on Friday and P70, were removed on 2026-12-27, so the controllers are
the only source of its self-hosted workers.

| Check | Host | Status | Evidence / limitation |
|---|---|---|---|
| Controller tests | CI | **Passed** | Unit and scenario tests, formatting, Clippy and `tests/check.sh` run on every push. |
| Container lifecycle | P70 | **Passed** 2026-12-21 | Revision `f0d379b`: worker online in 12 s with only its pool label, adopted after a controller restart, then retired with nothing left behind. The worker was idle; no job ran. |
| MicroVM lifecycle | P70 | **Passed** 2026-12-21 | Same revision and steps: one VM admitted by the memory check, online in 15 s, adopted, retired with nothing left behind. The VM was idle; admission under memory pressure was not tested. |
| Real job in a container | Friday | **Passed** 2026-12-20 | OmniLink workflow [#50587508825](https://github.com/Deep-Sixed/OmniLink/actions/runs/50587508825), 1,171 tests, on the earlier controller from PR #5. |
| MicroVMs | Friday | **Blocked** | AppArmor denied the required unprivileged user namespace. Its restrictions were kept. |
| Dry run | P70 | **Passed** 2026-12-23 | Revision `e2450ea`, as for the rows below unless they say otherwise: one worker planned for a real queued job, nothing started. |
| Provisioning and real CI | P70 | **Passed** 2026-12-23 | Dreaming run [51424418118](https://github.com/Deep-Sixed/Dreaming/actions/runs/51424418118): worker started by the service, 145 tests, 0 skipped. The kernel limits on the container were 3 CPUs and 5 GiB. |
| Controller restart during a job | P70 | **Passed** 2026-12-23 | `systemctl restart`, then SIGKILL: the worker process was unchanged, the controller adopted it both times, and run [51424864992](https://github.com/Deep-Sixed/Dreaming/actions/runs/51424864992) passed. |
| Cancellation | P70 | **Passed** 2026-12-23 | During a job ([51425169156](https://github.com/Deep-Sixed/Dreaming/actions/runs/51425169156)): the worker exited by itself. Before pickup ([51446042758](https://github.com/Deep-Sixed/Dreaming/actions/runs/51446042758)): the idle worker was deregistered and stopped after the 300 s idle timeout. |
| Start after a host restart | P70 | **Passed** 2026-12-24 | Windows restarted with no Dreaming job running. The controller was up about 50 s after boot, started by the boot task without a sign-in; run [51533830002](https://github.com/Deep-Sixed/Dreaming/actions/runs/51533830002) then passed. |
| Multi-repository version, one repository | P70 | **Passed** 2026-12-24 | Commit `7c7106f`, serving Dreaming. A dry run planned one launch and started nothing. Run [51545415698](https://github.com/Deep-Sixed/Dreaming/actions/runs/51545415698) passed 145 tests across a controller restart and a SIGKILL. Cancelled during a job ([51546107798](https://github.com/Deep-Sixed/Dreaming/actions/runs/51546107798)) and before pickup ([51546304978](https://github.com/Deep-Sixed/Dreaming/actions/runs/51546304978)): no worker, container or registration file left. Not repeated: the host restart. |
| OmniLink `test-local` on a test label | P70 | **Passed** 2026-12-25 | For this and the OmniLink and two-repository rows below: the later build with Colab support, revision not recorded. Runs [51734652022](https://github.com/Deep-Sixed/OmniLink/actions/runs/51734652022) and [51736398658](https://github.com/Deep-Sixed/OmniLink/actions/runs/51736398658): Python 3.12 (twice), 3.13 and 3.14, each 128 tests, 0 skipped. |
| Two repositories sharing the budget | P70 | **Passed** 2026-12-25 | Dreaming run [51736493889](https://github.com/Deep-Sixed/Dreaming/actions/runs/51736493889) was queued while an OmniLink job held the whole budget and two more OmniLink jobs were waiting. It got the next free slot after about 11.5 min and passed; the OmniLink jobs then followed. |
| Cancellation, OmniLink | P70 | **Passed** 2026-12-25 | During the browser tests ([51741545164](https://github.com/Deep-Sixed/OmniLink/actions/runs/51741545164)): worker gone within 20 s, no container, volume or credential file left. Before pickup: not repeated for this pool. |
| OmniLink `test-local` on the production labels | P70 | **Passed** 2026-12-25 | Beside both existing runners ([51766909256](https://github.com/Deep-Sixed/OmniLink/actions/runs/51766909256)), then its first production job, on a push to `main` ([51767659114](https://github.com/Deep-Sixed/OmniLink/actions/runs/51767659114)). Each: 128 tests, 0 skipped. |
| Cleanup | P70 | **Passed** | No worker unit, container or credential file left after any of these runs. |
| Production activation, Dreaming | P70 | **Authorized** 2026-12-23 | Active since 2026-12-24. |
| Production activation, OmniLink `test-local` | P70 | **Authorized** 2026-12-25 | Active since 2026-12-25, one local worker. |
| Sole source of OmniLink workers | P70 | **Passed** 2026-12-27 | After the fixed runners were removed: runs [52012966306](https://github.com/Deep-Sixed/OmniLink/actions/runs/52012966306) (attempt 2) and [52068974539](https://github.com/Deep-Sixed/OmniLink/actions/runs/52068974539). 6 `test-local` jobs on 6 local workers and 6 `test-core` jobs on 6 Colab workers, all passed. |
| `test-local` stays off Colab | P70 | **Passed** 2026-12-27 | Same runs: for about 5 min a Colab slot was free while `test-local` jobs waited, and none moved there. Not tested: the host being down. |
| Two repositories, local and Colab at once | P70 | **Passed** 2026-12-27 | Dreaming run [52069016327](https://github.com/Deep-Sixed/Dreaming/actions/runs/52069016327) waited 12 min, took the next local slot ahead of waiting OmniLink jobs, and passed while OmniLink jobs ran on Colab. |
| Nothing left when the queue is empty | P70 | **Passed** 2026-12-27 | After those 13 jobs: no worker unit, container, volume or credential file, both Colab runtimes released, and a read-only pass planned no action. |
| OmniLink's Colab pool on a second controller | VPS | **Passed** 2026-12-27 | Run [52068974539](https://github.com/Deep-Sixed/OmniLink/actions/runs/52068974539) attempt 3: 3 `test-core` jobs on Colab workers started by the VPS, 3 `test-local` jobs on P70, all passed; both runtimes released. Not tested: P70 being off. |
| Small container worker beside other services | VPS | **Passed** 2027-01-01 | Run [53198554896](https://github.com/Deep-Sixed/OmniLink/actions/runs/53198554896), without secrets: online in 10 s, job done in 32 s, memory peak 667 MiB, host ports and files unreachable from the job, nothing left behind. With a secret: run [53205842230](https://github.com/Deep-Sixed/OmniLink/actions/runs/53205842230), a real sync that found its import already open and stopped in 13 s; afterwards the token was not found in the job log, worker storage, temporary directories or the journal. Not tested: a sync that pushes a new import, a host restart. |

Historical P70 backend and benchmark evidence is recorded in the [Phase 1 log](docs/phase-1-log.md),
[Phase 1E](docs/phase-1e-firecracker.md) and [benchmarks](docs/benchmarks/). They
predate the Rust controller.

**Implemented** (`controller/`):

- `runnerpool`: a controller for single-use JIT workers: spawn, autoscale on queued jobs,
  stop, reap, metrics sampling and reports. Container workers are rootless Podman as
  `rp-worker` (uid 2002); microVM workers are Firecracker under the jailer as `rp-vm`
  (uid 2003).
- Host setup: users, resource caps, and outbound rules that allow public hosts only, for
  both worker uids.
- MicroVM image build, launcher, and probes.
- `runnerpoold` (Rust, [`controller/runnerpoold/`](controller/runnerpoold/)): the
  controller that is meant to replace `runnerpool autoscale`. It still uses `runnerpool` to
  launch and stop workers.

**Historical P70 backend tests** (see [the Phase 1 log](docs/phase-1-log.md),
[Phase 1E](docs/phase-1e-firecracker.md) and [benchmarks](docs/benchmarks/)): 14 real
OmniLink jobs in containers and 4 in microVMs, all passed with nothing left behind;
egress blocking for both uids; concurrency 1–4; CPU, memory and disk micro-benchmarks.

**Decision:** [ADR 0001](docs/adr/0001-worker-isolation-backend.md) (accepted):
containers for trusted CI, microVMs for untrusted or higher-risk work.

**Remaining gates before wider production use:**

- Untrusted public pull requests stay on GitHub-hosted runners until the owner decides
  otherwise.
- Any repository other than Dreaming and OmniLink needs the owner's approval
  ([how to add one](docs/onboarding-a-repository.md)).
- One controller can serve several repositories under a shared host budget
  ([how](controller/runnerpoold/README.md#several-repositories)). P70 does this for two, with one
  local worker at a time. Local workers of several repositories running at once, and three or more
  repositories, are covered by automated tests only.
- A host restart during an active job, and microVM workers running real jobs under this
  controller, are not yet qualified.
- Firecracker memory admission has allowed one VM live; refusing VMs under memory pressure is
  covered only by automated tests, which do not establish safe VM capacity on a host.
- [`controller/small-host/`](controller/small-host/): setup for a small shared Linux server with one
  light container worker and Colab workers, and no microVMs.

### OmniLink's `test-local` on P70

Completed production-label jobs on 2026-12-25, from the Actions API. The fixed runner and the
RunnerPool worker shared the host and were usually busy at the same time. "After" is after the
[memory settings](docs/wsl2-connection-timeouts.md) were applied at 13:24 UTC.

| Runner | Before: jobs, mean (range) | After: jobs, mean (range) |
|---|---|---|
| RunnerPool worker (3 CPUs, 5 GiB) | 7, 13.3 min (12.4–15.3) | 5, 13.2 min (12.7–13.7) |
| Fixed runner on P70 | 8, 12.2 min (11.4–12.9) | 5, 11.7 min (10.8–12.7) |

All 25 passed. Six more were cancelled by newer pushes. This holds for the split `test-local` job only.
A branch from before OmniLink split its CI asks for the same labels but runs the whole suite in one
job. That is much slower on P70 and holds the shared budget until it ends.

## Rust controller

`runnerpoold` is the Rust control plane. It keeps the planner pure and separates
GitHub job/registration access from the systemd and Bash worker backend. Worker ownership is
instance-qualified. Budgets and the singleton lock are host-local; fleet-wide capacity
coordination is not implemented. Pool CPU and memory commitments are passed to the launcher,
and Firecracker starts are deferred when host-memory telemetry does not show enough headroom.

See the [`runnerpoold` operator and build notes](controller/runnerpoold/README.md) and
[ADR 0002](docs/adr/0002-controller-in-rust.md).

`tests/check.sh` runs shell syntax checks, ShellCheck and the security invariants (egress
coverage for every worker uid, among others). CI also runs `cargo fmt --check`, Clippy with
warnings denied, and `cargo test --locked` for `controller/runnerpoold` on every push.

- WSL 2 hosts, connection timeouts from fragmented memory: [docs/wsl2-connection-timeouts.md](docs/wsl2-connection-timeouts.md).
- Phase 0, the P70 hardware and virtualization audit: [docs/phase-0-p70-audit.md](docs/phase-0-p70-audit.md).
