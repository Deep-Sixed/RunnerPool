# Adding a repository to a running controller

One controller serves several repositories. Adding one takes no new runner service, user, distro or
daemon on the host: it is a token grant, a `[[pool]]` entry, a controller restart and a workflow label.

A repository other than those already in service needs the owner's approval first
([remaining gates](../README.md#qualification-status)).

## 1. Decide where its jobs may run

The controller routes by label only. It cannot tell that a job is sensitive, so the choice is made
here and in the workflow.

| Policy | Pools for the repository | If local capacity is busy or the host is down |
|---|---|---|
| **Local only** (secrets, private source that must stay on the host) | one `container` pool, with a label no `colab` pool of that repository uses | Jobs wait |
| **Local, then Colab** | a `container` and a `colab` pool with the same label and `capabilities` | Jobs go to Colab |
| **Colab only** | one `colab` pool | Jobs wait |

With either Colab policy, the repository's source and any secret the job uses reach a Google machine.

Fork pull requests must not reach any of these pools. Keep a guard like this on each job:

```yaml
if: github.event_name == 'push' || github.event.pull_request.head.repo.full_name == github.repository
```

## 2. Give the token access

Add the repository to the controller's existing fine-grained token (GitHub, Settings, Developer
settings). It needs Administration (read and write), Actions (read) and Metadata (read). The value
does not change, so the file on the host stays as it is.

Check the API budget too: about 720 requests an hour for each repository at the default 15 s poll
([GitHub API use](../controller/runnerpoold/README.md#github-api-use)).

## 3. Add the pool

Copy the live config to a draft on the host (root, mode 0600) and add to the draft:

```toml
[[pool]]
name = "newrepo"              # unique in the file; up to 8 of [a-z0-9], starting with a letter
repo = "OWNER/NEWREPO"
kind = "container"
label = "runnerpool-newrepo"  # what the workflow asks for
max = 1
cpus = 3                      # must fit [budget]
memory_mib = 5120
```

Leave `capabilities` out unless the workflow must also ask for `self-hosted`, `Linux` or `X64`.
With them, any job of that repository asking for just a subset can land on the worker.

`[budget]` is shared. If it fits only one worker, the new repository's jobs queue with everyone else's.

## 4. Check the draft, then apply it

```bash
runnerpoold --config DRAFT.toml check-config
```

This prints the plan and changes nothing. It also proves the token can read the new repository: a
pool showing `queued=unknown` means it cannot.

```bash
runnerpoold --config DRAFT.toml once
```

Keep a copy of the live config, move the draft into place, and restart the controller's service. The
config is read only at start. Running workers are separate units: they keep their jobs and are adopted.

## 5. Point the workflow at the label

```yaml
runs-on: runnerpool-newrepo
```

## 6. Qualify it

Stop at the first check that fails.

1. A real job starts on a worker named `rp-w-<instance>-<pool>-...` (`rp-c-` for Colab) and passes.
2. For a local-only pool, queue more jobs than fit: the rest wait, and none runs on an `rp-c-` worker.
3. Cancel a job while it runs: the worker exits.
4. Once the queue is empty, no `rp-*` unit is left on the host and no `rp-*` runner in the
   repository's runner list.

## Rollback

Restore the previous config and restart. Do it when the pool has no workers: a worker whose pool is
gone is kept and counted until `runnerpool stop-local NAME`.

## What is not configuration yet

Gaps between this procedure and one that is only a config edit. None is needed for a repository that
suits the existing worker image. Each would be a small change to the controller, with no new
dependency, process or resident cost.

| Gap | Effect today | Possible change |
|---|---|---|
| One worker image and seccomp profile for the whole host (`IMAGE` in the launcher) | A repository needing other system packages changes the image for all of them | An `image` key per pool, passed to the launcher |
| "Local only" is implied by the absence of a Colab pool with the same label | A later edit that adds one silently allows overflow | A `local_only = true` key per pool that makes `check-config` reject it |
| Config is read only at start | Each change needs a restart (safe, but manual) | Leave as it is: a reload adds code for a rare operation |
| Token access is granted by hand on GitHub | One manual step per repository, and one token covers all of them | Leave as it is, or a GitHub App if the number of repositories grows |
