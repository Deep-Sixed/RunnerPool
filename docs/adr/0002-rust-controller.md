# ADR 0002: Rust controller with Bash worker launchers

**Status:** Accepted, 2026-12-19.

## Context

RunnerPool has a Bash prototype that can provision and retire rootless container and
Firecracker workers. The next milestone is a long-running controller that polls GitHub and
the host, rebuilds state after restart, counts workers that are still registering, and cleans
up failed or orphaned resources. It must not change production runner routing while it is
being qualified.

The repository [ActionsCommunity/MultiRunner](https://github.com/ActionsCommunity/multirunner)
was reviewed as an architectural reference. It separates its long-running service, queue
reconciliation, and worker backends into distinct components. RunnerPool adopts those
separation patterns, but its implementation remains independent: it has no Go code or Go
runtime dependency. The scale-set-specific Go client is not needed for this polling milestone.

## Decision

- Implement reconciliation and lifecycle policy in a small Rust service using Tokio,
  Reqwest, Serde, Clap, and tracing.
- Keep the existing Bash worker launchers and their validated resource/isolation settings.
  Rust invokes `runnerpool spawn`, `spawn-vm`, and `stop` for worker operations.
- Keep the controller polling-only for this milestone. GitHub Actions remains the job source;
  backend selection remains a RunnerPool responsibility. QuorumGit can be added behind a
  separate demand-provider interface later.
- Derive state on every pass from complete GitHub runner/job pages and local systemd units.
  A failed page or local inventory call aborts that pass before cleanup or provisioning.
- Count active starting workers as supply, and count all active RunnerPool units toward the
  configured hard cap. Rust-owned workers use `rp-w-rust-*` and `rp-v-rust-*` names. Manual
  workers count toward demand and capacity but are not stopped by Rust cleanup.
- Share the Bash autoscaler's per-kind `flock` locks so the two controllers cannot reconcile
  the same pool concurrently.
- Install a separate systemd unit manually for qualification. Do not enable it as part of
  host setup and do not change production workflows or runner routing.

## Reconciliation behavior

Each cycle gathers all GitHub runner pages, queued jobs from queued and in-progress workflow
runs, and local worker units before taking action. It then:

1. Retires stale idle registrations with no corresponding local unit.
2. Stops controller-owned local workers that fail to register or become online before the
   configured timeout.
3. Optionally stops a controller-owned worker whose running job exceeds
   `CONTROLLER_MAX_JOB_S` (disabled at zero).
4. Starts only the remaining queued demand after subtracting idle and starting workers, while
   respecting the local resource cap.
5. Stops controller-owned idle workers after the configured no-work interval; the service
   remains active and resumes provisioning when work arrives.

Busy registrations are never deleted during orphan cleanup. API and local inventory failures
fail closed for that reconciliation pass and are retried at the next poll.

## Alternatives

- **Keep all controller logic in Bash:** fastest short-term path, but state reconciliation,
  pagination errors, crash behavior, and fake-backend tests would become harder to extend.
- **Go:** strong fit for a service and has an established ecosystem, but MultiRunner already
  uses Go and the owner prefers a distinct Rust implementation. Rust does not consume
  MultiRunner's Go scale-set library; that is outside this milestone.
- **Rewrite worker launchers too:** rejected. Those launchers encode measured host-specific
  isolation and lifecycle behavior. Replacing them would expand risk without helping the
  controller milestone.

## Qualification tests

Rust tests use a fake GitHub HTTP server and simulated worker runtime to cover duplicate
demand, restart reconstruction, never-registering workers, orphan cleanup, overlong jobs, and
an API error after a successful first page. They do not launch VMs or connect to OmniLink.
Qualification on P70 must remain separate from production runner routing.
