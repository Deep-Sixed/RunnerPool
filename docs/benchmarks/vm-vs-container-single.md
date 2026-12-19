# Benchmark vm1-single vs ct1-single: one real job, microVM vs container

**What ran.** The same OmniLink job, `test (3.12, slot 1)` from workflow `runnerpool-bench`
(profile `single`), run twice back to back on P70:

| | vm1-single | ct1-single |
|---|---|---|
| OmniLink run | 49978250538 | 49986103255 |
| Runner label | `runnerpool-vm` | `runnerpool-exp` |
| Worker | Firecracker microVM `rp-v-234608-27898` | rootless Podman container `rp-w-004441-28638` |
| Size | 3 vCPU, 5,120 MiB, 20 GiB scratch disk | 3 CPU, 5 GiB |
| Dispatched (UTC) | 2026-12-17 04:45:54 | 2026-12-17 05:44:30 |
| Job ran (UTC) | 04:46:26 → 05:28:47 | 05:44:48 → 06:19:39 |

Both workers were single-use JIT runners started by `runnerpool autoscale 1 … vm|container`.
The job definition, commit and Python version are identical.

**Not a clean measurement.** P70's production runner was busy for most of both windows. In
the VM window it ran `test (3.13)` from 04:45:11 to 05:18:17, and then `test (3.14)` from
05:18:18. In the container window it was still running that `test (3.14)` until 05:50:27,
then ran `test (3.13)` from 05:50:28 to 06:22:45. So one production job ran alongside the
whole of each run, and the load was comparable. There is one sample per backend, so
differences under about 10 % are noise.

## Result

| | microVM | container | earlier container runs, for reference |
|---|---|---|---|
| Conclusion | success, all steps | success, all steps | — |
| Queue (dispatch → job start) | 32 s | 18 s | 29–31 s |
| Provisioning (spawn → runner online) | 18.2 s | 7.1 s | 4.9–9.8 s |
| Job run time | **2,541 s (42.4 min)** | **2,091 s (34.9 min)** | 2,213 s (w1), 2,073 s alone (w2 phase B) |
| Wall time (dispatch → job done) | 2,571 s | 2,108 s | — |

Per-step times (seconds):

| Step | microVM | container | w1 container (3.12) |
|---|---|---|---|
| `setup-python` (download and unpack) | 34 | 23 | 17 |
| `pip install '.[test,browser]'` | 75 | 71 | 58 |
| `playwright install chromium` | 25 | 23 | 24 |
| `setup-node` | 19 | 16 | 11 |
| `pytest -q` | 2,361 | 1,934 | 2,078 |

**The microVM was 22 % slower on this job** (2,541 s vs 2,091 s), and the gap is almost all
in `pytest`: 2,361 s vs 1,934 s, also +22 %. Setup steps differ by only a few seconds each,
except `setup-python` (34 s vs 23 s). The container's 2,091 s matches the earlier container
runs (2,073–2,213 s), so the container result is not an outlier.

Likely causes. These were not measured separately:

- **Nested virtualisation.** WSL 2 is itself a Hyper-V VM, so Firecracker runs under nested
  KVM. Guest page faults and exits are more expensive than in a container, which runs on
  the WSL kernel directly. The test suite starts many short-lived processes, so it pays
  that cost often.
- **Disk path.** The guest's root is an overlay whose upper layer is a scratch ext4 image.
  That image is a file inside the WSL disk, which is in turn a VHDX on Windows. Every write
  goes through virtio-blk and two filesystems.

The micro-benchmark [microbench-mb2](microbench-mb2.md) separated these afterwards. CPU
work runs at the same speed. The microVM pays for first-touch memory (about 3×), process
start-up (about 1.5×) and fsync-heavy writes (4–7×).

**The microVM also held about 3 GB more host memory** (mean 7.5 GB vs 4.4 GB used in WSL).
Firecracker does not hand guest memory back to the host once the guest has touched it, for
example for page cache. With 5 GiB per VM and the 12 GiB pool cap, two VMs nearly fill the
pool. A balloon device, or smaller VMs, would fix this. Both are follow-ups.

## Host (WSL VM, 5 s samples)

| metric | microVM mean / peak | container mean / peak |
|---|---|---|
| CPU busy % | 29.9 / 80.3 | 28.0 / 60.3 |
| load1 | 2.5 / 6.5 | 2.2 / 3.9 |
| memory used MB | 7,532 / 9,030 | 4,419 / 4,875 |
| swap used MB | 147 / 170 | 155 / 157 |
| disk write kB/s | 1,403 / 76,677 | 2,140 / 116,464 |
| CPU temperature °C (Windows) | 81.5 / 91.9 | 80.6 / 91.9 |
| throttled samples | 0 of 677 | 0 of 501 |

The sampler's `pool_*` columns read the container pool's cgroup (`user@2002.service`), so
in the microVM run they show only the idle Podman user session. The microVM's CPU and
memory appear in the host totals, not in `pool_*`. Sampling the `runnerpool-vm` cgroup is a
follow-up.

## Lifecycle and cleanup

| | microVM | container |
|---|---|---|
| JIT config on the host | secret drive shredded 12.4 s after start | env file deleted once the container exists (a few seconds) |
| JIT config inside the worker | written by the runner to files in its own directory, readable by the job (same in both; see below) | same |
| Runner exit | `listener exit=0`, guest powered off after 2,558.6 s | `exited/0` (graceful), cleanup 0.10 s |
| Teardown | jail, cgroup, netns removed (`cleanup jail=0 cgroup=0`) | container removed by `--rm`, env file already gone (`container=no envfile=no`) |
| Leftovers after `runnerpool-bench stop` | 0 processes, jails, cgroups, JIT files, units, registrations | 0 containers, registration files, units, registrations |

## What this means

- **Both backends run a real OmniLink CI job end to end**, with single-use JIT runners,
  graceful exit and no leftovers.
- **Containers are faster and lighter**: 18–22 % shorter job, provisioning in 7 s instead
  of 13–18 s, and a 3.2 GB peak against the microVM's full 5.2 GB (see the follow-up
  below).
- **MicroVMs give the stronger boundary.** The job runs on its own guest kernel, behind
  Firecracker's jailer and seccomp, rather than on the shared WSL kernel.
- **Credential handling is the same.** Both backends keep the runner credential off the
  host within seconds. Inside the worker, the job can read it in both. The GitHub runner
  (v2.339.0, `Runner.Listener/Runner.cs`) decodes the JIT config at start and writes the
  runner's settings and credentials, including its private RSA key, to files in its own
  directory. Job steps run as the same user, so they can read them. RunnerPool cannot
  change this. It limits what the credential is worth instead: it belongs to one
  single-use runner with one label, and that runner's registration is deleted when the
  worker is destroyed. See [ADR 0001](../adr/0001-worker-isolation-backend.md).
- For **trusted jobs** (OmniLink's own branches), containers are the better fit on P70.
- For **untrusted public pull requests**, only the microVM is a candidate. It is not yet
  validated for that use: [ADR 0001](../adr/0001-worker-isolation-backend.md)
  (accepted 2026-12-19) names it as the backend for untrusted work, but untrusted pull
  requests stay on GitHub-hosted runners until the owner decides to move them.

## Follow-up: vm2-balloon, the same job with the balloon on (2026-12-17)

OmniLink run 50009929900, the same `test (3.12, slot 1)` job, on microVM
`rp-v-032546-16916` (3 vCPU, 5,120 MiB). The balloon with free page reporting was on, and
the cache trim was off. The job ran from 08:26:00 to 09:07:05 UTC. **The production
runner was idle for the whole job**, unlike in the two runs above. Its last job ended at
08:19:36.

All three columns are single runs:

| | vm1-single (no balloon) | **vm2-balloon** | ct1-single (container) |
|---|---|---|---|
| Result | success | **success** | success |
| Provisioning | 18.2 s | **13.3 s** | 7.1 s |
| Job run time | 2,541 s | **2,465 s** | 2,091 s |
| `pytest` | 2,361 s | **2,312 s** | 1,934 s |
| `setup-python` / `pip install` | 34 / 75 s | **22 / 69 s** | 23 / 71 s |
| Worker memory, mean / peak | not sampled | **4,255 / 5,243 MB** (VM cgroup) | 2,505 / 3,211 MB (pool cgroup) |
| Production runner | busy | **idle** | busy |
| Leftovers | 0 | **0** | 0 |

- **Run time.** 3 % faster than vm1-single, with the production runner idle instead of
  busy, so the balloon neither helped nor hurt measurably. It is still 18 % slower than
  the container, which ran with production busy.
- **The balloon does not lower memory during a real job.** The VM reached its full size,
  about 5.2 GB, within the first 5 minutes and stayed at 4.8–5.1 GB until the end
  (5-minute means 5,082, 4,932, 4,795 and 4,748 MB). The guest kernel keeps free memory
  as page cache, and free page reporting returns only pages the guest considers free. The
  container worker never went above 3.2 GB, which is roughly the job's real working set.
- **So the levers are the cache trim (`RP_VM_TRIM_MB`) and VM size.** A trim of 1–2 GB, or
  a 4 GiB VM, should bring the microVM close to the container's 3.2 GB peak. Both need a
  real job to confirm that the run time does not suffer.
- Host-wide `mem_used_mb` is not comparable between runs: its mean was 8,585 MB here
  against 7,532 MB in vm1-single. It also counts swap, the idle Podman pool, the
  production runner and other WSL activity, which differed between the runs. The new
  `vm_mem_mb` column measures the VM itself.

## Follow-up: vm3-trim, the same job with the cache trim on (2026-12-17)

OmniLink run 50062049710, the same `test (3.12, slot 1)` job, on microVM
`rp-v-081824-14982` (3 vCPU, 5,120 MiB). The balloon was on, and the guest dropped its
clean page cache every 30 s once it exceeded 1,024 MiB (`VM_TRIM_MB=1024`). The job ran
from 13:18:44 to 14:05:08 UTC. **The production runner was busy for about 30 of its 46
minutes**: `test (3.12)` from 13:11:28 to 13:46:06, then again from 14:02:42.

All four columns are single runs:

| | vm2-balloon | **vm3-trim** | vm1-single | ct1-single (container) |
|---|---|---|---|---|
| Production runner | idle | **busy ~65 %** | busy | busy |
| Job run time | 2,465 s | **2,784 s** | 2,541 s | 2,091 s |
| `pytest` | 2,312 s | **2,552 s** | 2,361 s | 1,934 s |
| `setup-python` / `pip` / `playwright` / `setup-node` | 22 / 69 / 25 / 14 s | **46 / 89 / 32 / 27 s** | 34 / 75 / 25 / 19 s | 23 / 71 / 23 / 16 s |
| Worker memory, mean / peak | 4,255 / 5,243 MB | **3,610 / 4,054 MB** | not sampled | 2,505 / 3,211 MB |
| Provisioning | 13.3 s | **21.0 s** | 18.2 s | 7.1 s |
| Leftovers | 0 | **0** | 0 | 0 |

**Memory: the trim works, but only partly.**
- The peak fell by 1.2 GB (5,243 → 4,054 MB) and the mean by 0.65 GB.
- In 10-minute steps, the VM stayed at 3.7–3.9 GB instead of 4.8–5.1 GB.
- That is still about 0.8 GB above the container's peak. The rest is the job's own
  memory, plus up to 1 GiB of cache the trim allows, plus whatever builds up in 30 s.

**Run time: inconclusive.**
- The job took 13 % longer than vm2-balloon, but the production runner was busy for most
  of it.
- The setup steps were all much slower too, and they run in the first minutes, before the
  guest cache can have reached 1 GiB. So host load explains much of the difference.
- One run cannot separate load from the cost of re-reading dropped files.

**Next:**
- **A 4 GiB VM** (`VM_MEM=4096`). It caps memory directly, and the job's working set fits
  in the container's 3.2 GB peak.
- **One idle run** to settle the trim's run-time cost.

The trim stays opt-in: `VM_TRIM_MB` defaults to 0.

## Follow-up: vm4-4gib, the same job in a 4 GiB microVM (2026-12-17)

OmniLink run 50085174593, the same `test (3.12, slot 1)` job, on microVM
`rp-v-101223-8833` (3 vCPU, **4,096 MiB**; balloon on, trim off). The job ran from
15:12:38 to 15:54:15 UTC. **The production runner was busy for the whole job**: `test
(3.13)` until about 15:28:58, then another `test (3.13)` from 15:28:59.

All columns are single runs:

| | **vm4-4gib** | vm3-trim | vm2-balloon | ct1-single (container) |
|---|---|---|---|---|
| VM size, settings | **4 GiB, balloon** | 5 GiB, balloon + trim 1 GiB | 5 GiB, balloon | 5 GiB limit |
| Production runner | **busy 100 %** | busy ~65 % | idle | busy |
| Job run time | **2,497 s** | 2,784 s | 2,465 s | 2,091 s |
| `pytest` | **2,333 s** | 2,552 s | 2,312 s | 1,934 s |
| Worker memory, mean / peak | **3,717 / 4,344 MB** | 3,610 / 4,054 MB | 4,255 / 5,243 MB | 2,505 / 3,211 MB |
| Out-of-memory events in the guest | **0** | 0 | 0 | 0 |
| Provisioning | **16.0 s** | 21.0 s | 13.3 s | 7.1 s |
| Leftovers | **0** | 0 | 0 | 0 |

- **4 GiB is enough.** The suite passed with no out-of-memory events. The run time matches
  the 5 GiB balloon run, which had an idle production runner, even though production was
  busy throughout this one.
- **It caps memory predictably.** The VM settles at its size plus Firecracker's overhead,
  about 4.26 GB. The peak is 0.9 GB below the 5 GiB runs, and the mean is the same as with
  the trim, without the trim's re-reads.
- **It is still about 1.1 GB above the container's peak** (3.2 GB). A container is only
  charged for what the job uses. A VM is charged for whatever its guest fills.
- **Pool fit:** at 12 GiB, two 4 GiB VMs (about 8.7 GB) fit with room to spare. Three
  would not, so `VM_MAX=2` stays.
- **Default changed:** `VM_MEM` is now 4096. The trim stays opt-in. Combining 4 GiB with
  a trim, or trying 3 GiB, are possible next steps but not needed now.
