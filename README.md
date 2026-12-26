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
| Release binary size | under 10 MiB | 7.6 MiB |
| Additional persistent daemons | 0 | 0 (`runnerpoold` itself only) |
| Listening network ports | 0 | 0 |
| External database dependencies | 0 | 0 |

The idle figures were measured on P70 on 2026-12-22: `run --dry-run` with 15 s polling of the
real GitHub API and the host's systemd, two pools, no jobs, over 180 s. CPU includes the
`systemctl` calls it makes. The binary was the earlier test build installed there on
2026-12-19, not current `main`; current `main` used 7.5 MiB in a local dry run without systemd.
The size is that of a release build of `ea50e89`. In service on P70 on 2026-12-23, `e2450ea` with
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
| 6 | Integration with existing projects | **Started**: Dreaming's CI runs on RunnerPool ([status](#qualification-status)); the only repository in production |
| 7 | Rust controller service | **Merged**; in production on P70 for one repository, Dreaming, since 2026-12-24 ([status](#qualification-status)) |

## Security boundaries

Public-repository code must be treated as potentially untrusted. Do not execute unreviewed fork jobs on a persistent or privileged runner. Prefer GitHub-hosted runners for public pull requests. Any local untrusted workload requires a separately validated disposable isolation boundary, restricted networking, no host credentials or sensitive mounts, and a tightly scoped registration mechanism. The controller and its credentials must remain outside worker environments. Containers alone are not assumed to provide a sufficient hostile-workload boundary.

## Qualification status

**As of 2026-12-24.** The Rust controller runs as a systemd service on P70 and serves the CI of
one private repository, Dreaming, with the owner's approval: at most one container worker, 3 CPUs,
5 GiB, none kept idle. OmniLink's production CI still uses its own runner. No other repository
is authorized.

| Check | Host | Status | Evidence / limitation |
|---|---|---|---|
| Controller tests | CI | **Passed** | Unit and scenario tests, formatting, Clippy and `tests/check.sh` run on every push. |
| Container lifecycle | P70 | **Passed** 2026-12-21 | Revision `f0d379b`: worker online in 12 s with only its pool label, adopted after a controller restart, then retired with nothing left behind. The worker was idle; no job ran. |
| MicroVM lifecycle | P70 | **Passed** 2026-12-21 | Same revision and steps: one VM admitted by the memory check, online in 15 s, adopted, retired with nothing left behind. The VM was idle; admission under memory pressure was not tested. |
| Real job in a container | Friday | **Passed** 2026-12-20 | OmniLink workflow [#50587508825](https://github.com/Deep-Sixed/OmniLink/actions/runs/50587508825), 1,171 tests, on the earlier controller from PR #5. |
| MicroVMs | Friday | **Blocked** | AppArmor denied the required unprivileged user namespace. Its restrictions were kept. |
| Dry run | P70 | **Passed** 2026-12-23 | Revision `e2450ea`, as for every row below: one worker planned for a real queued job, nothing started. |
| Provisioning and real CI | P70 | **Passed** 2026-12-23 | Dreaming run [51424418118](https://github.com/Deep-Sixed/Dreaming/actions/runs/51424418118): worker started by the service, 145 tests, 0 skipped. The kernel limits on the container were 3 CPUs and 5 GiB. |
| Controller restart during a job | P70 | **Passed** 2026-12-23 | `systemctl restart`, then SIGKILL: the worker process was unchanged, the controller adopted it both times, and run [51424864992](https://github.com/Deep-Sixed/Dreaming/actions/runs/51424864992) passed. |
| Cancellation | P70 | **Passed** 2026-12-23 | During a job ([51425169156](https://github.com/Deep-Sixed/Dreaming/actions/runs/51425169156)): the worker exited by itself. Before pickup ([51446042758](https://github.com/Deep-Sixed/Dreaming/actions/runs/51446042758)): the idle worker was deregistered and stopped after the 300 s idle timeout. |
| Start after a host restart | P70 | **Passed** 2026-12-24 | Windows restarted with no Dreaming job running. The controller was up about 50 s after boot, started by the boot task without a sign-in; run [51533830002](https://github.com/Deep-Sixed/Dreaming/actions/runs/51533830002) then passed. |
| Multi-repository version, one repository | P70 | **Passed** 2026-12-24 | Commit `7c7106f`, serving Dreaming. A dry run planned one launch and started nothing. Run [51545415698](https://github.com/Deep-Sixed/Dreaming/actions/runs/51545415698) passed 145 tests across a controller restart and a SIGKILL. Cancelled during a job ([51546107798](https://github.com/Deep-Sixed/Dreaming/actions/runs/51546107798)) and before pickup ([51546304978](https://github.com/Deep-Sixed/Dreaming/actions/runs/51546304978)): no worker, container or registration file left. Not repeated: the host restart. |
| Cleanup | P70 | **Passed** | No worker unit, container or credential file left after any of these runs. |
| Production activation | P70, Dreaming only | **Authorized** 2026-12-23 | Active since 2026-12-24. Every other repository: not authorized. |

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
- Moving OmniLink's production CI onto RunnerPool needs the owner's approval.
- One controller can serve several repositories under a shared host budget
  ([how](controller/runnerpoold/README.md#several-repositories)). P70 runs that version with the
  standard launcher, for Dreaming only. Two or more repositories at once are covered by automated
  tests only.
- A host restart during an active job, and microVM workers running real jobs under this
  controller, are not yet qualified.
- Firecracker memory admission has allowed one VM live; refusing VMs under memory pressure is
  covered only by automated tests, which do not establish safe VM capacity on a host.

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

- Phase 0, the P70 hardware and virtualization audit: [docs/phase-0-p70-audit.md](docs/phase-0-p70-audit.md).
