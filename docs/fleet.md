# Configuration and fleets

## Configuration

Two files configure offload:

- `~/.config/offload/config.toml` (`$XDG_CONFIG_HOME` is honoured): the destinations, how to reach them, and which
  local clones may use them.
- `offload.toml` at a repository's root: what that repository's jobs run in and what they get.

Repositories need an `origin` remote. Kubernetes and Modal jobs check out at `/home/runner/_work/<repo>/<repo>`,
where `<repo>` is the last segment of the `origin` URL without `.git`. CI can use the same path to make build output
reusable. SSH jobs check out in their per-job directories.

When a repository has a `rust-toolchain.toml`, the job runs `rustup toolchain install` after checking it out.

### Named destinations

To use a fleet, put `[destinations]` tables in your **user** config instead of the
[legacy backend settings](backends.md).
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
