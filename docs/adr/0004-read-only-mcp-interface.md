# ADR 0004: A read-only MCP interface, run on demand

**Status:** Phase 1 approved by the owner, 2026-12-27, and implemented as `runnerpoold mcp`. Tried on
P70 on 2027-01-01 with no worker running ([results](#trial-on-p70)). Phase 2 (below) is a proposal only; it needs separate approval.

## Context

AI assistants reach the owner's hosts through OmniLink. To answer "why is CI waiting?" or "what
happened to that worker?" they need shell access to P70 today, which allows far more than looking.
The controller already observes everything needed, in dry-run mode, without changing anything.

A wider proposal, to make RunnerPool a general container platform with persistent services, images
and migration, was considered and rejected. Its safety rests on workers being disposable, and
Podman with Quadlet already manages persistent containers.

| Project | Responsibility |
|---|---|
| OmniLink | Authentication, authorization, MCP routing and policy |
| ContextBridge | Host administration and persistent containers (through Podman and Quadlet) |
| RunnerPool | Disposable compute, GitHub Actions runners and resource admission |

## Decision

1. **A subcommand of the existing binary.** `runnerpoold mcp` speaks the Model Context Protocol on
   stdin and stdout, and ends when stdin closes. No daemon, port, database or new crate.
2. **Seven read-only tools:** `list_backends`, `list_workers`, `get_pool_capacity`,
   `get_worker_health`, `get_worker_logs`, `get_pool_status`, `get_queue_status`. There is no tool that
   starts, stops, registers or changes anything.
3. **No second scheduler.** The tools use the controller's own observation in dry-run mode and its own
   budget accounting (`reconcile::held`, moved out of `plan` so that both use one copy). They do
   not plan. What only the running service knows is listed as a limitation, not estimated.
4. **Unknown is not zero.** A value that could not be read is `null`, and `unknown` names the source.
5. **GitHub's request limit is protected.** One session reads GitHub at most once per
   `poll_interval_s`, however many calls it gets; calls that arrive together share one read.
6. **Credentials never leave.** Tools report chosen fields, not raw state. All text also goes through a
   redactor (`src/redact.rs`): the controller's token, known credential formats, values named as
   secrets and, in logs, any long opaque string and private key blocks.
7. **The protocol is written by hand** on `serde_json`: a few hundred lines for a server with only tools.
   Revision 2026-07-28 (stateless) and the older `initialize` handshake (2025-11-25,
   2025-06-18, 2024-11-05) are both served, because clients of both kinds are in use.

## Limitations

| Asked for | What is reported instead |
|---|---|
| CPU, memory and PID use of one worker | Not available. A container runs under `rp-worker`'s user manager and a microVM in a cgroup with its own id, neither tied to the worker's name; the worker's unit holds only the launcher. `get_pool_capacity` reports memory and PIDs of all workers of a kind together |
| Whether a local backend can start a worker now | Only whether it is configured. Finding out would mean starting one |
| Launch backoff, idle timers, whose turn it is | In the service's memory; see its journal (`journalctl -u runnerpoold`) |
| Why a source is unknown | On stderr of the MCP process, not in the answer |
| Output of a job's steps | On GitHub. A worker's journal holds the runner's own output |
| A worker between finishing its job and exiting | Shown as `starting` or, past `register_s`, `not_online`, because its registration is already gone. The service allows it 60 s |
| Logs of old workers | As long as the journal keeps them |

## Security

- **It needs root**, like `runnerpoold once`: the GitHub token and Colab credential are readable by root
  only. The caller should therefore be allowed this one command and nothing else, for example with an SSH
  key whose `command=` is fixed. Who may call it is OmniLink's decision; the process does no
  authentication of its own.
- **The token it reads can change runners.** No code path of the MCP modules does; `tests/check.sh`
  checks that they call no such function, and the tests that nothing but reads reaches GitHub.
- **Worker names are checked** to be plain RunnerPool names before they reach `systemctl` or
  `journalctl`, which would expand patterns to other units.
- **Logs are untrusted text.** Whoever writes a workflow influences them. The tool descriptions tell the
  assistant to treat them as data, but that is advice, not a boundary.
- **Redaction is a second line of defence.** It recognizes formats and names; a short secret that a
  job prints without either would pass. It can also remove harmless long strings.

## Cost against the resource targets

| Target | Effect |
|---|---|
| Idle memory and CPU | None: no process exists between sessions. An open session used about 12 MiB (RSS) on P70 |
| Release binary under 10 MiB | Grows by 0.34 MiB, to 8.69 MiB; 8.83 MiB as built on P70 |
| Daemons, ports, databases | 0 |
| Dependencies | No new crate; two more features of `tokio` (`io-std`, `sync`) |
| GitHub requests | While in use, each session costs up to as much as the service itself |

## Trial on P70

2027-01-01, commit `eb850ab`, run beside the live controller with its own configuration, then removed.

- All seven tools answered in both protocol generations: 18 calls, no error, the slowest about 2.5 s.
- Queues, workers and controller state agreed with the controller's log and systemd; the budget agreed
  with the configuration, and container memory and process counts with the cgroup.
- The journal and launcher events of one finished container worker and one finished Colab worker were
  read correctly.
- The GitHub token and the two Colab secrets appeared in no output. No port was opened.
- The controller kept its process, with no restart. Its configuration, the installed binaries, the state
  files and the set of worker units were unchanged.

Not shown: a live worker's health, resource figures or logs (every queue was empty); redaction on real
logs (those read held nothing to redact); microVM pools (none is configured there); and OmniLink as the
MCP client (a test script was the client).

## Phase 2: disposable task execution (proposal, not approved)

Let an assistant run a task in a fresh, isolated worker: compile, run tests, reproduce a defect, try a
container configuration. None of it is implemented, and this ADR does not permit it.

**Shared admission control is the precondition.** The controller holds the host's launch lock for as long
as it runs and counts only units named `rp-w-*`, `rp-v-*` and `rp-c-*`. A sandbox started beside it would be
invisible to the budget, or would race it between two passes. So:

- One admission decision for CI workers and tasks, made by the running controller from one budget. A task
  request has to reach it without a listening port, for example as a file in a root-only spool
  directory read on each pass.
- A rule for who goes first. Proposed: CI first, and tasks limited to their own share of the budget.
- Task units named so that every controller version counts them.
- The guarantees workers have today: always cleaned up, found again after a restart, unknown is not empty.

It would also need: a time limit on every task; images from a fixed list; no host mounts or
credentials; the existing outbound rules; Firecracker for untrusted code
([ADR 0001](0001-worker-isolation-backend.md)); limits on output size; a separate permission in OmniLink;
and, for Colab, a spending limit and use within Google's terms.

Persistent services, image management and migration between hosts are not part of Phase 2 either.
