# Micro-benchmark mb3: microVM scratch-disk allocation

**Question.** Does a pre-allocated scratch disk make microVM writes cheaper? The scratch
image used to be a sparse file, so the WSL host's ext4 allocated its blocks during the
job, under the guest's fsyncs ([mb2](microbench-mb2.md) follow-up).

**What ran.** `rp-bench` in a microVM worker of the standard size (3 vCPU, 4 GiB, 20 GiB
scratch, balloon on, Sync block engine), with the scratch image allocated three ways
(`RP_VM_SCRATCH_ALLOC`, new in `runnerpool-fc-runner`):

| Mode | How the image is made | Host disk used at start |
|---|---|---|
| `sparse` (default) | `truncate`, then `mkfs.ext4` | 134 MiB |
| `falloc` | `fallocate`, then `mkfs.ext4 -E nodiscard` | 20 GiB (unwritten extents) |
| `zero` | `dd` from `/dev/zero` with `conv=fsync`, then `mkfs.ext4 -E nodiscard` | 20 GiB (written) |

`-E nodiscard` matters: without it `mke2fs` discards the whole image, which on a file
punches the pre-allocated blocks back out (checked: a 1 GiB `falloc` image went back to
33 MiB on disk).

Two sets of three rounds, 2026-12-19, with the production runner idle for all 18 runs:

- **mb3-alloc**, 04:00–04:11 UTC, order sparse → falloc → zero in each round;
- **mb3b-alloc**, 04:11–04:22 UTC, the reverse order, to separate position from mode.

```
MB_WAIT_S=600 MB_KINDS="vm-sparse vm-falloc vm-zero" runnerpool microbench 3 mb3-alloc
MB_WAIT_S=600 MB_KINDS="vm-zero vm-falloc vm-sparse" runnerpool microbench 3 mb3b-alloc
```

## Results

Seconds, lower is better: median of the six runs, with the range in brackets.

| Test | sparse | falloc | zero |
|---|---|---|---|
| Prepare the scratch image (host) | 0.09 (0.08–0.11) | 0.12 (0.10–0.13) | **16.05 (15.53–24.70)** |
| Write 1 GiB with fsync | 5.28 (5.21–10.70) | 5.23 (5.19–7.39) | 5.78 (5.41–8.06) |
| 20,000 small files | 2.42 (2.24–2.97) | 2.39 (2.26–4.43) | 2.51 (2.24–4.15) |
| CPU, 3 threads (control) | 6.36 (6.05–6.69) | 6.35 (5.92–6.75) | 6.06 (5.90–6.39) |

The fsync write per run, in run order:

| Set | Order | sparse | falloc | zero |
|---|---|---|---|---|
| mb3-alloc | sparse first | 10.70, 7.13, 5.27 | 7.39, 5.22, 5.19 | 5.41, 5.83, 8.06 |
| mb3b-alloc | sparse last | 5.29, 5.22, 5.21 | 5.43, 5.20, 5.24 | 5.72, 5.71, 5.91 |

## Findings

- **Pre-allocation does not help.** With the order reversed, sparse was as fast as
  falloc (5.21–5.29 s against 5.20–5.43 s), and zero-filled was the slowest of the three
  (5.71–5.91 s). The one slow sparse run, 10.70 s, was the very first run of the
  session, and sparse ran first in every round of the first set. That is a warm-up
  effect, not the cost of allocation.
- **Zero-filling is expensive.** Writing out 20 GiB adds 16–25 s to every VM's start,
  about doubling the provisioning time (16–21 s today), and writes 20 GiB to the laptop's
  SSD per job. `falloc` is free to prepare but gains nothing either.
- **So the cost is not on the host's disk at all.** Allocating blocks on the WSL ext4
  filesystem was not the expensive part. Correction (2026-12-19): an earlier version of
  this page said each flush goes down through the Windows VHDX to the SSD. It does not.
  RunnerPool's drives use Firecracker's default cache type, `Unsafe`, which does not
  offer the guest a flush command at all
  ([Firecracker docs](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/api_requests/block-caching.md)),
  so a guest fsync ends in the host's page cache. What the guest waits for is its own
  writeback: every request goes through virtio-blk and an exit to Firecracker, and under
  nested virtualization (KVM inside the WSL 2 Hyper-V VM) each exit is expensive. That
  also fits the async engine result.
- **Sparse stays the default.** The option stays in the launcher, off by default, for
  hosts where it might matter (for example a raw block device or a filesystem with
  costly allocation).
- **The idle numbers are better than mb2's.** The microVM's 1 GiB fsync write took about
  5.2 s here with production idle, against a median of 8.55 s in mb2 (mixed load, 5 GiB
  VM) and 7.76 s in the async test. These sets had no host or container runs, so the
  ratio to them needs the fully idle three-backend repeat that is still open.

## What is left for the disk-write cost

The remaining lever is in the guest: letting the test suite's throwaway data skip fsync
(for example `eatmydata`, or tmpfs for temporary databases). That is a change to the
workload, not to the VM, so it would also speed up containers.

## State after the run

Teardown was clean after every run (`cleanup jail=0 cgroup=0`); no microVM, jail or VM
cgroup was left. Raw logs: `/var/log/runnerpool/microbench-mb3-alloc.log` and
`microbench-mb3b-alloc.log` in the `omnilink-ci` distro on P70.
