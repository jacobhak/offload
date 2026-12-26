# How offload runs a command

The goal is to let several builds run at once without competing for the development machine's memory and CPU.
Starting a job and transferring the checkout costs time, so a warm local build may still be faster for a single edit.
The caller chooses which commands to send. See the [README](README.md) for setup and usage.

## A snapshot instead of a push

A CI checkout of the latest push would miss uncommitted edits. Instead, offload uses a temporary Git index to
capture the worktree without changing the caller's staging area. It creates a commit on top of `HEAD` when one
exists and sends a self-contained bundle over the backend's connection. The job needs neither access to the
origin nor a credential to clone it. The trade-off is that the bundle includes reachable history.

The job checks out the snapshot and streams the command's output. If the command changes files, the job sends
a bundle containing the new commit relative to the snapshot. The snapshot is also the reference point for
checking concurrent edits: a change to an unrelated local file need not stop a formatter's edits from applying.
If a touched file has changed locally, offload keeps the result under `refs/offload/result/<id>` instead.

Build output such as `target/` is typically ignored by Git. `--fetch` transfers selected paths separately as a
tar archive on success. Unlike the Git result, these paths replace the local copies without a conflict check.

## One job per command

- **Kubernetes:** A Job keeps a pod available for `kubectl exec`. Placement preferences influence scheduling;
  the node selector and architecture constrain it. A low priority lets other work preempt builds. Kubernetes
  retries are disabled because a replacement pod would lack the checkout. The client can resend it and retry
  once on preemption, with the original snapshot on the same destination. A deadline and a zero TTL bound the
  lifetime of abandoned jobs.
- **Modal:** A Python helper manages a sandbox through the Modal SDK. The sandbox starts from a named image
  or a filesystem snapshot, so a new job need not rebuild its dependencies from scratch.
- **macOS:** SSH jobs use separate directories under the same account, not separate machines. A process group
  lets cancellation signal the command and its children together. An optional wrapper can queue the command
  without holding a slot during file transfers.

## Selecting a destination

An explicit destination is pinned. Automatic routing is opt-in in the user config and only applies to `run`.
The evaluator filters by Git common directory grant, OS, architecture, backend requirements and resource limits
before applying the configured order or invoking a program with sanitized facts. Slot observations inform policy;
only the ledger's atomic admission may start work on a limited destination. An ordered entry can spend a configured
amount of time in the local queue or in Kubernetes startup before considering another destination.
An external policy can request a cancellable startup wait without reserving a slot, even if the candidates are
all temporarily full. Each reevaluation uses current slot data; a slot must still be acquired atomically.

A switch is only possible while queued or while the acknowledged Kubernetes job has not reached readiness.
The client cancels its wait and confirms withdrawal before giving up the reservation or admitting elsewhere.
A lost create acknowledgement or unconfirmed removal never permits a switch. Previously abandoned destinations
are excluded for that run, and there is no routing after readiness. The immutable snapshot and its base-lookup
revision are reused across destination attempts and preemption. `offload explain` distinguishes a proposal from
a confirmed switch without storing scheduler messages or policy program output.

## Reusing build output

A warm base is a starting filesystem, not a running builder. On Kubernetes, CI can put build output in the image
named by `offload.toml`. On Modal, `offload warm` keeps `target/` in the checkout, removes the other top-level
entries there and snapshots the whole filesystem. Using that snapshot as the sandbox image avoids a separate
mounted cache. See [Warm bases](docs/backends.md#warm-bases) for lookup and publication requirements.

For Rust builds, use the same toolchain, build settings and checkout path when producing and consuming a base.
Linux jobs use `/home/runner/_work/<repo>/<repo>` so CI can build at a matching path. A fresh checkout gives
files new modification times. Cargo's checksum-based freshness checks can help reuse unchanged inputs, but
build scripts that watch files by modification time may still rerun.

Repositories can also declare `cache_paths` in `offload.toml` (for example `cache_paths = ["target"]`) for
worktree-private incremental reuse between runs (bypassed with `--no-cache`):

- **SSH:** Each worktree keeps a locked persistent checkout under `$HOME/<dir>/worktrees/<key>`. Unchanged tracked
  files keep their modification times, untracked files outside `cache_paths` are cleaned before each run, and a
  concurrent run in the same worktree falls back to a copy-on-write clone (`cp -c` on macOS, `cp --reflink=auto`
  on Linux) in its own job directory.
- **Kubernetes:** When `cache_host_path` is configured on the destination, pods mount that node-local directory,
  restore and save `cache_paths` per worktree, and use soft node affinity toward the node recorded from the
  worktree's previous run.
