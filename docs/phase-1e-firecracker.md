# Phase 1E — Firecracker microVM prototype (P70)

Started 2026-12-16 while the 1-worker container baseline was running. The probe used a
single vCPU and 512 MiB, and lasted 16 s (12:15:53–12:16:09 UTC), so it overlaps the
baseline's metrics only briefly.

## Setup

[`controller/firecracker/setup-firecracker.sh`](../controller/firecracker/setup-firecracker.sh)
is idempotent and runs in the same WSL distro as the container workers:

- **User:** `rp-vm` (uid 2003), in the `kvm` group and nothing else. It is separate from
  the production runner's user and the container workers' user.
- **Firecracker v1.18.0** and its jailer, installed from the GitHub release after
  `sha256sum -c` against the release's checksum file.
- **Guest kernel `vmlinux-6.1.102` and `ubuntu-22.04.ext4` (300 MB)**, from Firecracker's
  CI artifacts. No newer CI prefix had both, so it fell back to v1.10. These artifacts have
  no published checksums, so their SHA-256 is recorded on first download and checked on
  every later run.
- **A probe copy of the root filesystem.** Its `/sbin/rp-init` prints the guest's uptime,
  runs a CPU test, prints the uptime again and reboots. With `reboot=k`, Firecracker exits
  when the guest reboots.

**KVM inside WSL:** `/dev/kvm` belongs to `root:kvm` (mode 660), the CPU has VMX, and
`kvm_intel nested=Y`.

## Probe ([`controller/firecracker/runnerpool-fc-probe`](../controller/firecracker/runnerpool-fc-probe))

Each VM had 1 vCPU, 512 MiB, a read-only root filesystem, no network and no API socket.
It ran as `rp-vm`, without the jailer.

| Boot | Exit | Guest uptime at init | Guest uptime at done | Launch → exit | SHA-256, 256 MiB |
|---|---|---|---|---|---|
| vm1 | 0 | 0.65 s | 2.77 s | 3.69 s | 2105 ms |
| vm2 | 0 | 0.64 s | 2.76 s | 3.64 s | 2100 ms |
| vm3 | 0 | 0.72 s | 2.89 s | 3.82 s | 2147 ms |

The same CPU test elsewhere: **2417 ms** on the WSL host and **1599 ms** in a rootless
container (`--cpus=1`, Ubuntu 24.04 image).

## What this shows

- **Nested Firecracker works on P70** (Windows → the WSL 2 VM → KVM → the microVM). All
  three boots succeeded.
- **Boot to init: about 0.65–0.72 s.** The fixed cost per VM (process start, boot,
  shutdown and exit), not counting the workload, is about 1.5 s. For comparison, a
  container worker took 5–8 s from registration request to online on GitHub, most of it
  GitHub API time, so VM boot time is not the bottleneck.
- **There is no sign of a large CPU penalty from nesting.** The CPU numbers cannot be
  compared precisely: each environment ran a different coreutils/OpenSSL build (guest
  22.04, container 24.04, host 26.04), each was measured once (three times for the VM), and
  the baseline and production jobs were loading the CPU at the same time. A fair comparison
  needs the same binary in all three, several runs, and an idle host.

## Step 2: jailer and networking ([`controller/firecracker/runnerpool-fc-netprobe`](../controller/firecracker/runnerpool-fc-netprobe))

**Constraint.** All WSL distros share one network namespace. On P70 it has
`ip_forward=0`, and Tailscale hooks the FORWARD chain there. Turning on forwarding for
the whole host would change routing for every distro and for the owner's Tailscale node,
so the design avoids it.

**Design.** Per VM:

- **Namespace:** a user and network namespace owned by `rp-vm` (uid 2003). It holds the
  VM's tap device `fc0` (172.30.0.1/30) and an uplink `tap0` created by `slirp4netns`,
  which runs as uid 2003.
- **Forwarding and NAT:** switched on **inside that namespace only**. Traffic leaves P70
  as ordinary sockets owned by uid 2003, so the existing RunnerPool egress table (now
  covering uids 2002 and 2003) applies the same policy as for container workers: public
  hosts only. (Until 2026-12-19 uid 2003 was added to the live rules by
  `runnerpool-fc-netprobe` editing `/etc/runnerpool/egress.nft`, while `setup-host.sh`
  still wrote uid 2002 only, so re-running it would have dropped the microVM rules.
  `setup-host.sh` now writes both uids, the launcher refuses to start a VM unless the
  live table covers uid 2003, and `tests/check.sh` checks it in CI.)
- **Jailer:** Firecracker's jailer runs as root. It creates a chroot (kernel and root
  filesystem hard-linked in), a new PID namespace, and a cgroup (`runnerpool-vm/<id>`,
  1 CPU, 640 MiB, all VMs together capped at 2 CPUs and 4 GiB). It joins the namespace
  above, then drops to uid/gid 2003 before starting Firecracker.

**Result** (committed version, a3be34d, 14:34 UTC; same behavior in the 13:09 run):

| Check | Result |
|---|---|
| Guest network | `eth0` 172.30.0.2/30, default route via 172.30.0.1 |
| Uplink ready | 22 ms after starting slirp4netns |
| First public connection | 0.03 s after init |
| 1.1.1.1:443, DNS for github.com, github.com:443 | reachable |
| LAN gateway, the Tailscale service address, slirp host gateway, this host's address | **blocked** |
| Host egress counters (uid 2003) | rejects counted on the local-address and private-range rules |
| VM | exit 0; 19.8 s including about 18 s of network tests |
| Cleanup | 0 processes, 0 jail directories, 0 cgroups |

**Bugs found on the way:**

- **The one-line nftables rule was invalid,** so the namespace had no masquerade rule
  and public traffic silently failed. The namespace setup now stops if `nft` fails.
- **Overlapping probes cleaned up each other's resources.** Each probe found its
  namespace with `pgrep -n "sleep infinity"`, which picks the newest match. Two probes
  that ran at the same time left one jail directory and one cgroup behind, which were
  removed by hand. The namespace PID now comes from a file written inside the namespace.

## Step 3: jailed process checked from outside; two VMs at once

Run 2026-12-16 16:08:47–16:09:08 UTC, during the w2-matrix benchmark. Two probes were
started at the same moment, and both running Firecracker processes were inspected from the
host.

| | VM 1 | VM 2 |
|---|---|---|
| uid / gid | 2003 / 2003 | 2003 / 2003 |
| Effective capabilities | none (CapEff 0) | none |
| NoNewPrivs | 1 | 1 |
| Seccomp | mode 2 (filter), 1 filter installed | same |
| Root | `/` inside its own mount namespace (the jailer pivots into the jail) | same |
| cgroup | its own `runnerpool-vm/<id>`: cpu.max 1 CPU, memory.max 640 MiB | its own, same limits |
| Network namespace | separate | separate (different inode) |
| PID namespace | its own, not the host's | its own |

Both VMs use the same internal addresses (172.30.0.0/30) in separate namespaces, with no
collision. Each one's uplink was ready in 32–39 ms and its first public connection came
0.04–0.05 s after init. In each: public hosts and github.com were reachable; the LAN
gateway, Tailscale, slirp's host gateway and this host's address were blocked. Both
exited 0 in about 20.3 s. The host egress counters doubled, so both VMs' blocked attempts
were caught on the host. Each probe removed only its own resources: afterwards there were
0 jail directories, 0 cgroups, 0 `rp-vm` processes and 0 Firecracker processes.

The bounding capability set (CapBnd) stays full. With CapEff at 0 and NoNewPrivs set, the
process cannot regain capabilities. Dropping CapBnd too would be extra hardening.

## Step 4: what a CI job needs from the guest ([`controller/firecracker/runnerpool-fc-capprobe`](../controller/firecracker/runnerpool-fc-capprobe))

Run 2026-12-16 16:18:07–16:18:13 UTC, during w2-matrix: one jailed VM (1 vCPU, 512 MiB,
no network) with three drives.

| Check | Result |
|---|---|
| **Secret drive** (`vdb`, raw, read-only) | The guest read 64 bytes; their hash matched what the host wrote (`81c00ceb81e7…`); the kernel reported the drive as read-only. The guest kept the secret only in tmpfs. The host shredded the drive file after the VM exited. The secret was not in the VM's config file and never on the kernel command line |
| **Scratch disk** (`vdc`, 2 GiB sparse ext4, per VM) | Mounted read-write (nodev, nosuid) at `/work`; 256 MiB written and synced; 1.6 GB free. The root filesystem stayed read-only |
| **Unprivileged user namespaces** | As `nobody`, `unshare --user --map-root-user --mount --pid` succeeded (uid 0 inside); `max_user_namespaces=1911`. This is what bubblewrap and OmniLink's sandbox tests need |
| **cgroup v2** | cpuset, cpu, io, memory, hugetlb, pids |
| **overlayfs** | works |
| **seccomp** | the kernel supports filters (8 actions available) |
| VM | exit 0 after 6.2 s; jail and cgroup removed |

**Conclusion:** the CI guest kernel (6.1.102) has the features the OmniLink suite checks
for, and both delivery paths work: a one-time secret drive for the runner's registration
and a scratch disk for the workspace. What remains is the image itself.

## Step 5: the runner image ([`build-runner-image.sh`](../controller/firecracker/build-runner-image.sh), [`runnerpool-fc-runner`](../controller/firecracker/runnerpool-fc-runner))

**The image** is built from the CI container image `gh-runner-omnilink:2.339.0` itself, so
the microVM and the container workers run exactly the same toolchain.

- **Build:** `podman export` as the worker user, unpack as root with numeric owners, add
  two init stages, then `mkfs.ext4 -d`.
- **Time and size:** 46–49 s (20–23 s of it the export) at `nice 19` / `ionice` idle
  priority, giving a 1,723 MiB image. Its SHA-256 is recorded on each build.

**Guest boot:**

1. **Stage 1** mounts the per-VM scratch disk and builds an overlay with the read-only
   image as the lower layer and the scratch disk as the upper. It then uses
   **`pivot_root`** into that overlay.
2. **Stage 2** mounts `/sys`, cgroup2, `/dev/pts`, a 512 MiB `/dev/shm` (for Chromium) and
   `/tmp`. It reads the one-time secret drive, copies the runner template, drops to the
   image's `runner` user (uid 2001) with no-new-privileges, and starts
   `Runner.Listener run` with the JIT config in its environment, never on a command line.
   With the secret `TEST`, it runs checks instead of registering.

**Launcher:** `runnerpool-fc-runner test|jit VCPU MEM SCRATCH_GIB`. It sets up the same
per-VM namespace, uplink and jailer as step 2, plus three drives: the image (read-only), a
secret drive (read-only, shredded after exit) and a sparse scratch disk (destroyed after
exit).

**Test** (1 vCPU, 1 GiB, 4 GiB scratch), run 16:23:03–16:27:26 UTC during w2-matrix at idle
priority, including two image builds:

| Check | First image | After the fix |
|---|---|---|
| Stage 2 reached | 1.00 s | 1.20 s |
| uid as `runner` | 2001 | 2001 |
| **bubblewrap** `--unshare-all --ro-bind / / true` | **failed**: "No permissions to create new namespace" | **ok** |
| prlimit / Python / runner | present / 3.12.3 / 2.339.0 | same |
| HTTPS api.github.com (filtered uplink) | 200 | 200 |
| 200 MiB write as `runner`, fsync | 72.6 MB/s | 98.6 MB/s |
| Total / cleanup | 18.1 s / clean | 18.8 s / clean |

**The bubblewrap failure** came from stage 1 entering the overlay with a bare `chroot`.
The kernel refuses to create a user namespace for a process whose root is not the root of
its mount namespace. Step 4's probe ran without a chroot, so it passed. `pivot_root` fixed
it.

## Step 6: controller hook and the microVM worker lifecycle

**Commands added to the controller:**

- `runnerpool spawn-vm N [LABEL]` registers a single-use JIT runner under its own label
  (`LABEL_VM`, default `runnerpool-vm`), so container benchmarks that target
  `runnerpool-exp` never hand jobs to VMs.
  - The JIT config goes to a root-only file that the launcher reads and shreds at once;
    the guest gets it on the one-time secret drive.
  - The VM runs in a systemd unit (`rp-v-*`, `KillMode=mixed`). Sizes come from the
    config: `VM_VCPU`, `VM_MEM` and `VM_SCRATCH`, default 3 vCPU, 5 GiB and 20 GiB.
- `runnerpool stop NAME` stops one worker, container or VM, and deletes only its
  registration. `reap` would stop every container worker, including a benchmark's.

**Lifecycle test.** Run 16:35–16:44 UTC during w2-matrix, with the label
`runnerpool-vm-test`, which no workflow targets, at 1 vCPU and 1 GiB. Final run:

| Step | Result |
|---|---|
| spawn-vm → online on GitHub | 17.2 s (container workers: about 5 s) |
| While running | Firecracker as uid 2003, seccomp mode 2; no JIT config in any command line; the registration file shredded once read |
| `stop` | 3.7 s. The launcher saw the VM running, used `cgroup.kill`, and confirmed it was gone |
| Afterwards | registration deleted; 0 Firecracker processes, 0 `rp-vm` processes, 0 jails, 0 cgroups, 0 registration files |
| w2-matrix | unaffected; its two container workers kept running |

**Bugs found on the way.** Leftovers from each were removed by hand:

1. **Wait loop:** the wait for Firecracker's PID only slept once the jailer had exited,
   so it gave up within milliseconds and tore the jail down while the VM was starting.
   It now waits up to 5 s for the PID file or the VM's cgroup.
2. **SIGTERM is ignored:** under `--new-pid-ns`, Firecracker is the init of its own PID
   namespace, so the kernel drops SIGTERM sent from outside (measured: still running 5 s
   later). Teardown now uses `cgroup.kill`. The VM keeps no state worth a graceful stop.
3. **`systemctl stop` killed the teardown's own helpers.** The default
   `KillMode=control-group` signals every process in the unit and keeps rescanning for
   new ones, so the teardown's `grep` was killed and read as "VM not running". It could
   equally have interrupted `shred`. VM units now use `KillMode=mixed`, and the liveness
   check uses only shell builtins.

**Secret drive shredded early (verified 2026-12-17 02:43 UTC).** The secret drive used to
stay in the jail until teardown. The launcher now watches the guest console and shreds the
drive as soon as stage 2 has read it. In the test run that was 8.8 s after start, while
the VM was still running; the VM exited at 10.8 s, and teardown was clean. The guest does
not need the drive again; the listener keeps the config in its environment.

**MicroVMs in the autoscaler (verified).** `runnerpool autoscale MAX [IDLE] vm` watches the
queue for `runnerpool-vm` jobs and starts microVM workers to match. When idle it stops only
microVM workers, via the new `runnerpool stop-vms`. With nothing queued it started no VM
and exited after its 30 s idle limit (02:43:45–02:44:23). The Windows bench wrapper takes
`-Kind vm`.

## Step 7: a real OmniLink job in a microVM (2026-12-17)

OmniLink run 49978250538, `runnerpool-bench` with profile `single` and `runner_label`
`runnerpool-vm`, ran `test (3.12, slot 1)` on microVM `rp-v-234608-27898` (3 vCPU,
5,120 MiB, 20 GiB scratch disk). It used `autoscale 1 300 vm`.

| Step | Result |
|---|---|
| Queue → runner online | 18.2 s provisioning; job started 32 s after dispatch |
| Secret drive | shredded 12.4 s after start |
| Job | **success, every step**, 2,541 s (42.4 min), including the bubblewrap-based tests |
| End | `listener exit=0`, guest powered off after 2,558.6 s; `cleanup jail=0 cgroup=0` |
| After `runnerpool-bench stop` | 0 Firecracker or `rp-vm` processes, jails, cgroups, JIT files, units or registrations |

The same job in a container right after took 2,091 s, so the microVM was 22 % slower and
held about 3 GB more host memory. Details:
[vm-vs-container-single](benchmarks/vm-vs-container-single.md).

## Step 8: giving guest memory back to the host (2026-12-17)

In the real job, the microVM held about 3 GB more host memory than a container.
Firecracker keeps every page the guest has touched, even after the guest frees it.

**Change.** Each VM now gets a virtio balloon that stays deflated (amount 0), with **free
page reporting** on. The guest kernel (6.1.102, balloon and page reporting built in)
reports freed pages, and Firecracker releases them on the host. `RP_VM_BALLOON=0` turns it
off.

**Optional cache trim.** Free page reporting cannot return page cache, because to the
guest that memory is in use. With `RP_VM_TRIM_MB=N`, a root loop in the guest drops clean
page cache every 30 s once it exceeds N MiB. The job cannot stop it. It is **off by
default** until a real job shows what it costs: files the job reads again come back from
the host's page cache, through virtio.

**Measured** with the `rp-bench` workload in a 3 vCPU, 5 GiB VM. Host memory is the VM
cgroup's `memory.current`, recorded at markers the guest prints. The production runner was
busy, which affects the timings but not the memory:

| Point in the run | balloon off | balloon on | balloon on, trim 256 MiB |
|---|---|---|---|
| after disk tests | 3,660 MB | 2,710 MB | — |
| after allocating and freeing 2 GB | 4,455 MB | 3,970 MB | 3,713 MB |
| 5 s later (guest cache 834 / 834 / 158 MB) | 4,453 MB | **2,696 MB** | 2,859 MB |
| after the guest drops its cache | 4,426 MB | **1,160 MB** | 1,983 MB |

- **Without the balloon, nothing comes back.** The VM stays at about 4.4 GB after the
  guest has freed almost everything.
- **With it, freed memory comes back within seconds.** This was 1.3–1.8 GB in this
  workload, and about 3.3 GB once the cache was dropped.
- **Timing varies.** Reporting is asynchronous, in 2 MB or larger blocks, which explains
  the spread between runs.
- **In a real job it does not help** (vm2-balloon, 2026-12-17, see
  [vm-vs-container-single](benchmarks/vm-vs-container-single.md#follow-up-vm2-balloon-the-same-job-with-the-balloon-on-2026-12-17)).
  The VM reached its full 5.2 GB within 5 minutes and stayed at 4.8–5.1 GB, because the
  guest keeps free memory as page cache. The run time was 2,465 s, against 2,541 s
  without the balloon, so it costs nothing either. It stays on: it helps between bursts
  and costs nothing. The memory levers for real jobs are the cache trim and VM size.
- **Cache trim on a real job** (vm3-trim, `VM_TRIM_MB=1024`): VM memory mean / peak 3,610 /
  4,054 MB, against 4,255 / 5,243 MB with the balloon alone and 2,505 / 3,211 MB for a
  container. The run time (2,784 s) is inconclusive: the production runner was busy for
  about 65 % of it. The trim stays opt-in.
- **A 4 GiB VM on a real job** (vm4-4gib): passed with no out-of-memory events, in
  2,497 s even with production busy throughout (5 GiB with production idle: 2,465 s).
  Memory mean / peak 3,717 / 4,344 MB. **`VM_MEM` now defaults to 4096.**

**Metrics.** The sampler now records `vm_cpu_pct`, `vm_mem_mb` and `vms` from the
`runnerpool-vm` cgroup. The report counts microVM spawns and checks microVM units, jails,
cgroups and `rp-v-*` registrations for leftovers.

## Not done yet

1. ~~A fair CPU and disk comparison.~~ Done: see
   [microbench-mb2](benchmarks/microbench-mb2.md). `RP_VM_IO=Async` (io_uring) was then
   measured against the default Sync engine: no meaningful gain, so Sync stays the
   default (details in the same document). A pre-allocated scratch image
   (`RP_VM_SCRATCH_ALLOC=falloc|zero`) gave no gain either, and zero-filling costs
   16–25 s per VM: see [microbench-mb3-alloc](benchmarks/microbench-mb3-alloc.md).
   Skipping fsync in the guest (`VM_NOSYNC=1`) did not change the 1 GiB write either: its
   cost is first-touch guest memory. See [microbench-mb4-nosync](benchmarks/microbench-mb4-nosync.md).
2. ~~A real job with the balloon on.~~ Done: no memory saving during the job (above).
   The cache trim (vm3-trim) cut the peak by 1.2 GB to 4.05 GB. A 4 GiB VM (vm4-4gib)
   held 4.34 GB at peak with no loss of speed and is now the default.
3. ~~Sample the `runnerpool-vm` cgroup in the metrics sampler.~~ Done (step 8).
4. ~~Drop the JIT config from the listener's environment.~~ Not possible: see
   [ADR 0001](adr/0001-worker-isolation-backend.md), "The runner credential inside a
   worker".
