# Phase 1 log (P70)

Started 2026-12-16. This log covers Phase 1A and the Phase 1B work done so far. Benchmark
results will be added here once the benchmark runs are approved.

## 1A — WSL memory configuration: done

**Settings.** `.wslconfig` in the Windows user profile:

```ini
[wsl2]
memory=18GB
processors=8
swap=8GB

[experimental]
autoMemoryReclaim=gradual
```

**How it was applied.** WSL only reads this file when its VM starts, and `wsl --shutdown`
stops every distro, not just the runner's. So a guarded watcher was written first. It
waits until all of these are true, twice in a row:

- no CI job is running;
- no desktop session is active (XRDP, Xorg or Cinnamon processes);
- no containers are running in the owner's distro;
- no unknown distro is running.

Any check that errors counts as busy. The owner rebooted the laptop before the watcher
fired, which applied the settings anyway.

**After the reboot:**

- the WSL VM reports 17,987 MB of RAM, 8 CPUs and 8 GB swap;
- Windows kept 18.2 GB free;
- the production runner reconnected by itself once GitHub expired its pre-reboot session.

**Lesson learned.** `wsl.exe -d <distro> -- …` runs its arguments through a shell, so a
`|` in a pgrep pattern became a pipeline and started a program. Use `wsl.exe -e …`
(exec, no shell) for anything scripted.

**Open: draining for a WSL restart.** The watcher stops the runner listener, waits, and
aborts if any runner process is still alive. A job assigned in the moment between the last
idle check and the stop would still be cancelled. Checking GitHub's `busy` flag does not
close that gap either. A real drain must stop new assignments first. Options, none applied:

1. **Make the production runner ephemeral, under RunnerPool.** Draining then just means
   "don't start a replacement": the current job finishes, and the runner is gone. This is
   the preferred route.
2. **Remove the production runner's custom label** through the API, wait until it is not
   busy, restart WSL, then put the label back. This changes the production registration,
   so it needs the owner's approval.

## 1B — ephemeral JIT container workers: set up, not yet benchmarked

**Host setup** ([`controller/setup-host.sh`](../controller/setup-host.sh)), added in the
same WSL distro as the production runner, using none of its accounts or files:

| Item | Setting |
|---|---|
| User | `rp-worker` (uid 2002), with its own subordinate uid range |
| Home | a 40 GiB loop-mounted filesystem, which acts as its disk quota |
| Outbound rules | the same policy as the production runner, for uid 2002: public hosts only; no local addresses, LAN, Tailscale or IPv6 |
| Shared limit | CPUQuota=600%, MemoryMax=12G, no swap, TasksMax=4096 on `user@2002.service`, for all workers together (see the correction below) |
| Per-worker limit | 3 CPUs, 5 GiB, 768 pids, no capabilities, no-new-privileges, the production seccomp profile |
| Image | the production runner image, copied into `rp-worker`'s own image store |

**Controller** ([`controller/runnerpool`](../controller/runnerpool)):

- Each worker gets a **just-in-time** registration and runs exactly one job.
- Each worker runs in its own `--rm` container, under a transient systemd unit inside
  `runnerpool.slice`.
- The runner is copied fresh from the image's checksum-verified template, and the
  container is destroyed afterwards.
- `autoscale` starts replacement workers while jobs for the label are still queued.
- The repository and label come from `/etc/runnerpool/runnerpool.conf`; nothing in the
  code is specific to OmniLink.

**Token.** A fine-grained token with access to only the validation repository and the
Administration (read and write) permission. It is stored root-only (0400) and is used only
to register runners and for read-only job queries. It is never printed and is never used
to change repository contents.

### Verified

| Check | Result |
|---|---|
| Isolation self-test (no registration) | runner 2.339.0; uid 2001 inside the container, no capabilities, NoNewPrivs=1; 3 CPUs and 5 GiB; GitHub reachable; LAN, Tailscale and the host gateway blocked (4 packets counted by the reject rule) |
| Labels | GitHub lists the workers with **only** `runnerpool-exp`: no `self-hosted`, `linux` or `x64`. Production CI asks for `[self-hosted, Linux, X64, omnilink-ci]`, so it cannot match them |
| Register → online | 5.4 s from the registration request until GitHub listed the worker online |
| Graceful stop | **2.0 s**, the unit's result `success`, exit 0 (see below) |
| Cleanup | 0.12 s; no container, no registration file and no GitHub registration left behind |

### Problems found and fixed

- **The shared limit was first set on the wrong cgroup.** It was placed on
  `runnerpool.slice`, which holds the transient units that launch the workers. But
  rootless Podman puts each container under the user's own manager
  (`user@2002.service/user.slice/libpod-*.scope`), so only the `podman` client processes
  were in the slice. The per-worker 3 CPU / 5 GiB limits always applied; the shared
  6 CPU / 12 GiB limit did not. It now sits on `user@2002.service`, and a running worker's
  ancestors confirm it (memory.max=12884901888, cpu.max=600000/100000). The production
  runner works the same way: its container is under `user@2001.service`, not under its
  system unit.

- **Stopping an idle worker took about 22 s and ended in SIGKILL.** The process tree was
  `podman-init → bash run.sh → bash run-helper.sh → Runner.Listener`. `podman-init` sends
  the stop signal only to its direct child, and that shell never passed it on. Starting
  `Runner.Listener` directly, with `--init --stop-signal=SIGINT`, fixed it: stopping now
  takes 2.0 s and exits cleanly. The exit record shows the difference between a graceful
  exit (`result=success`) and a forced one.
- **The registration credential appeared in command lines**, which any local user can
  read. It is now passed as `ACTIONS_RUNNER_INPUT_JITCONFIG` in a 0600 env file, which is
  deleted once the container starts. A scan found no process with the credential in its
  arguments.

## 1B benchmark plan (not started; needs the owner's go-ahead)

**Workload.** The OmniLink gateway test job, step for step, in the manual-only workflow
`runnerpool-bench.yml` (in a separate OmniLink pull request). It targets only
`runnerpool-exp`.

| Run | Workers (autoscale max) | Jobs |
|---|---|---|
| Baseline | 1 | 3 (`matrix`: 3.12, 3.13, 3.14) |
| Parallel | 2 | 3 |
| Full matrix | 3 | 3 |
| Saturation | 4 | 4 (`saturation`) |

**What each run records:**

- **Timing:** total wall time, each job's queue time and duration (from the Actions API),
  and each worker's provisioning and cleanup time (from `events.log`).
- **Load:** peak CPU, RAM and swap, and disk I/O, sampled inside the WSL VM.
- **Heat:** CPU temperature and thermal throttling on Windows.
- **Outcome:** failed jobs, plus a check for any container, registration file or GitHub
  registration left behind.

Still to build before the first run: the metrics sampler (WSL and Windows) and a
results template.
