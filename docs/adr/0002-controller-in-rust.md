# ADR 0002: The RunnerPool controller is written in Rust

**Status:** Accepted by the owner, 2026-12-19. The implementation is merged and
has run as a service on P70 since 2026-12-24, for Dreaming and later also for OmniLink
([status](../../README.md#qualification-status)).

## Context

RunnerPool's product is the controller, not the worker. It must watch for queued jobs,
decide how many workers to start within the host's capacity, follow each worker through
registration and its one job, and clean up reliably after every kind of failure. The two
worker backends (rootless Podman, Firecracker microVMs; [ADR 0001](0001-worker-isolation-backend.md))
already do their part and are tested on P70.

The prototype controller is a bash script (`controller/runnerpool`). It works, but review
of it found gaps that are hard to close in bash:

- **Duplicate workers.** Demand was counted as queued jobs minus idle online runners. A
  worker still starting is neither, so every 10-second pass could start another one for
  the same job until the cap stopped it.
- **Not a service.** The autoscaler was run by hand and exited when idle.
- **Ownership lived in memory.** A crash orphaned the workers it had started.
- **No reconciliation.** Nothing removed registrations with no worker, workers with no
  registration, workers that never came online, or jobs that ran too long.
- **No tests of the logic.** Only syntax, ShellCheck and the firewall rules were checked.

Later responsibilities make this worse: resource budgeting across workloads, crash
recovery, GitHub's runner scale sets, and QuorumGit as a second job source.

## Options

| | Bash | Go | Rust |
|---|---|---|---|
| Time to a working milestone | Shortest | Medium | Longest |
| Long-running service, state, concurrency | Fair | Excellent | Excellent |
| Mistakes caught before running | Least | Good | Most |
| Automated testing | Clumsy | Easy | Easy |
| Installing on P70 | Copy a script | One binary | One binary |
| GitHub scale-set library | No | Native (Go) | No; reimplement the protocol |

**MultiRunner** (`ActionsCommunity/multirunner`, MIT), the project considered before
RunnerPool was started, is written in Go and uses GitHub's Go scale-set library.

## Decision

1. **The controller is written in Rust** (Tokio, reqwest, serde, tracing, clap), as a
   long-running systemd service: `runnerpoold`, in `controller/runnerpoold/`.
2. **RunnerPool stays an independent implementation.** MultiRunner is a reference for
   patterns and features, not a dependency or a code source. No Go dependency.
3. **The bash launchers stay.** The controller starts and stops workers through
   `runnerpool launch` and `runnerpool stop-local`, which reuse the tested container and
   microVM launch code. They can be ported later, one at a time, behind the same interface.
4. **The bash controller stays as the rollback** (`runnerpool autoscale`) until the Rust
   controller is qualified.
5. **Job sources and worker backends are interfaces** (`Forge`, `Backend`), so QuorumGit
   and further backends are new implementations, not changes to reconciliation.

## Why Rust over Go

Go would have been quicker to write and to read, and the controller's work (HTTP, systemd,
a small list of workers) does not need Rust's performance. The owner chose Rust to keep
RunnerPool independent of MultiRunner's language and libraries, and for the strongest
compile-time checking in a component whose job is to never lose track of a worker. The
cost accepted: slower development, and GitHub's scale-set protocol must be implemented
in Rust when it is needed; the current milestone polls the REST API and does not need it.

## What was taken from MultiRunner (patterns, not code)

- A **backend interface** with the launch, observe and stop operations, so the lifecycle
  logic does not know whether a worker is a container or a VM.
- **Ownership marked on the resource itself** (MultiRunner uses container labels; RunnerPool
  encodes the controller instance and pool in the worker name), so a restarted controller
  reclaims only its own workers.
- **Never delete a registration whose state cannot be confirmed**: after a failed kill,
  MultiRunner keeps the registration unless GitHub says it is not busy.
- **Exponential backoff** after failed launches.

## Where RunnerPool differs from MultiRunner

- **Starting workers count as supply.** MultiRunner's polling autoscaler launches one
  runner per queued job on every poll, bounded only by the pool size, so a job seen on
  several polls can get several runners. RunnerPool subtracts workers that are still
  starting from demand.
- **One reconciliation pass rebuilds state from observation** (systemd units, GitHub's
  runner list, the job queue) instead of tracking each runner in a goroutine. Losing the
  process loses nothing but a few timers.
- **Unknown is not empty.** An incomplete runner or unit list stops every destructive
  action for that pass.
- **Caps count workers the controller does not own**, and a host-wide budget is shared
  across pools.

## Consequences

- The controller logic is covered by tests against a fake GitHub API (served over real
  HTTP, so paging and error handling are exercised) and a simulated worker host: duplicate
  demand, caps and budget, crash and restart, a worker that never registers, a crash
  between registering and launching, an API error halfway through a list, scale-in races,
  timeouts and failed launches.
- CI builds, lints and tests the crate on every push.
- Building needs a Rust toolchain; P70 needs only the binary.
- Qualification on P70 runs first as a read-only plan (`runnerpoold once`), then as a
  dry-run service, then live on the experimental labels only.
