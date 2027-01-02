# Small shared host

A profile for a small Linux server that also does other work: one light container worker (1 CPU,
1 GiB) and Colab workers, under the same `runnerpoold` and launcher as everywhere else. It adds no
process beyond those and opens no port. It is the profile for hosts without KVM: microVM workers
are not part of it.

Use [`../setup-host.sh`](../setup-host.sh) instead for the WSL host with microVMs. The two are not
meant for the same machine.

## What `setup.sh` does

| Step | Result |
|---|---|
| `setup.sh check host.conf` | Reports conflicts: uid/gid 2002, overlapping subordinate IDs, disk, cgroup v2, a firewall service that flushes every table. Changes nothing. |
| `setup.sh install host.conf RUNNERPOOLD` | Runs the check, then installs. The controller is left disabled and stopped. Writes no credentials. |
| `setup.sh verify` | Runs the light image once with the launcher's isolation options: limits, no capabilities, no user namespaces, GitHub reachable, this host not reachable. |

Copy [`host.conf.example`](host.conf.example), and set at least `SUBID_START` (a range nobody in
`/etc/subuid` has) and `DENY_CIDRS` (the provider's own subnet). Build the controller on a system
whose glibc is no newer than the host's.

Installed: Podman, crun, slirp4netns, uidmap and catatonit from the distribution; the account
`rp-worker` (uid 2002, no login) with a size-limited home; a seccomp profile made from the
distribution's default by [`seccomp.jq`](seccomp.jq); an nftables table of its own; the units and
drop-ins in this directory; `/usr/local/sbin/runnerpool*`.

## Boundaries and cost

- The controller runs as root because its credentials must be root-owned, but with every capability
  dropped and no view of `/home`, `/opt` or `HIDE_PATHS`. Limits: 25% of a CPU, 128 MiB.
- Workers run as `rp-worker` in rootless containers, together at most `WORKERS_CPU` and
  `WORKERS_MEMORY`, without swap. They cannot reach the host by any address, private networks,
  mail ports or IPv6.
- Colab supervisors and Podman clients share `runnerpool.slice`: 50% of a CPU, 384 MiB.
- One-time secrets live in `/run/runnerpool-secrets`, which only root can read.

## Credentials

Give each host its own, never a copy of another host's, so that one can be revoked alone.

- `/etc/runnerpool/github.token` (root, 0400): a fine-grained token for exactly the repositories
  served, installed with `runnerpool-token-recv`, which reads standard input.
- `/etc/runnerpool/colab-adc.json` (root, 0400): only with a Colab pool.

## Starting

Write `/etc/runnerpool/runnerpoold.toml` with `launcher = "/usr/local/sbin/runnerpool-launch"` and
`secret_dir = "/run/runnerpool-secrets"`, and `/etc/runnerpool/runnerpool.conf` (0600) with `REPO`,
`LABEL` and `IMAGE=localhost/rp-light:2.339.0`. Then `check-config`, `once` (a plan; starts nothing),
and `systemctl enable --now runnerpoold`.

Controllers do not coordinate: two that serve the same label both start a worker for one job. When
moving a label between hosts, stop the old controller before starting the new one.

## Removing

Stop and disable `runnerpoold`, wait for `rp-*` units to end, disable `runnerpool-egress`, and run
`nft delete table inet runnerpool`. Then `loginctl disable-linger rp-worker`, stop
`user@2002.service`, unmount `/home/rp-worker`, and remove its `/etc/fstab` line (the file before the
change is `/etc/fstab.bak-pre-runnerpool`), its `/etc/subuid` and `/etc/subgid` lines, the account
and the files listed above. Revoke the credentials.
