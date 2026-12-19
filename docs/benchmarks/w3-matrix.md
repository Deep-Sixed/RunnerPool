# Benchmark w3-matrix: 3 workers, 3 jobs

**What ran.** OmniLink run 49859824752, workflow `runnerpool-bench`, profile `matrix`. The
autoscaler was capped at 3 workers, so all three jobs ran in parallel, each on its own
single-use runner.

**When.** Dispatched 2026-12-16 at 17:29:55 UTC; the last job finished at 18:15:03 UTC.

**Host.** P70, same configuration as the [baseline](w1-matrix.md).

**Conditions.** The production runner was busy for the whole run (memory above 1 GB in all
533 samples). No microVM or other RunnerPool test work ran in this window.

## Result

| | w1 (1 worker) | w2 (2 workers) | **w3 (3 workers)** |
|---|---|---|---|
| Conclusion | 3/3 success | 3/3 success | **3/3 success** |
| Wall time | 6,470 s (107.8 min) | 4,675 s (77.9 min) | **2,706 s (45.1 min)** |
| Against w1 | — | −28 % (1.38×) | **−58 % (2.39×)** |
| Against ideal (longest w1 job, 2,213 s) | — | | 22 % above ideal |

| Job | Runner (single-use) | Queue | Run time | w1 run time | Change |
|---|---|---|---|---|---|
| test (3.14, slot 3) | rp-w-123014-19255 | 23 s | 2,683 s (44.7 min) | 2,077 s | **+29 %** |
| test (3.12, slot 1) | rp-w-123016-528 | 25 s | 2,637 s (44.0 min) | 2,213 s | **+19 %** |
| test (3.13, slot 2) | rp-w-123018-21293 | 29 s | 2,592 s (43.2 min) | 2,132 s | **+22 %** |

Each job ran 19–29 % slower than alone, about the same per-job penalty as two jobs at once
(+16 to +26 % in w2). Because all three overlap fully, wall time falls to the length of the
slowest job.

## Worker lifecycle

| | |
|---|---|
| Container workers started | 3, all at dispatch (the autoscaler saw 3 queued jobs and added 3) |
| Provisioning | 7.3 s, 7.7 s, 9.8 s (mean 8.3 s; w1 4.9 s, w2 6.8 s) |
| Exits | 3 of 3 graceful (`result=success`, exit 0) |
| Cleanup | mean 0.11 s |
| Leftovers after the run | 0 worker containers, 0 registration files, 0 GitHub registrations |

## Host load (WSL VM, 5 s samples, benchmark window)

| Metric (mean / peak) | w1 | w2 (whole run) | **w3** |
|---|---|---|---|
| CPU busy, whole VM | 32.8 / 83.6 % | 43.4 / 91.8 % | **54.8 / 75.2 %** |
| Load (1 min) | 2.8 / 6.8 | 3.9 / 8.3 | 4.7 / 6.7 |
| RAM used | 4.9 / 5.5 GB | 4.7 / 6.0 GB | 5.0 / 5.5 GB |
| Swap used | 1 / 1 MB | 1 / 3 MB | 1 / 3 MB |
| Disk write | 2.6 / 160 MB/s | 5.4 / 264 MB/s | 4.8 / 183 MB/s |
| Test worker CPU (100 % = one core) | 93 / 197 % | 147 / 380 % | **278 / 387 %** |
| Test worker memory | 2.7 / 3.1 GB | 3.3 / 4.8 GB | **4.4 / 5.3 GB** |
| Production runner memory | 2.3 / 3.1 GB | 1.9 / 3.0 GB | 1.9 / 2.6 GB |

While all three ran (17:30:28–18:13:43), the test workers together averaged 285 % CPU,
about 0.95 of a core per job. That is the same as one job alone. The whole VM stayed at
55 % busy, so the 8 logical CPUs were not saturated.

## Thermals (Windows counters, 5 s samples, benchmark window)

| Metric | w1 | w2, two jobs at once | **w3** |
|---|---|---|---|
| CPU temperature, mean / max | 85.0 / 92.9 °C | 90.5 / 92.9 °C | **91.3 / 92.9 °C** |
| Samples ≥ 90 °C | 6 % | 64 % | **90 %** (486 of 537) |
| Samples ≥ 92 °C | | | 2 |
| Thermal throttling (`% Passive Limit` < 100) | none | none | **none** |
| Processor performance, mean / min | 118 / 94.9 % | 109.2 / 95.1 % | **108.3 / 97.3 %** |
| Processor utility, mean / max | 41.9 / 88.4 % | 61.8 / 95.6 % | 62.0 / 90.0 % |
| Power | AC | AC | AC |

## Reading

- **Three workers make the real 3-job workload 2.39× faster:** 45 minutes instead of
  108. This is the best result so far, and every job, exit and cleanup succeeded.
- **Each job pays roughly a fixed 20–25 % slowdown when sharing P70**, whether two or
  three run. The CPU is not saturated: each job uses about one core and the VM averaged
  55 % busy. So the slowdown is most likely lost turbo headroom (performance 108 % against
  118 % when cooler) plus hyper-threads, memory bandwidth and disk shared with the other
  jobs and the production runner.
- **Heat sits at a plateau, not a cliff.** Temperature held at 90–92 °C for 90 % of the
  run and never exceeded 92.9 °C, and Windows never applied passive throttling. P70's
  cooling holds 3 workers plus a production job, with nothing to spare.
- **Memory is not a limit:** the test workers peaked at 5.3 GB together, total use at
  5.5 GB, and swap stayed effectively unused.
- **Implications for 4 workers.** P70 has 4 physical cores and was already at its thermal
  plateau with three test jobs plus the production job. A fourth worker is likely to slow
  every job further rather than cut wall time much. The 4-job saturation run will show
  whether that is so.
