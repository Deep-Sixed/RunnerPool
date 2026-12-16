# Phase 0: P70 hardware and virtualization audit

Audited 2026-12-16, read-only, while P70's existing single CI runner was running a job.
Nothing was installed, enabled or reconfigured.

## Summary

| Question | Answer |
| --- | --- |
| Compute | Intel Core i7-6820HQ (Skylake, 2015): 4 cores, 8 threads, 2.7 GHz base. A laptop CPU, so sustained all-core load is thermally limited |
| Memory | 32 GB DDR4-2133 (2 × 16 GB in 2 of 4 slots). **Upgradable to 64 GB** with two more 16 GB SODIMMs |
| Storage | Three SSDs, about 920 GB free: C: SATA 512 GB (Windows, 280 GB free), **D: NVMe 512 GB (the WSL distros, 420 GB free)**, E: SATA 240 GB (empty) |
| Host OS | Windows 11 Pro, Insider build 26300 |
| Hypervisor | Running (Virtual Machine Platform for WSL 2). Hyper-V, Windows Hypervisor Platform, Containers and Windows Sandbox are **not** enabled |
| WSL | WSL 3.0.5, kernel 6.18.58.1. No `.wslconfig`, so the WSL VM uses the defaults: **8 vCPUs, 15 GB RAM, 4 GB swap** |
| KVM inside WSL | **Yes.** `/dev/kvm` exists, `kvm_intel` `nested=Y`, and the guest CPU exposes `vmx`, `ept` and `vpid`. A probe created a KVM VM and a vCPU (API version 12). So microVMs are possible inside WSL as nested virtualization |
| Containers | Rootless Podman 5.7 on cgroup v2, already used by the existing runner |
| Power | On AC, battery at 98% |
| GPU | NVIDIA Quadro M3000M (4 GB), Intel HD 530. Not relevant to CI yet |

## What one CI job uses today

The existing runner is one rootless Podman container (limit 3 CPUs, 5 GiB). During an
OmniLink test job:

| Measure | Value |
| --- | --- |
| CPU | about 0.9 cores on average (the suite is mostly single-threaded) |
| Memory | 1.7 GB of the 5.4 GB limit |
| WSL load average | 1.3 on 8 vCPUs |
| Duration | about 30 minutes per job; 3 jobs (Python 3.12, 3.13, 3.14) per pull request, one after another |

**The host is mostly idle while the queue waits.** About 7 of 8 threads and most of the
memory go unused. Concurrency, not a faster machine, is what removes the bottleneck.

## Capacity estimate

These figures are for jobs like OmniLink's. They are to be measured in Phase 1.

| Configuration | Concurrent workers | Limited by |
| --- | --- | --- |
| Today's WSL defaults (8 vCPU, 15 GB) | **3** comfortably, 4 at a stretch | Physical cores (4) and laptop thermals; memory is fine at about 2 GB per job |
| WSL raised to about 22 GB (`.wslconfig`) | 4 | Physical cores and thermals |
| 64 GB RAM upgrade | 4–6, or fewer microVMs with their own kernels | Cores and thermals; microVMs add a guest kernel's memory each |
| Windows VMs (Hyper-V) | 1–2 | Each Windows guest needs about 4 GB or more, and Hyper-V is not enabled |

For one OmniLink pull request, 3 concurrent workers would cut CI from about 90 minutes
(3 jobs in a row) to about 30–35, and stop one pull request from blocking the others.

## Findings that shape the design

1. **WSL keeps memory it no longer needs.** Windows shows WSL's memory process holding
   15.4 GB, while Linux reports 11 GB of it as page cache. With no `.wslconfig`, page cache
   is not handed back to Windows promptly. Setting
   `autoMemoryReclaim` (`gradual` or `dropcache`) and an explicit `memory=` limit should
   come before adding workers.
2. **MicroVMs are feasible under WSL**, but as nested virtualization: Windows'
   hypervisor, then the WSL VM, then the microVM. Nested EPT on a Skylake laptop has a
   cost that must be measured (boot time, test-suite time, I/O) before choosing it.
3. **Containers share the WSL kernel.** Rootless Podman with no capabilities, seccomp
   and the existing egress rules is a reasonable boundary for our own trusted
   repositories. It is **not** a sufficient boundary for untrusted public pull requests
   (see the README). A microVM, with its own kernel, is the candidate for that.
4. **Windows workers are expensive here.** Hyper-V is off; enabling it needs
   administrator rights and a reboot, and each Windows guest needs several GB. A Windows
   bank is a later, optional track.
5. **One WSL VM serves every distro.** The existing CI distro and the owner's own
   Ubuntu share the same 8 vCPUs and 15 GB. A pool must budget for the owner's own use,
   or move to a dedicated VM (Hyper-V) later.
6. **E: is an empty 240 GB SSD.** It could hold worker images and caches, away from the
   distros on D:. NVMe D: is the faster place for worker disks.
7. **Insider build.** Windows build 26300 is an Insider flight. WSL and hypervisor
   behaviour can change with a flight, so the pool should re-verify itself after Windows
   updates.

## Not measured yet

- Sustained thermal throttling under 3–4 concurrent jobs.
- Nested-virtualization overhead: Firecracker or Cloud Hypervisor boot time and
  test-suite time compared with a container.
- Disk I/O under concurrent jobs.
- Whether the WSL VM's 8 vCPUs and the Windows host compete badly under load.

## Recommended Phase 1 experiments

Each needs the owner's go-ahead, because it changes P70.

1. **`.wslconfig`:** an explicit memory limit (about 20–22 GB), `autoMemoryReclaim`, and
   `processors=8`. It takes effect after `wsl --shutdown`, which briefly stops the
   existing runner between jobs.
2. **Two to three ephemeral container workers** from the existing hardened image, each
   registered just-in-time for one job and removed afterwards. Measure throughput, queue
   wait, CPU, memory and thermals with 1, 2, 3 and 4 concurrent jobs.
3. **One microVM worker** (Firecracker first, Cloud Hypervisor second) inside a
   dedicated WSL distro. Measure boot time and the same OmniLink job's duration against
   a container.
4. **A decision record**: containers for trusted repositories, microVMs for untrusted
   ones, or one of the two, from those numbers.
