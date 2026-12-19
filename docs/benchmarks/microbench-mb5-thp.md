# Micro-benchmark mb5: transparent huge pages for microVM memory

**Question.** [mb4](microbench-mb4-nosync.md) traced the microVM's slow writes, memory and
process start-up to one cost: guest memory touched for the first time, about 300 MB/s
under nested virtualization. Firecracker 1.18 can ask the host kernel to back guest
memory with transparent huge pages (`huge_pages: "Transparent"`,
[docs](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/hugepages.md)),
which needs no reserved pool. Does that make first-touch memory cheaper?

**What changed.** The launcher takes `RP_VM_HUGEPAGES=None|Transparent|2M` (`VM_HUGEPAGES`
for workers; default `None`) and passes it to Firecracker's machine config. The memcheck
events now also record `anon_huge_mb`, the Firecracker process's `AnonHugePages`, so each
run shows whether huge pages were really used. The micro-benchmark gained a `vm-thp` kind.

**Host.** P70's WSL kernel: `transparent_hugepage/enabled` and `defrag` both `madvise`,
no hugetlbfs pool, free page reporting order 5 (128 KiB). About 4.3 GB free and 12.2 GB
available at the start (the rest page cache).

**What ran.** `rp-bench` in a standard microVM worker (3 vCPU, 4 GiB, 20 GiB sparse scratch,
balloon on, Sync engine, fsync on), with 4 KiB pages (`vm`) and transparent huge pages
(`vm-thp`). Two sets of three rounds in opposite orders, 2026-12-19, production runner
idle for all 12 runs:

- **mb5-thp**, 06:11–06:19 UTC, order vm → vm-thp;
- **mb5b-thp**, 06:19–06:26 UTC, order vm-thp → vm.

## Results

Seconds, lower is better: median of six runs, with the range in brackets.

| Test | 4 KiB pages (default) | Transparent huge pages | Change |
|---|---|---|---|
| Write 1 GiB (`dd conv=fsync`) | 5.79 (5.17–6.37) | **4.43 (3.94–6.76)** | **−23 %**, ranges overlap |
| Read 1 GiB back (page cache) | 0.14 (0.13–0.20) | 0.31 (0.23–0.36) | +0.17 s, in every run |
| 20,000 small files, then `sync` | 2.48 (2.28–3.30) | 2.33 (2.24–4.31) | −6 %, ranges overlap |
| Start 3,000 processes | 3.53 (3.50–3.56) | 3.52 (3.44–3.58) | none |
| Start Python 200 times | 2.95 (2.91–3.06) | 2.91 (2.88–3.05) | none |
| Touch 2 GB of new memory | 6.78 (6.27–7.13) | **7.73 (7.25–8.92)** | **+14 %**, ranges barely touch |
| CPU, 1 thread (control) | 4.58 (4.44–4.65) | 4.68 (4.40–4.97) | +2 % |
| CPU, 3 threads (control) | 6.26 (5.89–6.52) | 6.50 (6.21–6.78) | +4 % |

Memory on the host side (the VM's cgroup), same in both modes within 20 MB:

| Point | 4 KiB pages | Transparent huge pages |
|---|---|---|
| After the disk tests | 3,283–3,294 MB | 2,946–3,314 MB, of which 1,302–1,584 MB huge |
| After touching 2 GB | 4,216–4,224 MB | 4,216–4,224 MB, of which 1,404–1,584 MB huge |
| After the guest drops its cache | 1,409–1,429 MB | 1,406–1,420 MB, of which 272–290 MB huge |

## Findings

- **Huge pages were used, but only for part of the memory.** About 1.3–1.6 GB of the
  VM's 4 GiB was backed by 2 MiB pages; the kernel fell back to 4 KiB pages for the rest,
  presumably where it found no free 2 MiB block.
- **The test that measures first-touch memory got slower, not faster.** Touching 2 GB of
  new memory took 14 % longer, and was slower in five of six pairs. With `defrag=madvise`
  the kernel compacts memory synchronously at fault time to find 2 MiB blocks, and
  zeroes a whole 2 MiB page per fault; that is the likely cause, not verified.
- **The 1 GiB write got faster** (−23 % at the median), but the spread is wide and the
  first huge-page run was the slowest of all twelve. Reading the same 1 GiB back from
  the guest's page cache got slower in every run (0.14 → 0.31 s, small in absolute terms).
- **Process start-up, Python and CPU were unchanged.** So the TLB benefit huge pages
  usually bring does not show here.
- **The balloon still hands memory back.** After the guest dropped its cache, both modes
  fell to about 1.4 GB. Free page reporting works in 128 KiB blocks, so the kernel splits
  huge pages to release them (huge-backed memory fell from about 1.5 GB to 280 MB).
- **So it stays off.** `VM_HUGEPAGES` defaults to `None`. One test faster, the test that
  targets the cost slower, the rest unchanged: not enough to justify a real 40-minute
  job or the extra setting.

## What would be left to try

- `defrag=defer+madvise` on the host would stop synchronous compaction at fault time.
  It is a host-wide kernel setting that also affects the production runner, so it was
  not changed.
- `2M` (hugetlbfs) would give every page a 2 MiB backing, but needs 4 GiB per VM
  reserved up front and taken out of P70's memory for good, and the balloon could no
  longer hand memory back.

## State after the run

The launcher and controller from commit `cde9fe2` are installed on P70, with
`.bak-20261219T061134Z` copies of the old ones. Defaults are unchanged (`None`). Teardown
was clean after every run: no microVM, jail or VM cgroup was left. Raw logs:
`/var/log/runnerpool/microbench-mb5-thp.log` and `microbench-mb5b-thp.log` in the
`omnilink-ci` distro.
