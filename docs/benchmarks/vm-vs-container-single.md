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
| Job ran (UTC) | 04:46:26 → 05:28:47 | 05:44:48 → CT_END |

Both workers were single-use JIT runners started by `runnerpool autoscale 1 … vm|container`.
The job definition, commit and Python version are identical.

**Not a clean measurement.** P70's production runner was busy for most of both windows. In
the VM window it ran `test (3.13)` from 04:45:11 to 05:18:17, and then `test (3.14)` from
05:18:18. CT_PROD. One sample per backend, so differences under about 10 % are noise.

## Result

| | microVM | container | earlier container runs, for reference |
|---|---|---|---|
| Conclusion | success, all steps | CT_CONCLUSION | — |
| Queue (dispatch → job start) | 30 s | CT_QUEUE | 29–31 s |
| Provisioning (spawn → runner online) | 18.2 s | CT_PROV | 4.9–9.8 s |
| Job run time | **2,541 s (42.4 min)** | **CT_RUN** | 2,213 s (w1), 2,073 s alone (w2 phase B) |
| Wall time (dispatch → job done) | 2,571 s | CT_WALL | — |

Per-step times (seconds):

| Step | microVM | container | w1 container (3.12) |
|---|---|---|---|
| `setup-python` (download and unpack) | 34 | CT_S3 | 17 |
| `pip install '.[test,browser]'` | 75 | CT_S5 | 58 |
| `playwright install chromium` | 25 | CT_S7 | 24 |
| `setup-node` | 19 | CT_S8 | 11 |
| `pytest -q` | 2,361 | CT_S14 | 2,078 |

CT_DISCUSSION

## Host (WSL VM, 5 s samples)

| metric | microVM mean / peak | container mean / peak |
|---|---|---|
| CPU busy % | 29.9 / 80.3 | CT_CPU |
| load1 | 2.5 / 6.5 | CT_LOAD |
| memory used MB | 7,532 / 9,030 | CT_MEM |
| swap used MB | 147 / 170 | CT_SWAP |
| disk write kB/s | 1,403 / 76,677 | CT_DISKW |
| CPU temperature °C (Windows) | 81.5 / 91.9 | CT_TEMP |
| throttled samples | 0 of 677 | CT_THROT |

The sampler's `pool_*` columns read the container pool's cgroup (`user@2002.service`), so
in the microVM run they show only the idle Podman user session. The microVM's CPU and
memory appear in the host totals, not in `pool_*`. Sampling the `runnerpool-vm` cgroup is a
follow-up.

## Lifecycle and cleanup

| | microVM | container |
|---|---|---|
| Secret (JIT config) lifetime inside the worker | secret drive shredded on the host 12.4 s after start | host env file deleted once the container exists; the value stays in the container's process environment for the job's lifetime |
| Runner exit | `listener exit=0`, guest powered off after 2,558.6 s | CT_EXIT |
| Teardown | jail, cgroup, netns removed (`cleanup jail=0 cgroup=0`) | CT_CLEANUP |
| Leftovers after `runnerpool-bench stop` | 0 processes, jails, cgroups, JIT files, units, registrations | CT_LEFT |
