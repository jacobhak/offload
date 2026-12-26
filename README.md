# offload

`offload run -- <command>` runs a build or test command in a short-lived job on another machine, with the current
worktree (uncommitted and untracked files included) copied in as a git bundle. Output streams back, the exit status is
the command's, and files the command changed (`cargo fmt`, generated code) come back as a bundle and are applied to the
worktree when the files it touched are unchanged since the snapshot.

It is meant for coding agents: many agents can share one development machine when their builds run elsewhere. Jobs run
on one of three backends:

- **Kubernetes**: a Job per command on labelled build nodes, reached with `kubectl`.
- **Modal**: a sandbox per command, with warm bases kept as filesystem snapshots.
- **SSH**: a job directory on a macOS or Linux build host.

Unlike a CI run, a job needs no commit or push from you. Unlike a bare SSH command, it runs against a snapshot
of your local edits and brings changes back. See [DESIGN.md](DESIGN.md) for how that works.

This is an early-stage tool. CI tests the three backends with stand-ins, not live infrastructure.
Read the [security notes](#security) before sending a repository to a remote machine.

## Install

[Releases](https://github.com/jacobhak/offload/releases) have statically linked binaries for Linux x86_64 and arm64,
and binaries for macOS on Apple Silicon. With the [GitHub CLI](https://cli.github.com/) (a version with
`gh attestation`):

```sh
tag=v0.1.0
name=offload-$tag-x86_64-unknown-linux-musl  # or aarch64-unknown-linux-musl, aarch64-apple-darwin
gh release download "$tag" -R jacobhak/offload -p "$name.tar.gz" -p SHA256SUMS
shasum -a 256 --check --ignore-missing SHA256SUMS
gh attestation verify "$name.tar.gz" -R jacobhak/offload
tar -xzf "$name.tar.gz"
mkdir -p ~/.local/bin && install -m 755 "$name/offload" ~/.local/bin/offload
```

Or build from source:

```sh
cargo install --locked --git https://github.com/jacobhak/offload
```

offload needs `git` on the machine it runs on, plus `kubectl` for Kubernetes, [uv](https://docs.astral.sh/uv/) for
Modal, or `ssh` for an SSH host.

## First run on a Mac over SSH

With a [Mac set up for builds](#macos-jobs-over-ssh), check that `ssh -o BatchMode=yes mac-build git --version`
works. Use your own SSH alias in place of `mac-build`. For a new `~/.config/offload/config.toml`, use:

```toml
registry = "registry.example.com"  # required by the default Linux backend, unused on macOS

[ssh.macos]
host = "mac-build"
```

In a Git repository with an `origin` remote, create `offload.toml` if it doesn't exist. It can be empty for macOS.
Run from the repository root:

```sh
touch offload.toml
offload run --os macos -- git status --short --branch
```

Expect a detached checkout: your local edits are part of the snapshot commit. For a Rust project with Cargo on
the Mac, try asking your coding agent: “Run `offload run --os macos -- cargo test` after each change and
summarize any failures.”

## Configuration

Two files configure offload:

- `~/.config/offload/config.toml` (`$XDG_CONFIG_HOME` is honoured): the destinations, how to reach them, and which
  local clones may use them. The original single-backend configuration still works unchanged.
- `offload.toml` at a repository's root: what that repository's jobs run in and what they get.

Repositories need an `origin` remote. Kubernetes and Modal jobs check out at `/home/runner/_work/<repo>/<repo>`,
where `<repo>` is the last segment of the `origin` URL without `.git`. CI can use the same path to make build output
reusable. SSH jobs check out in their per-job directories.

When a repository has a `rust-toolchain.toml`, the job runs `rustup toolchain install` after checking it out.

### Named destinations

To use a fleet, put `[destinations]` tables in your **user** config instead of the legacy backend settings below.
Each destination has exactly one backend table. List the local clones you trust for that destination in `allow_repos`:
from each checkout, run `git rev-parse --path-format=absolute --git-common-dir` and use the path it prints.
Both sides are canonicalized, so linked Git worktrees share access, but a second clone needs its own entry even if
its `origin` is identical. An empty or omitted list allows no clones. `offload.toml` cannot add destinations or grant
access.

```toml
[destinations.build-pool]
allow_repos = ["~/src/widget/.git"]
[destinations.build-pool.kubernetes]
registry = "registry.example.com"
context = "build-cluster"
namespace = "offload"
# kubeconfig = "~/.config/offload/kubeconfig"   # default; use an absolute path for another file
# [destinations.build-pool.kubernetes.placement]
# node_selector = { "offload/build" = "true" }

[destinations.cloud-build]
allow_repos = ["~/src/widget/.git"]
[destinations.cloud-build.modal]
app = "offload"
environment = "builds"

[destinations.mac-build]
allow_repos = ["~/src/widget/.git"]
[destinations.mac-build.ssh]
host = "mac-build"
os = "macos"
arch = "arm64"

[destinations.linux-build]
allow_repos = ["~/src/widget/.git"]
[destinations.linux-build.ssh]
host = "linux-build"
os = "linux"
arch = "amd64"
# dir = "offload"              # relative to the remote user's home
# env = { RUSTC_WRAPPER = "sccache" }
# wrapper = ["build-queue", "--"]
```

```sh
offload fleet
offload run --destination mac-build -- cargo test
offload run --destination build-pool --arch arm64 -- cargo build
offload warm --destination cloud-build -- cargo test --no-run
```

In fleet mode, `run` requires `--destination` unless [automatic routing](#routing-policy) is enabled. `warm` always
requires a named Modal destination, and its bases are separate per destination within the Modal app and environment.
An explicit `--os` must match. The destination must support an architecture listed in `offload.toml` (default
`amd64`). Use `arch = ["amd64", "arm64"]` in a repository that supports both. Named Kubernetes destinations
schedule Linux pods and take placement only from the destination; named Modal destinations require Linux `amd64`.
Named SSH hosts must match both their configured OS and architecture and do not use an image. SSH hosts need
non-interactive login, bash, git, tar, and any build tools the jobs use.

### Operational limits

Add a `limits` table to a named destination to reject oversized requests and queue for local slots. `run` and
`warm` share the same slots. Repositories cannot set these limits. Destinations without the table, including legacy
configuration, keep their existing behavior.

```toml
[destinations.build-pool.limits]
max_concurrent = 2
max_cpu = 4
max_memory_mib = 8192
max_ephemeral_storage_mib = 12288  # required for Kubernetes; omit for Modal and SSH
max_cargo_jobs = 4
max_timeout_secs = 3600
```

All applicable limits are required and positive. The client checks the resolved `[resources]`, including defaults,
after repository authorization. Requests above a limit fail rather than being reduced. `max_cpu` checks the
Kubernetes CPU request and the Modal burst limit (`max(cpu, cargo_jobs)`). Kubernetes CPU is not throttled by
offload. On SSH, the CPU and memory values are admission checks only; `cargo_jobs` sets the Cargo environment
variable, not a process quota.

Clients using the same local state database and destination name reserve slots atomically. This is not a quota
across different names, state directories, users, machines, or other tools. Use one consistent configuration for
clients sharing it, and drain occupied slots before changing a destination's identity or limits. If state is
unavailable, offload refuses to run on a limited destination. While waiting, `ps` shows a `queued` reservation and
`fleet` counts `queued` and `occupied` slots, including pending Kubernetes jobs in `occupied`.

After admission, `resources.timeout` is the client's deadline for the work, including startup, transfer and any
retry or warm publication, but not the local queue or final cleanup. Expiry returns 124. Kubernetes and Modal also
receive their native job and sandbox lifetime settings. A queued `warm` fails if its commit or checkout changed
before snapshotting. SSH has no remote lifetime limit: stopping the client or losing the connection does not
necessarily stop the command. For limited SSH destinations, offload confirms cleanup only once the remote command
group is gone and the job directory is removed; it does not kill a group whose state it cannot confirm. SSH jobs
must not detach or move processes out of their command group.

Kubernetes cleanup waits for foreground deletion and checks that no matching pods remain in the API. Modal cleanup
waits for termination of the acknowledged sandbox ID. A lost creation acknowledgement, failed cleanup, or dead
client can leave a slot occupied. Such reservations appear under `unconfirmed` in `offload fleet` and do not expire
with history. To recover one, independently verify on the **original** destination that the job and its processes
are stopped, and that no in-flight create can still start it. Then run `offload recover --confirm-stopped RUN_ID`
using the `run_id` from `fleet`. This command does not contact the backend and refuses to release a live client's
reservation. Do not recover based only on elapsed time, an unacknowledged delete, or a single "not found" response
to a potentially in-flight create.

### Routing policy

Set `automatic = true` in `[policy]` in the **user** config to route named-fleet `run` jobs that omit
`--destination`. Without this opt-in, policy recommendations are observational only. An explicit `--destination`
always pins the job; policy can still explain what it would recommend. `warm` and legacy runs never consult policy.
There is no built-in order or backend priority.

```toml
[policy]
automatic = true
order = [
  { destination = "build-pool", max_wait_secs = 30 },
  { destination = "linux-build" },
]
```

The first eligible destination in `order` wins. Both policy types are constrained by Git common directory grants,
requested OS and architecture, backend requirements and resource limits. Without `--os`, automatic runs can use
any eligible OS; pinned observations use the explicit destination's OS.

A full local queue normally excludes a destination. A positive `max_wait_secs` lets an ordered entry be chosen
while full and keeps it preferred for that long once waiting begins. The local queue and a pending Kubernetes job
have separate wait clocks. `max_wait_secs = 0` allows immediate reconsideration when Kubernetes is first observed
pending; it does not queue at a known full destination. After a deadline, if there is no eligible alternative, the
current attempt keeps waiting. Admission is atomic and never jumps an older reservation, even when a slot appeared
available during evaluation. Policy uses local state and normal Kubernetes readiness polls, not a remote capacity
forecast.

A switch withdraws the queued reservation or confirms Kubernetes foreground deletion and pod removal before using
another destination, even when there are no limits. If withdrawal cannot be confirmed, the run stops. A run never
returns to an abandoned destination or switches once startup reaches checkout upload. Kubernetes preemption can
still retry once on the same destination. All attempts use the original worktree snapshot. For a limited destination,
the runtime deadline applies after admission as usual; it is not a fallback trigger.

Alternatively, set `program = "/absolute/path/to/policy"` instead of `order`. Only configure an executable you
trust to make a local, side-effect-free decision. Offload invokes it directly, with no arguments, an empty
environment and `/` as its working directory. This is not a sandbox; the program still runs as your user.

The program reads one newline-terminated JSON object on stdin. The version-1 fields are `version`, `stage`
(`run`, `local_queue` or `kubernetes_pending`), `elapsed_wait_ms`, `destination` (the pinned or current destination,
or `null` at automatic startup), and `candidates` (eligible destinations with a local slot, each with `destination`,
`backend`, `os`, and `arch`). Candidate order has
no preference in this mode. The input excludes repository paths and URLs, credentials, command arguments,
backend configuration, and scheduler messages. On stdout return one JSON object:

- `{"destination":"linux-build"}` selects an eligible destination.
- `{"action":"wait"}` asks offload to check again. At automatic startup, offload waits without reserving a slot or
  starting a job. It calls the program about once per second with `stage = "run"`, a `null` destination and updated
  `elapsed_wait_ms`. You can cancel this wait as usual. While queued or Kubernetes-pending, `wait` keeps the
  current attempt in place without switching.
- `{"destination":null}` abstains. Abstention, a failed call or an ineligible reply stops an automatic run that
  has not selected a destination. Once a destination has been selected, no recommendation means the current
  attempt continues. Pinned runs observe these replies without acting on them.

The program can receive an empty `candidates` list when otherwise eligible destinations have no available slots.
It can request `wait` in that case, but cannot select a destination absent from the list. If no destination meets
constraints such as repository authorization, offload does not call the program. Each call has a one-second deadline
and a 16 KiB limit in each direction; offload ignores stderr and accepts no extra reply fields.

Use a run ID from `offload ps` or `offload history`:

```sh
offload explain RUN_ID
```

The JSON shows the selected `destination`, `policy_mode` (`observe` or `automatic`), recommendations, fixed decision
and exclusion codes, and wait timings. Automatic evaluations also record the action taken and, when waiting, the
previous `from_destination`. A `switch_requested` does not change the recorded destination; `switched` does.
The initial evaluation happens before admission. Startup wait samples record the `wait_requested` decision, the
`keep_waiting` action, and elapsed time; `ps` shows the `policy_wait` phase without a reservation. While queued for a
local slot or waiting for a Kubernetes pod, offload samples about once per second and records changes. Automatic
routing requires a working local ledger.
The ledger keeps at most the initial observation and the latest 63 observations per run under its normal retention.
An empty observation list means no evaluation was recorded. `explain` reads the ledger without re-running
policy or contacting backends, even outside the original checkout.

## Kubernetes

### The cluster

[deploy/kubernetes.yml](deploy/kubernetes.yml) creates the `offload` namespace, a low priority class for builds, a
quota, a namespace-scoped Role for the client and an example network policy for build pods.
Apply it, then label the nodes that may run builds:

```sh
kubectl apply -f deploy/kubernetes.yml
kubectl label node <node>... offload/build=true
```

Jobs tolerate the taint `offload/build=dedicated:NoSchedule` by default, so dedicated build nodes can carry it to
keep other pods off. Size the quota in the manifest to your nodes.

Then write the client's kubeconfig from the service account's token:

```sh
ns=offload
server=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
ca=$(kubectl -n $ns get secret offload-token -o jsonpath='{.data.ca\.crt}')
token=$(kubectl -n $ns get secret offload-token -o jsonpath='{.data.token}' | base64 -d)
mkdir -p ~/.config/offload && (umask 077 && cat > ~/.config/offload/kubeconfig <<EOF
apiVersion: v1
kind: Config
clusters: [{name: offload, cluster: {server: $server, certificate-authority-data: $ca}}]
users: [{name: offload, user: {token: $token}}]
contexts: [{name: offload, context: {cluster: offload, user: offload, namespace: $ns}}]
current-context: offload
EOF
)
```

### The image

A job runs in the repository's image, pulled from your registry. The image needs `sh`, `git`, `tar` and `mktemp`, the
toolchain the build uses (`rustup` when the repository pins one), and a default user that can create
`/home/runner/_work`. An image that `FROM`s a GitHub Actions runner image, or one CI already builds, usually fits.
To start warm, the image can carry a `target/` built at that path from a commit of main (see DESIGN.md).

### config.toml

```toml
registry = "registry.example.com"          # required: prefixed to a repository's image
kubeconfig = "~/.config/offload/kubeconfig" # default
# context = "..."                            # default: the kubeconfig's current context
# namespace = "offload"                      # default

# Where jobs may land, for every repository. Every key is optional; the values shown are the defaults,
# except avoid_node_labels.
# [placement]
# node_selector = { "offload/build" = "true" }
# tolerations = [{ key = "offload/build", value = "dedicated", effect = "NoSchedule" }]  # no value: matches any
# priority_class = "offload-build"          # "" for none
# avoid_node_labels = []                    # nodes with any of these labels are used only when no other node fits
```

### offload.toml

```toml
image = "offload-base/widget:main"   # prefixed with `registry` unless it names a host (a `.` before the first `/`)
arch = ["amd64", "arm64"]            # architectures the image is built for; jobs only land on such nodes (default ["amd64"])

# Per-repository override of the `[placement]` above, key by key.
# [placement]
# avoid_node_labels = ["example.com/slow-disk"]

# What a job gets; the values shown are the defaults.
# [resources]
# cpu = 1                  # requested; on Modal, the CPU limit is max(cpu, cargo_jobs)
# memory = "6Gi"           # request and limit, whole Mi or Gi
# ephemeral_storage = "10Gi" # Kubernetes only
# cargo_jobs = 4           # CARGO_BUILD_JOBS
# timeout = 3600           # seconds a job may live
```

## Modal

offload drives Modal through a small Python script it runs with `uv`, so it needs `uv` on `PATH` and Modal
credentials (`modal token new`, or `MODAL_TOKEN_ID` and `MODAL_TOKEN_SECRET`).

`config.toml`:

```toml
backend = "modal"

# [modal]
# app = "offload"          # default: the Modal app sandboxes run under
# environment = "..."      # default: the profile's default environment
```

`offload.toml`:

```toml
[modal]
image = "widget-base"      # a Modal named image, the job's starting point when no base is found
```

`[resources]` applies as above, except `ephemeral_storage`.

### Warm bases

`offload warm -- <command>` builds the current commit with `<command>` in a sandbox (for example
`offload warm -- cargo test --no-run`), snapshots the sandbox's filesystem and records the snapshot as that commit's
base. The worktree must be clean. Snapshots are kept for 30 days. A later job starts from the base of the newest of
`HEAD`'s last 100 first-parent commits that has one, and from the named image when none does. Run it on main from CI or
on a schedule. Restrict publication to trusted code and trusted commands. `warm` checks for a clean worktree,
not which branch you're on. Anyone who can publish a base can affect later builds that reuse it.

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

Doctor prints one JSON object with `version` (currently `1`), `ok`, `destination` (the selected `name`, `backend`,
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

Stdout contains one JSON object per line, flushed as it happens. Every record has `version` (currently `1`),
`event`, and `run_id` (the same ID used by `offload history` and `offload artifacts`). The event-specific fields are:

| `event` | Fields |
| --- | --- |
| `started` | None. The first record for the run. |
| `destination` | `destination`: the selected name. Emitted again if automatic routing switches destinations. |
| `phase` | `phase`: the phase entered, such as `prepare`, `queued`, `upload`, `checkout`, `toolchain`, `command`, `results`, or `cleanup`. Phases can repeat. |
| `output` | `data`, `encoding` (`utf8` or `hex`), and `stream` when identifiable. |
| `artifact` | `path` relative to the worktree and `status` (`copied`, `retained`, `fetch_failed`, `copy_failed`, or `retention_failed`). Failures also include `error`. A path can have more than one status; `retained` means it is available through `offload artifacts`. |
| `finished` | `outcome`, `exit_code`, and `error` if the run returned an error message. The last record. |

`output` contains chunks, not lines. Encode `utf8` data as UTF-8 bytes and decode `hex` data as hexadecimal bytes
before concatenating chunks from the same pipe to recover the original bytes. `stream: "stdout"` identifies command
stdout. When `stream` is absent, the chunk can contain command stderr or transport diagnostics. There is no ordering
across the two pipes. Offload's own diagnostics still go to stderr. Offload does not save the event stream or command
output; run history and artifact retention still work as before.

The `finished` outcome is `succeeded`, `command_failed`, `connection_lost`, `out_of_memory`, `cancelled`,
`timed_out`, or `error`. Setup failures after argument parsing also produce a `finished` record, even if no
destination was selected. The CLI exit status is unchanged. Help and argument errors are not runs. If the process
is killed before it can finish or stdout is closed, the stream may end without `finished`.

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

## macOS jobs over ssh

`offload run --os macos -- <command>` runs the command on a Mac over ssh instead of in a pod. Add to `config.toml`:

```toml
[ssh.macos]
host = "mac-offload"            # required: an ssh destination (a Host alias in ~/.ssh/config)
dir = "offload"                 # default; job directories go under $HOME/<dir> on that host (relative, no ..)
env = { RUSTC_WRAPPER = "sccache" }   # optional: exported in every job
# wrapper = ["build-queue", "--"]     # optional: the command is appended to your wrapper
```

The worktree goes in, output streams back, and changes and fetched paths come back as for Kubernetes. `--os macos` does
not take `--arch` (the Mac is whatever it is) and ignores `image`; ssh runs non-interactively (`BatchMode`), so the key
must work without a prompt. The Mac needs a standard user (no admin, no credentials) with git and rustup (so a
repository's `rust-toolchain.toml` installs) on its `PATH`, plus whatever `env` names, such as sccache
(`~/.cargo/bin`, `/opt/homebrew/bin` and `/usr/local/bin` are added). Exit status 255 is read as a lost connection.
`offload warm` is Linux only.

`wrapper` runs only the command itself through a program on the Mac, for example one that makes jobs queue for a free
slot; copying the worktree in and the results out does not wait for it. A cancelled run ends the wrapper with the rest
of the command's process group.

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

Copying the worktree into the job is three phases, for `run` and `warm`. `upload` covers starting the remote setup
and transferring the Git bundle, `checkout` checks it out, and `toolchain` runs `rustup toolchain install`; it
appears only when the checkout has a `rust-toolchain.toml`.

If a client disappears without recording an outcome, the next offload command marks the run `interrupted`. Its finish
timestamp is when offload detected the interruption; the total duration and exit code are unknown. This does not confirm
that the remote job stopped. An unresolved destination appears as `null`.

The SQLite database is private to the local user at `$XDG_STATE_HOME/offload/runs.sqlite3` (default:
`~/.local/state/offload/runs.sqlite3`). It records the executable basename, repository name, local worktree path and
logical destination, and the remote job name while a limited slot is reserved. It does not record command arguments,
environment variables, output, or full Git remote URLs. If offload can't write state, it warns and continues only
for destinations without limits.

Set `retention_days` at the top of your user `config.toml`, before any table headers. The default is `30`.
A positive integer removes older completed runs, timings and policy observations when offload opens the database.
Use `retention_days = 0` for live tracking only: existing history is cleared on next open and new runs are discarded
on completion. Use `retention_days = "forever"` to keep history without an age limit. Pruning never releases
unconfirmed reservations or changes remote snapshot lifetimes.

## Security

- **Trust the destination.** The bundle includes Git history reachable from `HEAD`, tracked edits and non-ignored
  untracked files. Deleting a secret in a later commit doesn't remove it from history. Jobs can also send changes
  back to your machine. Both fetch flags replace local files without checking for concurrent edits. Retained artifacts
  are separate per run even when runs write to the same worktree.
- **Limit what jobs can access.** Build scripts and dependencies run with the job's permissions. Keep credentials
  out of images, snapshots and build accounts. SSH jobs share the remote user's permissions and are not sandboxes.
- **Check Kubernetes isolation.** offload disables automatic service account token mounting in its build pods.
  The client can create Jobs and execute commands in pods in the build namespace. Use a dedicated namespace.
  The example policy requires a network plugin that enforces NetworkPolicy. It selects `app: offload` pods,
  permits DNS to `kube-system` and allows outbound IPv4 traffic outside the three RFC 1918 ranges. It does not
  block all internal services or link-local metadata endpoints. Check routing and other policies before use.

## Development

`scripts/ci-checks.sh` runs formatting, clippy and the tests, which run the whole flow against fakes of `kubectl`, the
Modal helper and `ssh` in `tests/`. CI runs the same script.

## License

MIT; see [LICENSE](LICENSE).
