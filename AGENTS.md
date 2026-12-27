# Instructions for coding agents

These apply to every agent working on RunnerPool (Claude Code, Codex, Antigravity and others).

## Lightweight architecture constraint (permanent)

RunnerPool must remain a lightweight, resource-efficient control plane for elastic, isolated,
self-hosted GitHub Actions runner pools.

- The Rust controller stays a single compiled binary with minimal runtime dependencies, simple
  TOML configuration and native systemd integration.
- Reuse existing host infrastructure wherever possible. Do not introduce external databases,
  message brokers, web dashboards, additional daemons, listening network ports, distributed
  orchestration frameworks or unnecessary abstraction layers.
- One exception for observability: `runnerpoold mcp` may serve read-only status tools over MCP on
  stdin/stdout, as a subcommand of the existing binary that runs only while a client keeps it open
  ([ADR 0004](docs/adr/0004-read-only-mcp-interface.md)). It must not listen on a port, start, stop or
  change workers, run tasks, or schedule anything. Any tool that does needs explicit owner approval.
- Prioritize correctness, security, predictable resource consumption, operational simplicity and
  maintainability over feature expansion.
- Any proposed architectural addition must demonstrate a concrete operational requirement and
  justify its resource and maintenance costs. Significant scope expansion requires explicit
  owner approval.
- RunnerPool should consume negligible resources when idle and leave the maximum available CPU
  and memory for actual CI workloads.
- Do not sacrifice security, isolation or lifecycle correctness to reduce resource consumption.

See "Lightweight architecture constraint" in [README.md](README.md) for the component
directions, what is out of scope, and the controller's resource targets. A change that adds a
dependency, a process or a resident cost should say what it costs against those targets.
