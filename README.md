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

## Investigation tracks

| # | Track | State |
|---|---|---|
| 1 | Host baseline: CPU, RAM, storage, virtualization, nested virtualization | **Done** ([Phase 0 audit](docs/phase-0-p70-audit.md)) |
| 2 | Compare runner services, rootless containers, VMs and microVMs | **Done for containers and Firecracker microVMs under WSL 2** ([ADR 0001](docs/adr/0001-worker-isolation-backend.md)); Windows-native virtualization not evaluated |
| 3 | GitHub job events, ephemeral registration, just-in-time runner config | **Done**: single-use JIT runners, one label each, deleted after the job |
| 4 | Bounded pool prototype and benchmarks | **Done** for containers (1–4 workers, [w1–w4](docs/benchmarks/)) and microVMs (single jobs, [micro-benchmarks](docs/benchmarks/)) |
| 5 | Failure recovery, cancellation, credential lifetime, isolation, resource exhaustion | **Partly done**: cleanup, egress and credential handling verified; cancellation and exhaustion not systematically tested |
| 6 | Integration with existing projects | **Not started**: waits for the gates below |

## Security boundaries

Public-repository code must be treated as potentially untrusted. Do not execute unreviewed fork jobs on a persistent or privileged runner. Prefer GitHub-hosted runners for public pull requests. Any local untrusted workload requires a separately validated disposable isolation boundary, restricted networking, no host credentials or sensitive mounts, and a tightly scoped registration mechanism. The controller and its credentials must remain outside worker environments. Containers alone are not assumed to provide a sufficient hostile-workload boundary.

## Qualification status

**Checkpoint: 2026-12-20.** RunnerPool has passed trusted container qualification on Friday.
The controller is installed there but stopped and disabled; installed qualification artifacts
remain. No production runner routing was changed. Production activation has not been authorized.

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
- A Rust polling controller in qualification (`controller/rust/`): systemd service, complete
  GitHub snapshots, worker ownership, starting-worker accounting, timeout cleanup, and fake-API
  tests. It launches workers through the existing Bash command and is not installed or enabled
  by the host setup script.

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

## Rust controller (qualification)

The Rust controller is an alternative to the Bash `autoscale` loop, not a replacement for the
worker launchers. It polls GitHub and systemd, counts active starting workers as available
supply, and changes state only after a complete API and local-worker snapshot. It launches
service-owned workers with names `rp-w-rust-*` and `rp-v-rust-*`; manual workers still count
toward capacity but are not cleaned up by this controller. It holds the existing autoscaler
locks so it cannot run alongside the Bash autoscaler for either pool.

Build and check it on Linux:

```sh
cd controller/rust
cargo test
cargo build --release
sudo install -m 0755 target/release/runnerpool-controller /usr/local/sbin/runnerpool-controller
sudo install -m 0644 ../runnerpool-controller.service /etc/systemd/system/runnerpool-controller.service
sudo systemctl daemon-reload
```

Before enabling it, stop any manually running `runnerpool autoscale` process. The service uses
the existing `/etc/runnerpool/runnerpool.conf` and root-only
`/etc/runnerpool/github.token`; it does not change workflows, labels, production runner
registrations, or routing. It handles both configured labels. Optional controller settings
are `CONTROLLER_POLL_INTERVAL_S` (10), `CONTROLLER_ONLINE_TIMEOUT_S` (180),
`CONTROLLER_IDLE_TIMEOUT_S` (300), and `CONTROLLER_MAX_JOB_S` (0, unlimited). A non-zero
maximum job time stops the associated service-owned worker when the job exceeds it.
Firecracker admission also reads `VM_MEM` (4096 MiB by default) and
`VM_MEMORY_RESERVE_MIB` (4096 MiB by default). Before starting a VM, the controller requires
the configured reserve plus the unallocated commitments for active or starting VMs to fit
within available memory. On WSL it uses the lower of Linux `MemAvailable` and Windows free
physical memory; a failed or malformed memory query defers new VM starts and retries on the
next poll. Existing jobs are left running if free memory later falls.
Use `runnerpool-controller --list-workers` for a read-only check of local worker units and
their monotonic ages before running qualification passes.

For the design decision and MultiRunner comparison, see [ADR 0002](docs/adr/0002-rust-controller.md).

`tests/check.sh` runs shell syntax checks, ShellCheck and the security invariants (egress
coverage for every worker uid, among others); CI runs it on every push.

- Phase 0, the P70 hardware and virtualization audit: [docs/phase-0-p70-audit.md](docs/phase-0-p70-audit.md).
