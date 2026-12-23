# ADR 0001: Worker isolation backend on P70

**Status:** Accepted by the owner, 2026-12-19 (proposed 2026-12-17). The architecture is
decided. Admitting untrusted workloads to microVMs, and any production use, still depend
on the validation under *Follow-up validation*; see *Scope of this acceptance*.

## Context

RunnerPool runs disposable CI workers on P70, a 4-core / 8-thread laptop whose WSL 2 VM is
capped at 18 GB and 8 CPUs. The first workload is OmniLink's gateway test suite: about
35 minutes per job, needing bubblewrap, user namespaces, Chromium and Node 22. Later
workloads include QuorumGit's coding agents.

**The requirements** (owner):

- workers are single-use;
- they are isolated from P70's own services, the LAN and Tailscale;
- they cannot be reached by production CI;
- they leave nothing behind;
- untrusted public pull requests stay on GitHub-hosted runners until a disposable
  isolation boundary has been validated.

**The options** are two worker backends, both built from the same runner image
(`gh-runner-omnilink:2.339.0`).

### A. Rootless Podman containers (`rp-worker`, uid 2002)

The container gets no capabilities, no-new-privileges, the production seccomp profile and
`--init`. Its network goes through slirp4netns with the host's egress rules (public hosts
only). Each container is limited to 3 CPUs and 5 GiB; all containers together are capped
at 6 CPUs and 12 GiB on `user@2002`.

### B. Firecracker microVMs (`rp-vm`, uid 2003)

The VM runs under the jailer: chroot, its own PID and mount namespaces, seccomp in filter
mode, no effective capabilities, and its own cgroup. Its network uses a per-VM user and
network namespace with NAT inside it only, and slirp4netns as uid 2003 under the same host
egress rules. The registration arrives on a one-time read-only drive. Each VM gets a
per-VM scratch disk as the upper layer of an overlay, and the image stays read-only.

## Evidence (all on P70, 2026-12-16/17)

| | A. Container | B. MicroVM |
|---|---|---|
| Real OmniLink jobs run | 14 on 14 single-use runners (w1–w4, ct1-single), all succeeded | **4** on 4 single-use VMs (vm1-single, vm2-balloon, vm3-trim, vm4-4gib), all succeeded, all steps |
| Same job, back to back (`test (3.12)`, [comparison](../benchmarks/vm-vs-container-single.md)) | **2,091 s**; `pytest` 1,934 s | **2,541 s (+22 %)**; `pytest` 2,361 s |
| Worker memory on that job, mean / peak | 2.5 / 3.2 GB (pool cgroup) | 4.3 / 5.2 GB at 5 GiB; 3.7 / 4.3 GB at 4 GiB, the new default (VM cgroup; the guest fills its memory with page cache) |
| Provision (registration request → online on GitHub) | 4.9–9.8 s (7.1 s in ct1-single) | 17.2–18.2 s (includes formatting the scratch disk) |
| Graceful stop / cleanup | 2.0 s, exit 0 / 0.11 s | 3.7 s (cgroup.kill; no state to keep) / clean |
| Leftovers after runs | 0 | 0 (after three teardown bugs were fixed) |
| Kernel shared with the host | **yes** (the WSL kernel) | **no** (guest kernel 6.1; host-side KVM via nested virtualization) |
| Egress policy | public only; verified | public only; verified, including two VMs at once |
| Credential exposure | host: env file (0600), deleted within seconds. Worker: readable by the job (see below) | host: one-time read-only drive, shredded 9–12 s after start. Worker: readable by the job (see below). Neither puts it on a command line |
| CI toolchain (bubblewrap, Python, runner, HTTPS) | verified on real jobs | verified on a real job (bubblewrap needed `pivot_root`) |
| Per-worker overhead | negligible | about 1.5 s boot/shutdown; 1.7 GB image (shared, read-only) |
| Operational complexity | low | higher: jailer, per-VM namespaces, image builds, teardown edge cases |

**Concurrency on P70 (containers):**

| Workers | Wall time | Speed-up | Notes |
|---|---|---|---|
| 1 | 6,470 s | 1.00× | |
| 2 | 4,675 s | 1.38× | |
| 3 | 2,706 s | 2.39× | 90 % of samples ≥ 90 °C, no throttling |
| 4 (4 jobs) | 2,999 s | 4.80 jobs/h (w3: 3.99) | jobs +34 to +44 %; 96 % of samples ≥ 90 °C; no throttling |

Jobs run 16–29 % slower when sharing the machine.

## Decision

1. **Trusted workloads** (the owner's own repositories' branches, including OmniLink CI):
   use **rootless container workers (A)** as the default. They are proven on 14 real
   jobs, start fastest, and are simplest to operate. Concurrency: **2 (at most 3) while the separate production
   runner shares P70**, since 4 pushed a production job past its 45-minute timeout; **3 (at
   most 4) once production is a RunnerPool bank**.
2. **Untrusted or higher-risk workloads** (public pull requests, if ever allowed;
   coding agents running generated code): use **microVM workers (B)**, which have a
   separate kernel and run under the jailer. This covers QuorumGit's disposable agent
   environments. B has passed four real jobs and the comparison (see the evidence above);
   untrusted workloads are admitted only once the isolation and lifecycle validation under
   *Follow-up validation* has passed. Until then, untrusted public pull requests stay on
   GitHub-hosted runners, as the owner required.
3. **MicroVM settings:** 4 GiB per VM by default (`VM_MEM=4096`); **at most 2 microVMs at
   once** (`VM_MAX=2`; two fit the 12 GiB pool at about 8.7 GB); the memory balloon on;
   the guest page-cache trim optional (`VM_TRIM_MB`, off by default).
4. **Keep the interface backend-neutral:** one label per bank (`runnerpool-exp`,
   `runnerpool-vm`), `autoscale … container|vm`, and the same events, report and residue
   checks for both. More backends can be added later.

## Scope of this acceptance

Accepting this ADR settles the architecture only. It does not:

- change production routing: OmniLink CI stays on its production runners
  (`p70-omnilink`, `friday-omnilink`);
- migrate any existing runner to RunnerPool;
- admit untrusted pull requests or other untrusted workloads to any self-hosted worker.

Each of those is a separate owner decision, taken after the relevant follow-up validation.

## The runner credential inside a worker

Checked in the GitHub runner's source for v2.339.0, the version both backends run:

- `Runner.Listener/CommandSettings.cs` reads `ACTIONS_RUNNER_INPUT_JITCONFIG` and removes it
  from its environment, so `Runner.Worker` and the job's steps do not inherit it.
- `Runner.Listener/Runner.cs` then decodes the JIT config and writes each entry to a file in
  the runner's root directory (`.runner`, `.credentials`, `.credentials_rsaparams`). These
  include the private key the runner signs its session with.
- Job steps run as the same user as the listener, so a job can read those files. The
  original environment block in `/proc/<listener>/environ` is readable too. Making the
  listener binary execute-only, which would make it non-dumpable, would close the second
  path but not the first.

The same holds on GitHub-hosted runners: a job can always read its own runner's
credentials. So RunnerPool limits what they are worth rather than hiding them:

- each worker is a **single-use JIT runner** that GitHub gives one job;
- it carries **one label**, with no defaults;
- its **registration is deleted** and the worker destroyed when the job ends;
- **the host never keeps a copy**: the env file or secret drive is gone within seconds.

What a stolen credential could still do during the job, such as keep that runner's session
open, is limited to that one registration.

## Consequences

- **Production CI:** OmniLink CI could move to container banks once the owner approves;
  the production runner would then become a RunnerPool bank. That would also solve the
  drain problem from Phase 1A: an ephemeral runner finishes its job and is simply not
  replaced.
- **MicroVM cost:** heavier to run on this laptop because of nested KVM, a 1.7 GB image
  and slower provisioning. Measured on real jobs: about 22 % longer than a container
  (2,465–2,541 s against 2,091 s, single runs), and at the 4 GiB default about 1.1 GB more
  host memory at peak (4.34 GB against 3.21 GB). That is acceptable where isolation
  matters more than seconds.
- **Heat:** with 3 or more workers P70 runs at 90–93 °C. Limits on concurrency and the
  battery/thermal policy remain owner decisions.

## Resolved before acceptance

- ~~One real OmniLink job in a microVM against the same job in a container.~~ Done
  2026-12-17. Both succeeded; the microVM took 22 % longer and about 3 GB more host
  memory. See [vm-vs-container-single](../benchmarks/vm-vs-container-single.md).
- ~~MicroVM memory.~~ Resolved 2026-12-17: the balloon with free page reporting is on by default. It returns
  1.3–3.3 GB in synthetic tests, but nothing during a real job: the VM filled its 5 GiB
  with page cache and stayed there (vm2-balloon). The opt-in cache trim
  (`VM_TRIM_MB=1024`) cut the real job's peak to 4.05 GB (vm3-trim); its run-time cost
  is still unclear because production was busy. A 4 GiB VM (vm4-4gib) passed with no
  out-of-memory events and no loss of speed, at a 4.34 GB peak. It is now the default, and
  two VMs fit the 12 GiB pool. That is still about 1.1 GB above a container.
- ~~Runner credential inside the worker.~~ Settled 2026-12-17: it cannot be hidden from
  the job (see "The runner credential inside a worker" below), so the controls are
  single use, one label and deletion with the worker.
- ~~A fair CPU and disk micro-benchmark.~~ Done 2026-12-17
  ([microbench-mb2](../benchmarks/microbench-mb2.md)). CPU work runs at the same speed
  in all three. The microVM is slower at first-touch memory (about 3×), at starting
  processes (about 1.5×) and at fsync-heavy writes (4–7×), which explains the 22 % on
  the real job.

## Follow-up validation (after acceptance)

Further optimization can proceed independently of this decision.

- **Isolation and lifecycle validation**, required before any untrusted workload: escape
  and reach tests against P70's services, the LAN and Tailscale; cancellation, failure
  recovery, credential lifetime and resource exhaustion; residue after each.
- **Two concurrent microVMs on a real workload:** the egress check ran two VMs at once, but
  no real jobs have run in two VMs together.
- **Disk-write cost:** Firecracker's async (io_uring) block engine gave no clear gain
  (1 GiB fsync write 6.21 s against 7.76 s, overlapping ranges; small files unchanged), so
  the default engine stays. A pre-allocated scratch disk (fallocated or zero-filled) gave
  no gain either ([mb3-alloc](../benchmarks/microbench-mb3-alloc.md), 2026-12-19), so the
  image stays sparse. Skipping fsync in the guest (`VM_NOSYNC=1`,
  [mb4-nosync](../benchmarks/microbench-mb4-nosync.md)) left the 1 GiB write where it was:
  the cost is first-touch guest memory, not the disk. It sped up sync-heavy small-file
  work by 27 % but slowed process start-up by 7 %, so it stays off until a real job
  shows the net effect.
- **First-touch memory cost:** the common cause behind slow writes, memory and process
  start-up in the microVM. Firecracker's `Transparent` huge pages
  ([mb5-thp](../benchmarks/microbench-mb5-thp.md), 2026-12-19) did not help: the 1 GiB
  write was 23 % faster, but touching new memory was 14 % slower and everything else was
  unchanged, so `VM_HUGEPAGES` stays `None` and no real job was run with it.
- **MicroVM memory gap:** about 1.1 GB above a container at peak; the cache trim
  (`VM_TRIM_MB`) stays opt-in until its run-time cost is measured with production idle.
- **Fully idle comparative benchmarks:** repeat the three-round micro-benchmark and a real
  job with P70's production runner idle throughout. The measurements so far ran under
  mixed production load.
- **QuorumGit integration:** run its disposable agent environments in microVM workers.
