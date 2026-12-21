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
| Scheduling | Driven by the GitHub Actions queue |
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
| Idle memory (RSS) | under 20 MiB | 7.5 MiB, local dry run |
| Average idle CPU | under 0.5 % of one logical core | about 0.02 %, local dry run |
| Release binary size | under 10 MiB | 7.6 MiB |
| Additional persistent daemons | 0 | 0 (`runnerpoold` itself only) |
| Listening network ports | 0 | 0 |
| External database dependencies | 0 | 0 |

The idle figures come from a 3-minute `run --dry-run` of the release build (commit `ea50e89`)
against a stub GitHub API in a container without systemd, so they are indicative only; they
still need measuring on the target host.

## Investigation tracks

| # | Track | State |
|---|---|---|
| 1 | Host baseline: CPU, RAM, storage, virtualization, nested virtualization | **Done** ([Phase 0 audit](docs/phase-0-p70-audit.md)) |
| 2 | Compare runner services, rootless containers, VMs and microVMs | **Done for containers and Firecracker microVMs under WSL 2** ([ADR 0001](docs/adr/0001-worker-isolation-backend.md)); Windows-native virtualization not evaluated |
| 3 | GitHub job events, ephemeral registration, just-in-time runner config | **Done**: single-use JIT runners, one label each, deleted after the job |
| 4 | Bounded pool implementation and benchmarks | **Done** for containers (1–4 workers, [w1–w4](docs/benchmarks/)) and microVMs (single jobs, [micro-benchmarks](docs/benchmarks/)) |
| 5 | Failure recovery, cancellation, credential lifetime, isolation, resource exhaustion | **Partly done**: cleanup, egress and credential handling verified; cancellation and exhaustion not systematically tested |
| 6 | Integration with existing projects | **Not started**: waits for the gates below |
| 7 | Rust controller service | **In consolidation**: local implementation and regression checks only; no P70 or production qualification |

## Security boundaries

Public-repository code must be treated as potentially untrusted. Do not execute unreviewed fork jobs on a persistent or privileged runner. Prefer GitHub-hosted runners for public pull requests. Any local untrusted workload requires a separately validated disposable isolation boundary, restricted networking, no host credentials or sensitive mounts, and a tightly scoped registration mechanism. The controller and its credentials must remain outside worker environments. Containers alone are not assumed to provide a sufficient hostile-workload boundary.

## Qualification status

**Checkpoint: 2026-12-20.** RunnerPool has passed trusted container qualification on Friday.
The controller is installed there but stopped and disabled; installed qualification artifacts
remain. No production runner routing was changed. Production activation has not been authorized.
This table records the accepted PR #5 qualification baseline before this local PR #6
consolidation; it is not qualification evidence for the consolidated source.

| Track | Status | Evidence / limitation |
|---|---|---|
| Rust controller tests | **Passed** | 22/22 tests; formatting, release build and `tests/check.sh` passed. |
| Trusted container execution | **Passed** | OmniLink workflow [#50587508825](https://github.com/Deep-Sixed/OmniLink/actions/runs/50587508825) passed 1,171 tests on Friday. The experimental worker was reconciled and removed. |
| Firecracker installation | **Complete** | Firecracker 1.18.0 and guest artifacts are installed on Friday. |
| Firecracker functional qualification | **Blocked** | Friday's AppArmor policy denied the required unprivileged user namespace before VM creation. AppArmor restrictions were preserved. |
| Firecracker lifecycle and memory admission | **Not qualified** | No VM launched on Friday, so controller-driven VM lifecycle and live memory admission remain unverified there. |
| Production activation | **Not authorized** | Friday's controller is inactive and disabled; `VM_MAX=0`. Existing production runners remain separate. |

Historical P70 backend and benchmark evidence is recorded in the [Phase 1 log](docs/phase-1-log.md),
[Phase 1E](docs/phase-1e-firecracker.md) and [benchmarks](docs/benchmarks/). Those results do
not qualify Friday's Firecracker controller path.

**Implemented** (`controller/`):

- `runnerpool`: a controller for single-use JIT workers: spawn, autoscale on queued jobs,
  stop, reap, metrics sampling and reports. Container workers are rootless Podman as
  `rp-worker` (uid 2002); microVM workers are Firecracker under the jailer as `rp-vm`
  (uid 2003).
- Host setup: users, resource caps, and outbound rules that allow public hosts only, for
  both worker uids.
- MicroVM image build, launcher, and probes.
- `runnerpoold` (Rust, [`controller/runnerpoold/`](controller/runnerpoold/)): the modular
  controller candidate from PR #6. It is being consolidated and locally tested on a separate
  branch; it has not been installed or qualified on P70.

**Historical P70 backend tests** (see [the Phase 1 log](docs/phase-1-log.md),
[Phase 1E](docs/phase-1e-firecracker.md) and [benchmarks](docs/benchmarks/)): 14 real
OmniLink jobs in containers and 4 in microVMs, all passed with nothing left behind;
egress blocking for both uids; concurrency 1–4; CPU, memory and disk micro-benchmarks.

**Decision:** [ADR 0001](docs/adr/0001-worker-isolation-backend.md) (accepted):
containers for trusted CI, microVMs for untrusted or higher-risk work.

**Remaining gates before production use:**

- Untrusted public pull requests stay on GitHub-hosted runners until the owner decides
  otherwise.
- Moving OmniLink's production CI onto RunnerPool needs the owner's approval.
- Cancellation and host/controller restarts during active jobs need further qualification.
- Live Firecracker memory admission remains unqualified; the automated admission tests do
  not establish safe VM capacity on a host.

## Rust controller (consolidation)

`runnerpoold` is the Rust control-plane candidate. It keeps the planner pure and separates
GitHub job/registration access from the systemd and Bash worker backend. Worker ownership is
instance-qualified. Budgets and the singleton lock are host-local; fleet-wide capacity
coordination is not implemented. Pool CPU and memory commitments are passed to the launcher,
and Firecracker starts are deferred when host-memory telemetry does not show enough headroom.

The consolidated source is under local review. Its tests and CI do not qualify a live service.
The accepted December 20, 2026 trusted-container evidence in the table above predates this
consolidation and remains historical evidence for that tested revision. Firecracker remains
blocked by Friday's AppArmor restriction; no VM lifecycle or live VM memory-admission pass is
claimed for this branch. Production routing and activation remain unchanged and unauthorized.

See the [`runnerpoold` operator and build notes](controller/runnerpoold/README.md) and
[ADR 0002](docs/adr/0002-controller-in-rust.md).

`tests/check.sh` runs shell syntax checks, ShellCheck and the security invariants (egress
coverage for every worker uid, among others). CI also runs `cargo fmt --check`, Clippy with
warnings denied, and `cargo test --locked` for `controller/runnerpoold` on every push.

- Phase 0, the P70 hardware and virtualization audit: [docs/phase-0-p70-audit.md](docs/phase-0-p70-audit.md).
