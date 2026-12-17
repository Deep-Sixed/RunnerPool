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
- **Containers are faster and lighter**: 22 % shorter job, provisioning in 7 s instead of
  18 s, and about 3 GB less host memory.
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
  validated for that use: see the open items in
  [ADR 0001](../adr/0001-worker-isolation-backend.md).
