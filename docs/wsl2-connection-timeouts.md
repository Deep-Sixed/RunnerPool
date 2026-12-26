# WSL 2 hosts: connection timeouts from fragmented memory

Found and fixed on P70, 2026-12-25. It affects a host whose workers run inside WSL 2, and only
new connections from Windows into WSL. No CI job is known to have failed from it.

## Symptom

A `wsl.exe -d <distro> ...` command sometimes hangs for about 30 seconds and fails with
`Wsl/Service/WSAETIMEDOUT`. Retrying usually works. The kernel log shows, in this order:

```
kworker/0:1: page allocation failure: order:7, mode:0xdc0(GFP_KERNEL|__GFP_ZERO)
WSL (... - Relay) ERROR: UtilAcceptVsock:281: accept4 failed 110
```

To count both:

```bash
journalctl -k --no-pager | grep -cE 'page allocation failure|accept4 failed'
```

## Cause

Each new connection from Windows needs one contiguous 512 KiB block of kernel memory (order 7;
the call path is `hvs_probe`, `vmbus_open`, `vmbus_alloc_ring`). P70 had about 9 GB available, but
mostly as page cache and small fragments. When no block that size could be found, the connection
failed. It is not a shortage of memory: the kernel's out-of-memory killer never ran.

All of the first 22 failures had this call path, and each of the 7 timeouts logged by then came
within 60 seconds of one. Ten of the 22 came before OmniLink's local worker existed. Ten of the
other 12 came while one was running, so its load probably adds to the problem. That is a
correlation, not a proof: there were also more connections at those times.

## Fix

Keep more memory free, and compact it earlier in the background. In the CI distro,
`/etc/sysctl.d/60-wsl-contiguous-memory.conf`:

```
vm.min_free_kbytes = 262144
vm.compaction_proactiveness = 50
```

The defaults on P70 were 45056 and 20. Apply the file without resetting other settings:

```bash
/usr/lib/systemd/systemd-sysctl /etc/sysctl.d/60-wsl-contiguous-memory.conf
```

Every WSL 2 distro on a machine shares one kernel, so this changes all of them. It holds back
about 210 MiB more memory. No process is added.

To undo it, delete the file and restore the defaults:

```bash
sysctl -w vm.min_free_kbytes=45056 vm.compaction_proactiveness=20
```

## Measurements

All with real CI jobs running on the host. The values were applied at 13:24 UTC.

| | Defaults | New values |
|---|---|---|
| 40 connections in a row | not finished in 58 s: 2 allocation failures, 2 timeouts | 40 of 40, three times; about 0.2 s each |
| Allocation failures in CI use | 14 in 7.6 h, 2 of them from the test above | 0 in 3 h |
| Timeouts in CI use | 9 in 7.6 h, 2 of them from the test above | 0 in 3 h |
| Samples with no free 512 KiB block in zone Normal, apart from one reserved block | 40 of 40 | 6 of 40 after one minute; 0 of 40 after 3 h |
| `kcompactd` CPU over 20 s | none measurable | none measurable |

Job times did not get worse ([table](../README.md#omnilinks-test-local-on-p70)).

## Limits

- One host, one day, three hours of CI. The values were chosen by judgement, not tuned.
- Swap in use rose from 2.2 to 3.0 GB in those three hours. The cause is not known; 9.5 GB was
  still available.
- The values were first set by hand, and a WSL restart later that day dropped them. The file was
  added on 2026-12-26. After P70 was restarted that day, both values were in effect: systemd had
  loaded the file 12 seconds after WSL started.
