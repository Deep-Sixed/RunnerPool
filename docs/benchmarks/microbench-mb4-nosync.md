# Micro-benchmark mb4: skipping fsync inside the microVM

**Question.** The microVM's fsync-heavy writes looked 4–7× slower than a container's
([mb2](microbench-mb2.md)). The scratch disk is destroyed after every job, so durability
buys nothing there. Does making fsync a no-op for the job remove that cost?

**What changed.** The runner image now carries `libeatmydata` (Ubuntu 24.04's
`libeatmydata1` 131-1ubuntu1, the image's release, pinned by SHA-256). With
`RP_VM_NOSYNC=1` (`VM_NOSYNC=1` for workers) the launcher adds the kernel argument
`rp.nosync=1`, and the guest's stage 2 preloads the library into the runner and every
process it starts. `fsync`, `fdatasync`, `sync`, `syncfs`, `msync` and `sync_file_range`
then return at once, and `O_SYNC`/`O_DSYNC` are dropped. It is off by default. A test-mode
VM with it on passed the toolchain checks: bubblewrap, Python 3.12, runner 2.339.0 and
HTTPS to GitHub. The bench output records whether the preload is active
(`RP-BENCH-ENV nosync=1 preload=5` in every nosync run, `preload=0` otherwise).

**What ran.** `rp-bench` in a standard microVM worker (3 vCPU, 4 GiB, 20 GiB sparse scratch,
balloon on, Sync engine), with fsync on (`vm`) and off (`vm-nosync`). Two sets of three
rounds in opposite orders, 2026-12-19, production runner idle for all 12 runs:

- **mb4-nosync**, 04:52–04:58 UTC, order vm → vm-nosync;
- **mb4b-nosync**, 04:58–05:05 UTC, order vm-nosync → vm.

## Results

Seconds, lower is better: median of six runs, with the range in brackets.

| Test | fsync on (default) | fsync skipped | Change |
|---|---|---|---|
| Write 1 GiB (`dd conv=fsync`) | 5.41 (5.19–6.73) | 5.22 (4.92–6.70) | −4 %, ranges overlap |
| 20,000 small files, then `sync` | 3.00 (2.24–4.21) | **2.19 (2.16–2.26)** | **−27 %**, far steadier |
| Start 3,000 processes | 3.54 (3.52–3.75) | 3.79 (3.72–3.92) | **+7 %**, in every run |
| Start Python 200 times | 2.94 (2.92–3.01) | 2.97 (2.91–3.08) | none |
| Touch 2 GB of new memory | 6.91 (6.25–8.02) | 7.12 (6.45–7.38) | none |
| CPU, 3 threads (control) | 6.23 (5.79–6.79) | 6.37 (5.96–6.79) | none |

## Findings

- **The 1 GiB write was never an fsync cost.** With fsync skipped it still takes about
  5.2 s, about 200 MB/s, just to put 1 GiB into the guest's page cache. Every new
  page-cache page is fresh guest memory, and first-touch memory runs at about 300 MB/s
  in this VM (2 GB in 6.9 s), because each new page faults through nested
  virtualization. So the "disk-write cost" in mb2 is mostly the **first-touch memory
  cost**. That is why the async engine, pre-allocation and now fsync skipping all left it
  where it was.
- **Skipping fsync does help sync-heavy small-file work.** The small-file test ends with
  `sync()`, and with that skipped it is 27 % faster and very steady (2.16–2.26 s, against
  2.24–4.21 s).
- **But it costs on every exec.** Each new process loads one more library, and process
  start-up is 7 % slower. A test suite starts many short-lived processes, so a real job
  could lose as much here as it gains on syncs.
- **So it stays off.** `VM_NOSYNC` defaults to 0. Only a real job can show the net
  effect.

## Next lever: huge pages

Tried next, in [mb5-thp](microbench-mb5-thp.md): no net gain.

The common cost behind the slow writes, the 2 GB memory test and process start-up is
first-touch memory under nested virtualization. Firecracker 1.18 can back guest memory
with huge pages (`huge_pages` in the machine config;
[docs](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/hugepages.md)):

- `Transparent` uses `madvise(MADV_HUGEPAGE)` and needs no reserved pool. P70's WSL
  kernel has transparent huge pages in `madvise` mode, so it should work as is.
- `2M` uses hugetlbfs and needs a reserved pool of 2 MiB pages: 4 GiB per VM, taken from
  P70's memory up front. The kernel supports it, but no pool is reserved today.
- Trade-off: the balloon reports free pages at 4 KiB granularity, so it cannot hand
  huge-page-backed memory back to the host. During real jobs it handed back nothing
  anyway ([vm-vs-container-single](vm-vs-container-single.md)).

## State after the run

The new image (sha256 `2abab227…`, built 2026-12-19 04:50 UTC) is installed on P70, and the
previous image is kept as `runner-2.339.0.ext4.bak-20261219T044956Z`. The controller,
launcher and build script are installed with `.bak-20261219T044956Z` copies of the old
ones. Teardown was clean after every run, and no microVM, jail or VM cgroup was left. Raw
logs: `/var/log/runnerpool/microbench-mb4-nosync.log`, `microbench-mb4b-nosync.log` and
`nosync-test.log` in the `omnilink-ci` distro.
