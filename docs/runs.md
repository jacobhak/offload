# Running commands

## Diagnose setup

Run `offload doctor` from a Git worktree to check setup without starting a job:

```sh
offload doctor --destination build-pool --os linux --arch amd64
offload doctor --destination build-pool --connect
```

Named fleets require `--destination`, even when `run` uses automatic routing. In legacy configuration, omit
`--destination` and use `--os macos` for SSH or the default Linux backend. Doctor checks the user and repository
config, Git origin, repository grants, platform and resource compatibility, and local backend tools. For limited
runs it also checks the state path's filesystem permissions without opening or creating the database.

Doctor prints one JSON object with `version` (`1`), `ok`, `destination` (the selected `name`, `backend`,
`os` and resolved `arch`, or `null` if not selected), and `checks`. Each check has an `id` and `status` (`ok`, `error`
or `skipped`). Errors and skips include a machine-readable `code`; file contents, credentials and subprocess output
are not included. Checks that need a successful prerequisite may be absent, and `arch` is `null` if unresolved.
Exit status is `0` if the checks pass and `1` if any fails.

Without `--connect`, no backend is contacted. If the local checks pass, `--connect` allows a five-second probe
of only the selected destination:

- **Kubernetes:** requests a page of pods in the configured namespace. Kubeconfig exec and auth-provider plugins
  are not run; a config that needs one cannot be probed.
- **Modal:** looks up the configured app without creating it. The app must already exist, and `python3` must have
  the Modal SDK installed. Doctor does not use uv to install the SDK or write the helper to the cache.
- **SSH:** requires a known host key and checks non-interactive login, bash, git, tar, and the machine's platform.
  Use trusted SSH configuration and login scripts, as for `run`. Offload does not run the configured job wrapper.

Doctor does not invoke routing policy, send the worktree, provision resources, reserve slots, or create jobs.
Passing is not proof of job-creation permissions, capacity, image availability, or repository-specific build tools.

## Live run events

Pass `--json` before `--` to read a run as JSON Lines instead of raw command output:

```sh
offload run --json -- cargo test
```

Stdout contains one JSON object per line, flushed as it happens. Every record has `version` (`1`),
`event`, and `run_id` (the same ID used by `offload history` and `offload artifacts`). The event-specific fields are:

| `event` | Fields |
| --- | --- |
| `started` | None. The first record for the run. |
| `destination` | `destination`: the selected name. Emitted again if automatic routing switches destinations. |
| `phase` | `phase`: the phase entered, such as `prepare`, `queued`, `upload`, `checkout`, `toolchain`, `command`, `results`, or `cleanup`. Phases can repeat. |
| `output` | `data`, `encoding` (`utf8` or `hex`), and `stream` when identifiable. |
| `artifact` | `path` relative to the worktree and `status` (`copied`, `retained`, `fetch_failed`, `copy_failed`, or `retention_failed`). Failures also include `error`. A path can have more than one status; `retained` means it is available through `offload artifacts`. |
| `port` | `local_host` (`"127.0.0.1"`), `local_port`, and `remote_port` for each forwarded port once bound. |
| `finished` | `outcome`, `exit_code`, and `error` if the run returned an error message. The last record. |

`output` contains chunks, not lines. Encode `utf8` data as UTF-8 bytes and decode `hex` data as hexadecimal bytes
before concatenating chunks from the same pipe to recover the original bytes. `stream: "stdout"` identifies command
stdout. When `stream` is absent, the chunk can contain command stderr or transport diagnostics. There is no ordering
across the two pipes. Offload's own diagnostics still go to stderr. Offload does not save the event stream or command
output. `--json` does not affect run history or artifact retention.

The `finished` outcome is `succeeded`, `command_failed`, `connection_lost`, `out_of_memory`, `cancelled`,
`timed_out`, or `error`. Setup failures after argument parsing also produce a `finished` record, even if no
destination was selected. The CLI exit status is unchanged. Help and argument errors are not runs. If the process
is killed before it can finish or stdout is closed, the stream may end without `finished`.

## Forwarding ports

Pass `--port [LOCAL:]REMOTE` before `--` (repeatable) to forward one or more TCP ports from the running job to
`127.0.0.1` on the local machine while the command runs:

```sh
offload run --port 3000 -- npm run dev
offload run --port 0:3000 --json -- npm run dev
```

Passing a single port (`--port 3000`) binds the same local port (`127.0.0.1:3000`). Use `LOCAL:REMOTE` to choose a
different local port, or `0:REMOTE` (or `:REMOTE`) to ask for an ephemeral local port. Each remote port can be
forwarded once per run. Offload prints each `127.0.0.1:<local> -> <remote>` binding to stderr and emits a `port`
event in `--json` mode before starting the command, then closes the local listener when the command exits or is
cancelled.

Backend details:

- **Kubernetes:** uses `kubectl port-forward` on `127.0.0.1`. The client Role needs `create` on `pods/portforward`
  (included in [deploy/kubernetes.yml](../deploy/kubernetes.yml)).
- **SSH:** opens a dedicated SSH `-L` tunnel with `ControlPath=none`, `ClearAllForwardings=no`, and
  `ExitOnForwardFailure=yes`.
- **Modal:** opens Modal `encrypted_ports` on the sandbox and proxies `127.0.0.1:<local>` over TLS to the tunnel
  endpoint. Modal's `*.w.modal.host` endpoint is publicly reachable without additional authentication by offload and
  stays active for the sandbox's lifetime (until sandbox termination, including result collection), even after the
  local proxy closes.

## Fetching build output and choosing an architecture

Only files git would track come back as changes. A build's output normally sits in an ignored directory (`target/`),
so name what you want with `--fetch`, once per file or directory (relative to the worktree):

```sh
offload run --arch arm64 --fetch target/release/widget -- cargo build --release
```

`--fetch` copies paths back only when the command succeeds. Use `--fetch-always` for logs and other diagnostics you
want even when it fails:

```sh
offload run --fetch-always target/test-logs -- ./scripts/test.sh
```

**Warning:** Both fetch flags replace local files without checking for concurrent edits.

Paths must be relative to the worktree. Only regular files and directories can be fetched; paths through symlinks,
links in the archive and `.git` paths are refused. Each path is fetched independently. A missing path or other fetch
error fails a successful run, but does not replace a failed command's exit code. Fetching requires a reachable worker.

`--arch amd64|arm64` (`x86_64` and `aarch64` also work) narrows the nodes a job may land on to one of the
architectures `offload.toml` lists, so a binary built for fetching runs on the machine that fetches it. It is refused
before a job starts when `offload.toml` does not list that architecture.

### Retrieving retained artifacts

Offload keeps a private copy of fetched paths under `$XDG_STATE_HOME/offload/artifacts` (default:
`~/.local/state/offload/artifacts`). It prints the run ID on stderr when it retains artifacts. The ID matches the `id`
field in `offload history` when history is enabled.

```sh
offload artifacts list                   # JSON with run_id and paths for each run
offload artifacts list <run-id>          # only this run
offload artifacts get <run-id> target/test-logs/suite.log --output suite.log
```

These commands work outside the repository and without backend credentials. `get` accepts a fetched file, directory,
or any path inside a fetched directory. The destination must be new; without `--output` it is the path's basename in
the current directory.

Set `artifact_retention_hours` at the top of your user `config.toml`. The default is `24`. Expired copies are removed
when offload next retains, lists, or retrieves artifacts. Set it to `0` to clear the store on next use and stop saving
copies, or to `"forever"` to keep copies without an age limit. This setting does not affect worktree copies or
`retention_days`.

## When a run does not apply

If a file the command changed was edited in the worktree while the job ran, nothing is applied: offload keeps the
result as `refs/offload/result/<id>` and prints the `git diff` that shows it.

## Local run history

These commands use only local state. They work outside a repository, without backend credentials or a daemon, and emit
JSON arrays:

| Command | Shows |
| --- | --- |
| `offload ps` | Active runs and warms, with the current phase last |
| `offload history` | Completed runs and warms, newest started first, with outcomes, exit codes and phase timings |
| `offload fleet` | Active and completed counts, queued and occupied slots, and unconfirmed reservations per destination |
| `offload usage` | Completed and timed counts and sum of measured durations, per destination and per `run` or `warm` |

Times and durations are in milliseconds; timestamps are Unix time. Durations measure elapsed time in the offload client,
including startup, transfers and cleanup, not remote compute time. A retry stays in the same run and repeats its phases.
`queued` measures waiting for a local slot. `kubernetes_queue` measures time from observing a pending pod without
an assigned node until the next poll sees it assigned or running. Job creation and container startup (including
image pulls) count as `start`, which can appear on both sides of a queue wait. Short waits between polls may not
be observed.

`upload` covers starting remote setup and transferring the Git bundle. `checkout` checks it out. `cache_restore`
measures cache setup separately where observed; it does not imply a cache hit. `toolchain` runs `rustup toolchain
install` when the checkout has a `rust-toolchain.toml`.

`first_output_ms` measures from run start to the first observed command stdout or stderr across retries. Setup and
transport messages don't count. Silent commands and older records have no sample. `attempts` separates retries,
including worker identity, requested resources and client-observed checkout, cache and execution intervals.
Where GNU time is available, `observed` reports user and system CPU time in milliseconds and peak RSS in bytes,
not total container memory. Missing measurements are `null`, not zero.

If a client disappears without recording an outcome, the next offload command marks the run `interrupted`. Its finish
timestamp is when offload detected the interruption; the total duration and exit code are unknown. This does not confirm
that the remote job stopped. An unresolved destination appears as `null`.

The SQLite database is private to the local user at `$XDG_STATE_HOME/offload/runs.sqlite3` (default:
`~/.local/state/offload/runs.sqlite3`). It records the executable basename, repository name, local worktree path and
logical destination, job and target identifiers, worker, warm base and resource measurements. It does not record command arguments,
environment variables, output, or full Git remote URLs. If offload can't write state, it warns and continues only
for destinations without limits.

Set `retention_days` at the top of your user `config.toml`, before any table headers. The default is `30`.
A positive integer removes older completed runs, timings and policy observations when offload opens the database.
Use `retention_days = 0` for live tracking only: existing history is cleared on next open and new runs are discarded
on completion. Use `retention_days = "forever"` to keep history without an age limit. Pruning never releases
unconfirmed reservations or changes remote snapshot lifetimes.
