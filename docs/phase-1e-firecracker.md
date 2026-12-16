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

## Not done yet

1. **The jailer:** chroot, cgroups, a fresh mount namespace and seccomp per VM, with the
   VM starting as root and dropping to `rp-vm`. The prototype ran Firecracker directly as
   an unprivileged user with Firecracker's default seccomp filters.
2. **Networking:** a TAP device per VM, plus nftables rules equivalent to the container
   workers' (public hosts only).
3. **A runner inside the VM:** a guest image with the Actions runner and the CI
   dependencies (Python 3.12–3.14, Node 22, bubblewrap, Chromium libraries). The job's
   workspace and caches must fit the VM's disk.
4. **A fair CPU and disk comparison** (same binary, several runs, idle host), then one
   real OmniLink job in a microVM measured against a container worker.
