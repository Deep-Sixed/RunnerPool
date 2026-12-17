# Benchmark w4-saturation: 4 workers, 4 jobs

**What ran.** OmniLink run 49954073778, workflow `runnerpool-bench`, profile `saturation`:
Python 3.12, 3.13, 3.14 and 3.13 again. The autoscaler was capped at 4, so all four ran in
parallel, each on its own single-use runner.

**When.** Dispatched 2026-12-17 at 01:50:08 UTC; the last job finished at 02:40:07 UTC.

**Host.** P70, same configuration as the [baseline](w1-matrix.md). The four workers share
the 6 CPU / 12 GiB cap on `user@2002`.

**Conditions.** The production runner was busy in 569 of 589 samples, even at night,
because its backlog was still draining. No microVM or other test load ran in this window.

## Result

| | w1 (1 worker) | w2 (2) | w3 (3) | **w4 (4)** |
|---|---|---|---|---|
| Jobs | 3 | 3 | 3 | **4** |
| Conclusion | 3/3 | 3/3 | 3/3 | **4/4 success** |
| Wall time | 6,470 s | 4,675 s | 2,706 s | **2,999 s (50.0 min)** |
| Throughput (jobs/hour) | 1.67 | 2.31 | 3.99 | **4.80** (+20 % over w3) |
| Per-job slowdown vs alone | — | +16 to +26 % | +19 to +29 % | **+34 to +44 %** |

| Job | Runner (single-use) | Queue | Run time | Alone (w1) | Change |
|---|---|---|---|---|---|
| test (3.14, slot 3) | rp-w-205020-6204 | 16 s | 2,981 s (49.7 min) | 2,077 s | **+44 %** |
| test (3.12, slot 1) | rp-w-205025-14634 | 22 s | 2,975 s (49.6 min) | 2,213 s | **+34 %** |
| test (3.13, slot 2) | rp-w-205024-1029 | 20 s | 2,924 s (48.7 min) | 2,132 s | **+37 %** |
| test (3.13, slot 4) | rp-w-205022-20110 | 18 s | 2,894 s (48.2 min) | 2,132 s | **+36 %** |

## Worker lifecycle

| | |
|---|---|
| Container workers started | 4, all at dispatch |
| Provisioning | 7.3, 8.0, 6.5, 7.3 s (mean 7.3 s) |
| Exits | 4 of 4 graceful (`result=success`, exit 0) |
| Cleanup | mean 0.12 s |
| Leftovers after the run | 0 worker containers, 0 registration files, 0 GitHub registrations |

## Host load (WSL VM, 5 s samples, benchmark window)

| Metric (mean / peak) | w3 | **w4** |
|---|---|---|
| CPU busy, whole VM | 54.8 / 75.2 % | **67.3 / 95.9 %** |
| Load (1 min) | 4.7 / 6.7 | **6.3 / 12.2** |
| RAM used | 5.0 / 5.5 GB | 5.6 / 6.2 GB |
| RAM available, minimum | | 11.8 GB |
| Swap used | 1 / 3 MB | **55 / 82 MB** |
| Disk write | 4.8 / 183 MB/s | 5.4 / 331 MB/s |
| Test worker CPU (100 % = one core) | 278 / 387 % | **370 / 536 %** |
| Test worker memory | 4.4 / 5.3 GB | 4.4 / 4.9 GB |
| Production runner memory | 1.9 / 2.6 GB | 1.4 / 2.0 GB |

**The shared 6-CPU cap was effectively not a limit.** The test workers peaked at 536 % of
600 %, and `cpu.stat` on `user@2002` recorded 5 throttling events totalling 14 ms over the
whole run.

## Thermals (Windows counters, 5 s samples, benchmark window)

| Metric | w3 | **w4** |
|---|---|---|
| CPU temperature, mean / max | 91.3 / 92.9 °C | **91.5 / 92.9 °C** |
| Samples ≥ 90 °C | 90 % | **96 %** (572 of 594) |
| Samples ≥ 92 °C | 2 | 19 |
| Thermal throttling (`% Passive Limit` < 100) | none | **none** |
| Processor performance, mean / min | 108.3 / 97.3 % | **105.2 / 96.1 %** (40 samples below 100 %) |
| Processor utility, mean / max | 62.0 / 90.0 % | **73.5 / 97.0 %** |
| Power | AC | AC |

## Reading

- **P70 sustains 4 parallel jobs reliably:** 4 of 4 succeeded, with graceful exits, no
  leftovers, no throttling and no memory pressure.
- **Each job paid more for it:** +34 to +44 % against +19 to +29 % at three workers. With
  4 physical cores, 4 test jobs plus a production job means hyper-threads share cores,
  and turbo headroom shrinks further (mean performance 105 %).
- **Throughput still rose,** but less than the extra worker would suggest: 4.80 jobs/hour
  against 3.99, +20 % for one more worker (+33 % capacity).
- **Heat sits on the same plateau:** 90–93 °C for 96 % of the run, never above 92.9 °C,
  and Windows still never throttled. Cooling holds, with no margin left.

## Effect on the production runner on the same host

The production runner (`p70-omnilink`) shares P70. Its job durations from the Actions API,
2026-12-16/17 (the runner on the other machine is shown for comparison):

| Window | `p70-omnilink` job durations | Other machine's runner |
|---|---|---|
| No RunnerPool benchmark running | 28–36 min | 28–38 min |
| During w2/w3 (2–3 test workers) | 35–40 min | 28–33 min |
| **During w4 (4 test workers)** | **45 min: hit `ci.yml`'s `timeout-minutes: 45` and was cancelled** | 30 min (success) |

The cancelled job was OmniLink#82's own `test (3.13)` (run 49954502000, 01:53–02:38). So
**four test workers on P70 pushed a production job past its timeout**. Two or three test
workers stretched production jobs by about 4–9 minutes, inside the limit.

## Recommended default concurrency for P70

**While the production runner shares P70: default 2 test workers, maximum 3. Never 4.**
**If P70's production runner becomes a RunnerPool bank (one shared limit): 3 workers in
total by default, 4 only for backlogs.**

- **3 in one shared pool:** it matches OmniLink's 3-job matrix, so a pull request's
  whole matrix finishes in about the time of one slowed job (45 min instead of 108). Each
  job is only about 25 % slower than alone, and P70 stays below its throttling point.
- **Side by side with the separate production runner,** P70 already runs one more job
  than RunnerPool counts. 2–3 test workers kept production jobs within their timeout;
  4 did not. The safest default there is 2, with 3 allowed.
- **Up to 4 when a backlog spans several runs:** for example several pull requests, or
  more repositories once RunnerPool serves them. It adds about 20 % throughput, but every
  job then takes about 40 % longer, which is worse for a single pull request's latency.
- **2, or fewer, on battery or when hot:** the battery and thermal policy remains the
  owner's decision. The Windows sampler already reports AC or battery and temperature, so
  the controller could adjust automatically. That is not built yet.
- **Production runner:** these numbers include it running on P70 at the same time. The
  clean fix is to move it into RunnerPool as a bank under one shared limit, which also
  solves the drain problem from Phase 1A.
