# Benchmark w2-matrix: 2 workers, 3 jobs

**What ran.** OmniLink run 49841461482, workflow `runnerpool-bench`, profile `matrix`. The
autoscaler was capped at 2 workers, so two jobs ran in parallel (phase A) and the third ran
alone on a replacement runner (phase B).

**When.** Dispatched 2026-12-16 at 16:06:12 UTC; the last job finished at 17:24:08 UTC.

**Host.** P70, same configuration as the [baseline](w1-matrix.md).

**Not a clean measurement:**

- The production runner was busy for the whole run (production-runner memory above 1 GB
  in all 922 samples).
- MicroVM prototype work ran during phase A: a two-VM network test (16:08:47–16:09:08), a
  capability probe (16:18:07–16:18:13), two runner-image builds and test boots at idle
  CPU/I/O priority (16:23:03–16:27:26, about 1.2 GB exported twice), and microVM lifecycle
  tests with 1-vCPU, 1 GiB VMs (16:35–16:44). They may have added a little to phase A's
  job times. Their I/O shows up in phase A's disk peaks.

## Result

| | w1 (1 worker) | **w2 (2 workers)** | Change |
|---|---|---|---|
| Conclusion | 3/3 success | **3/3 success** | |
| Wall time (dispatch → last job done) | 6,470 s (107.8 min) | **4,675 s (77.9 min)** | **−28 % (1.38× faster)** |
| Ideal for 2 workers, using w1's run times | — | about 4,350 s | actual is 7 % above ideal |

| Job | Phase | Runner (single-use) | Queue | Run time | w1 run time | Change |
|---|---|---|---|---|---|---|
| test (3.12, slot 1) | A (2 in parallel) | rp-w-110635-21289 | 29 s | 2,560 s (42.7 min) | 2,213 s | **+16 %** |
| test (3.14, slot 3) | A (2 in parallel) | rp-w-110636-20689 | 31 s | 2,615 s (43.6 min) | 2,077 s | **+26 %** |
| test (3.13, slot 2) | B (alone) | rp-w-114930-23490 | 2,601 s | 2,073 s (34.6 min) | 2,132 s | −3 % |

Two jobs at once each run **16–26 % slower** than alone: they share P70's 4 cores with
each other and with the production job. Running alone (phase B), a job runs at baseline
speed.

## Worker lifecycle

| | |
|---|---|
| Container workers started | 3 (2 at dispatch; 1 replacement 8 s after the first job finished) |
| Provisioning | 6.4 s, 8.0 s, 6.1 s (mean 6.8 s; w1: 4.9 s) |
| Exits | 3 of 3 graceful (`result=success`, exit 0) |
| Cleanup | mean 0.11 s |
| Leftovers after the run | 0 worker containers, 0 registration files, 0 GitHub registrations |
| Job finished → next job started | 13 s (16:49:22 → 16:49:35) |

The controller's own report counted 7 provisioning events (mean 14.2 s). That includes the
microVM test workers that were started during this window, so the container figures above
come from the three w2 workers only.

## Host load (WSL VM, 5 s samples)

| Metric (mean / peak) | Whole run | Phase A (2 jobs) | Phase B (1 job) | w1 |
|---|---|---|---|---|
| CPU busy | 43.4 / 91.8 % | **54.0 / 91.8 %** | 30.3 / 46.9 % | 32.8 / 83.6 % |
| Load (1 min) | 3.9 / 8.3 | 5.2 / 8.3 | 2.3 / 4.1 | 2.8 / 6.8 |
| RAM used | 4.7 / 6.0 GB | 5.0 / 6.0 GB | 4.3 / 4.9 GB | 4.9 / 5.5 GB |
| Swap used | 1 / 3 MB | 1 / 3 MB | 1 / 1 MB | 1 / 1 MB |
| Disk write | 5.4 / 264 MB/s | 7.2 / 264 MB/s* | 2.6 / 130 MB/s | 2.6 / 160 MB/s |
| Test worker CPU (100 % = one core) | 147 / 380 % | 192 / 380 % | 93 / 202 % | 93 / 197 % |
| Test worker memory | 3.3 / 4.8 GB | 3.5 / 4.8 GB | 3.2 / 3.5 GB | 2.7 / 3.1 GB |
| Production runner memory | 1.9 / 3.0 GB | 1.8 / 2.8 GB | 2.0 / 2.7 GB | 2.3 / 3.1 GB |

\* Phase A's disk figures include the microVM image builds. In a stretch of phase A with
no microVM work (16:28–16:34:50), disk writes averaged 0.4 MB/s, CPU 44.5 % and test
worker CPU 189 %.

## Thermals (Windows counters, 5 s samples)

| Metric | Whole run | Phase A (2 jobs) | Phase B (1 job) | w1 |
|---|---|---|---|---|
| CPU temperature, mean / max | 87.9 / 92.9 °C | **90.5 / 92.9 °C** | 84.8 / 91.9 °C | 85.0 / 92.9 °C |
| Samples ≥ 90 °C | 329 of 927 | **324 of 507 (64 %)** | 5 of 411 | 78 of 1,285 (6 %) |
| Thermal throttling (`% Passive Limit` < 100) | **none** | none | none | none |
| Processor performance, mean / min | 113.7 / 95.1 % | 109.2 / 95.1 % | 119.2 / 99.2 % | 118 / 94.9 % |
| Processor utility, mean / max | 51.2 / 95.6 % | 61.8 / 95.6 % | 38.2 / 62.6 % | 41.9 / 88.4 % |
| Power | on AC throughout | | | |

## Reading

- **Two workers save 28 % of wall time on the real workload,** close to the ideal for this
  job mix. The 16–26 % slowdown per job is the price of sharing 4 cores. It does not
  cancel the gain from running in parallel.
- **Heat is now the limiting resource.** With two test jobs plus a production job, P70
  spent 64 % of phase A at or above 90 °C, against 6 % in the baseline. It still did not
  throttle, but turbo headroom shrank (mean performance 109 % against 118–119 % when
  cooler). A third worker will push this further.
- **Memory is still far from a limit.** The peak was 6.0 GB used, 4.8 GB for the test
  workers together, and swap stayed effectively unused.
- **The lifecycle held up at two workers:** 3 of 3 graceful exits, cleanup in about
  0.1 s, nothing left behind, and a replacement running within 13 s.
