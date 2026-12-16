# RunnerPool

An experimental control plane for elastic, isolated, self-hosted GitHub Actions runner pools on local compute infrastructure.

## Problem

A fixed runner fleet can serialize independent CI jobs and leave compute idle when demand drops. RunnerPool will investigate provisioning disposable workers on demand, with bounded concurrency and predictable cleanup.

## Initial design

- Pool: a resource-budgeted collection of workers on a compute host.
- Bank: a logical subdivision of a pool with common OS, image, labels and trust policy.
- Worker: an isolated, preferably single-job GitHub Actions runner.
- Controller: reconciles queued demand, capacity, provisioning, registration, retirement and failures.

## Investigation tracks

1. Establish the host baseline: CPU, RAM, storage, virtualization and nested virtualization support.
2. Compare separate runner services, rootless containers, Linux VMs and microVMs. Evaluate Windows-native virtualization and Linux under WSL separately; do not assume KVM is available under WSL.
3. Evaluate GitHub job events, ephemeral registration and just-in-time runner configuration.
4. Prototype a bounded pool with two concurrent test jobs, then benchmark startup latency, queue wait, throughput, memory and cleanup.
5. Test failure recovery, cancellation, credential lifetime, isolation and resource exhaustion.
6. Evaluate integration with existing projects only after the isolation and operational acceptance gates pass.

## Security boundaries

Public-repository code must be treated as potentially untrusted. Do not execute unreviewed fork jobs on a persistent or privileged runner. Prefer GitHub-hosted runners for public pull requests. Any local untrusted workload requires a separately validated disposable isolation boundary, restricted networking, no host credentials or sensitive mounts, and a tightly scoped registration mechanism. The controller and its credentials must remain outside worker environments. Containers alone are not assumed to provide a sufficient hostile-workload boundary.

## Status

Research and design only. No runner infrastructure has been provisioned. No virtualization backend or license has been selected.

- Phase 0, the P70 hardware and virtualization audit: [docs/phase-0-p70-audit.md](docs/phase-0-p70-audit.md).
