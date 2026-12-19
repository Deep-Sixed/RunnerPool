# Micro-benchmark mb2: WSL host vs container vs microVM

**What ran.** `runnerpool microbench 3 mb2`: the same script,
[`controller/bench/rp-bench`](../../controller/bench/rp-bench), three times on each backend,
alternating host → container → microVM in each round. 2026-12-17, 08:09–08:23 UTC.

| Backend | Where it ran | Limits |
|---|---|---|
| host | WSL 2 VM, as `rp-worker`, in its home directory | none (8 CPUs) |
| container | rootless Podman, same options as a container worker; workspace in the container layer | 3 CPUs, 5 GiB |
| microVM | Firecracker, same size as a microVM worker; workspace on the overlay over the scratch disk | 3 vCPUs, 5 GiB, balloon on |

**Load.** The production runner was busy for the first four runs (round 1, and the host
in round 2) and idle for the last five. Each run waited up to 120 s for it to go idle.

**History.** The first attempt, mb1, waited up to an hour per run for an idle production
runner. OmniLink CI kept that runner busy for more than 1.5 h, so mb1 was stopped after
one host run. Because the backends alternate in every round, they meet comparable
conditions either way.

## Results

Seconds, lower is better: median, with the range of the three runs in brackets.

| Test | host | container | microVM | container / host | microVM / host | microVM / container |
|---|---|---|---|---|---|---|
| CPU, 1 thread (Python loop) | 4.77 (4.64–5.99) | 5.98 (5.71–6.00) | 5.31 (4.44–5.57) | 1.25× | 1.11× | **0.89×** |
| CPU, 3 threads | 6.83 (6.32–8.59) | 7.36 (6.07–7.86) | 6.91 (6.13–7.18) | 1.08× | 1.01× | **0.94×** |
| Start 3,000 processes (`/bin/true`) | 2.78 (2.60–3.21) | 2.67 (2.62–3.41) | 3.98 (3.53–4.63) | 0.96× | 1.43× | **1.49×** |
| Start Python 200 times | 3.78 (3.76–4.71) | 3.10 (2.89–3.67) | 3.37 (2.92–5.13) | 0.82× | 0.89× | 1.08× |
| Write 1 GiB with fsync | 2.12 (1.91–2.75) | 1.15 (0.97–1.87) | 8.55 (6.65–9.37) | 0.54× | 4.04× | **7.43×** |
| Read that 1 GiB back (cached) | 0.31 (0.26–0.52) | 0.81 (0.52–0.97) | 0.46 (0.28–0.59) | 2.62× | 1.48× | 0.56× |
| 20,000 small files: write, read, delete | 1.58 (1.56–2.23) | 2.98 (2.94–3.00) | 3.75 (2.25–4.52) | 1.89× | 2.38× | 1.26× |
| Allocate and touch 2 GB | 2.35 (2.23–2.76) | 2.24 (1.85–2.37) | 7.34 (5.73–8.61) | 0.95× | 3.12× | **3.27×** |

## What it shows

- **CPU-bound code runs at the same speed** in all three. Nested virtualisation costs
  nothing measurable here.
- **The microVM pays on three operations:**
  - **First-touch memory, about 3×.** Each new guest page means an exit to the host's
    hypervisor, and under WSL 2 that host is itself a Hyper-V VM. The balloon makes this
    somewhat worse: memory the guest frees is handed back and has to be faulted in again.
  - **Process creation, about 1.5×.** Forks and execs touch fresh memory and page tables.
  - **fsync-heavy writes, 4–7×.** Firecracker's default block engine handles one request
    at a time, synchronously, and each write passes through virtio-blk, the scratch
    image, the WSL ext4 filesystem and its VHDX.
- **The test suite does all three a lot:** many short-lived processes, fresh memory, and
  temporary files and databases. That fits the real job running 22 % slower in a microVM
  ([vm-vs-container-single](vm-vs-container-single.md)), even though plain CPU work is
  not slower.
- **Containers have their own costs.** Small-file work is about 1.9× the host, from
  overlayfs on top of the loop-mounted home. Their 1 GiB fsync write is faster than the
  host's, which is probably the loop device absorbing the flush.

## MicroVM memory at each marker (balloon on)

Host-side memory of the VM, in MB (`memory.current` of its cgroup):

| Round | after disk tests | after 2 GB freed | 5 s later (guest cache 834 MB) | after guest drops cache |
|---|---|---|---|---|
| 1 | 2,749 | 3,954 | 2,687 | 1,163 |
| 2 | 2,752 | 3,870 | 2,600 | 1,078 |
| 3 | 3,239 | 4,252 | 2,981 | 1,456 |

All three rounds give back about 1.3 GB within seconds, and about 2.8 GB once the guest's
cache is dropped. This matches the [Phase 1E step 8](../phase-1e-firecracker.md) A/B test,
where the VM stayed at about 4.4 GB with the balloon off.

## Follow-ups

- ~~Async block engine.~~ Measured 2026-12-17, 09:13–09:20 UTC, with the production
  runner idle. Three microVM runs each, alternating Sync and Async, at 3 vCPU and 5 GiB
  with the balloon on. Seconds, median (range):

  | Test | Sync (default) | Async (io_uring) |
  |---|---|---|
  | Write 1 GiB with fsync | 7.76 (5.95–7.92) | 6.21 (5.91–7.74) |
  | 20,000 small files | 2.64 (2.54–2.87) | 2.73 (2.64–2.73) |
  | Read 1 GiB back (cached) | 0.18 (0.17–0.19) | 0.16 (0.16–0.16) |
  | CPU, 3 threads (control) | 7.09 (7.07–7.40) | 7.12 (6.91–7.34) |

  **No meaningful gain.** The median fsync write is 20 % lower, but the ranges overlap,
  and small-file work is unchanged. So the cost is not in how Firecracker queues
  requests. Sync stays the default. (Corrected 2026-12-19: this said the cost was each
  flush going down through the WSL filesystem and the Windows VHDX. RunnerPool's drives
  use Firecracker's default `Unsafe` cache type, which offers the guest no flush command,
  so guest fsyncs end in the host's page cache. The cost is the guest waiting for its
  writes to pass through virtio-blk and Firecracker, with expensive exits under nested
  virtualization; see [mb3-alloc](microbench-mb3-alloc.md).) Options that would attack the path rather than the
  engine: a scratch image on a pre-allocated (non-sparse) file, or guest writes that skip
  fsync for throwaway data (for example `eatmydata` for the test suite's temporary
  databases).
- ~~Pre-allocated scratch disk.~~ Measured 2026-12-19 in
  [mb3-alloc](microbench-mb3-alloc.md): no gain. With production idle, sparse, fallocated
  and zero-filled images all wrote 1 GiB with fsync in about 5.2–5.8 s, and zero-filling
  added 16–25 s to each VM's start. Sparse stays the default.
- ~~Skip fsync for throwaway data.~~ Measured 2026-12-19 in
  [mb4-nosync](microbench-mb4-nosync.md) (libeatmydata preloaded in the guest). The 1 GiB
  write barely moved (5.41 → 5.22 s), because the cost is first-touch guest memory, not
  fsync. Sync-heavy small-file work was 27 % faster, but process start-up was 7 % slower.
  Off by default (`VM_NOSYNC=0`).
- **Fewer page faults.** Huge pages for guest memory (Firecracker's `huge_pages`), if WSL
  allows them, would cut the first-touch cost. mb4 showed this is also the main cost
  behind the slow "fsync" writes. P70's kernel has transparent huge pages in `madvise`
  mode, which Firecracker's `Transparent` setting uses.
- **One idle round.** Repeat once production CI is quiet, for absolute numbers.
