# Benchmark w1-matrix: 1 worker, 3 jobs (baseline)

**What ran.** OmniLink run 49791493848, workflow `runnerpool-bench`, profile `matrix`
(Python 3.13, 3.12 and 3.14). The autoscaler was capped at 1 worker, so the three jobs ran
one after another, each on a fresh single-use runner.

**When.** Dispatched 2026-12-16 at 12:00:09 UTC; the last job finished at 13:48:07 UTC.

**Host.** P70: i7-6820HQ, 4 cores / 8 threads, 32 GB RAM. The WSL VM was capped at 18 GB,
8 CPUs and 8 GB swap. Each worker was limited to 3 CPUs and 5 GiB, and all workers together
to 6 CPUs and 12 GiB.

**Not a clean measurement.** The production runner on the same machine was running
production CI jobs for the whole benchmark (its memory stayed above 1 GB in all 1,279
samples). A 16-second microVM probe also ran at 12:15:53. This baseline is "P70 under
realistic load", not an idle-host number.

## Result

| | |
|---|---|
| Conclusion | **3/3 jobs succeeded** |
| Wall time (dispatch → last job done) | **6,470 s (1 h 47 m 50 s)** |
| Sum of job run times | 6,422 s; the jobs ran one after another |
| Time between jobs | **12 s** and **11 s** (job finished → next job started on a new runner) |

| Job | Runner (single-use) | Queue time | Run time | Conclusion |
|---|---|---|---|---|
| test (3.13, slot 2) | rp-w-070036-15603 | 25 s | 2,132 s (35.5 min) | success |
| test (3.12, slot 1) | rp-w-073620-1638 | 2,169 s | 2,213 s (36.9 min) | success |
| test (3.14, slot 3) | rp-w-081324-113 | 4,393 s | 2,077 s (34.6 min) | success |

Queue time counts from the job's creation. With 1 worker, job *n* waits for jobs 1 to *n*−1.

## Worker lifecycle

| | |
|---|---|
| Workers started | 3, one per job; the autoscaler started each replacement when a job was queued |
| Provisioning (request → online on GitHub) | mean **4.9 s**, max 5.1 s |
| Exits | 3 of 3 graceful (`result=success`, exit 0); none forced |
| Cleanup (exit → container gone, checked) | mean **0.11 s** |
| Leftovers after the run | 0 worker containers, 0 registration files, 0 GitHub registrations |

## Host load (WSL VM, 5 s samples, benchmark window)

| Metric | Mean | Peak |
|---|---|---|
| CPU busy, whole VM | 32.8 % | 83.6 % |
| Load (1 min) | 2.8 | 6.8 |
| RAM used | 4.9 GB | 5.5 GB |
| RAM available | 13.1 GB | 13.5 GB |
| Swap used | 1 MB | 1 MB |
| Disk read | 0.25 MB/s | 56 MB/s |
| Disk write | 2.6 MB/s | 164 MB/s |
| Test worker CPU (100 % = one core) | 93 % | 197 % |
| Test worker memory | 2.7 GB | 3.1 GB |
| Production runner memory | 2.3 GB | 3.1 GB |

| Job | VM CPU mean / peak | Worker CPU mean | Worker memory peak |
|---|---|---|---|
| 3.13 | 33.2 % / 78.7 % | 94.8 % | 3.0 GB |
| 3.12 | 35.3 % / 83.6 % | 93.2 % | 3.0 GB |
| 3.14 | 29.8 % / 62.0 % | 93.8 % | 3.1 GB |

## Thermals (Windows counters, 5 s samples, benchmark window)

| Metric | Value |
|---|---|
| CPU temperature | mean **85.0 °C**, max **92.9 °C** |
| Samples ≥ 85 °C / ≥ 90 °C | 587 / 78 (of 1,285) |
| Thermal throttling (`% Passive Limit` < 100) | **none** |
| Processor performance | mean 118 % (turbo), min 94.9 % (22 samples below 100 %) |
| Processor utility | mean 41.9 %, max 88.4 % |
| Power | on AC throughout |

## Reading

- **The full lifecycle works on the real workload.** Each job got a fresh, isolated runner
  that provisioned in about 5 s, ran the complete OmniLink suite (browser, interop and
  sandbox tests required), exited gracefully and left nothing behind. The 11–12 s between
  jobs is almost all GitHub's assignment latency plus the autoscaler's 10 s poll.
- **One job averages about one core.** Peaks reach two cores, and memory peaks at about
  3.1 GB, well inside the 3 CPU / 5 GiB per-worker limit.
- **P70 is already warm under this load.** It averaged 85 °C and peaked at 92.9 °C with
  one test job plus one production job, but it never throttled. Temperature is the
  resource to watch at 2–4 workers.
- **Memory and swap are not a constraint at this level.** About 13 GB stayed available
  and swap went unused.

## Notes on method

- The samplers ran past the end of the benchmark. These tables use only the window from
  dispatch to the last job's completion; the full files are kept on the host.
- `Processor Frequency` reads the nominal 2,712 MHz throughout, so throttling is judged
  from `% Passive Limit` and `% Processor Performance`.
- Tooling found while running: the stop wrapper aborted when the autoscaler had already
  exited after its idle timeout. This is fixed in commit a3be34d.
