# offload

`offload run -- <command>` runs a build or test command in a short-lived job on another machine, with the current
worktree (uncommitted and untracked files included) copied in as a git bundle. Output streams back, the exit status is
the command's, and files the command changed (`cargo fmt`, generated code) come back as a bundle and are applied to the
worktree when the files it touched are unchanged since the snapshot.

It is meant for coding agents: many agents can share one development machine when their builds run elsewhere. Jobs run
on one of three backends:

- **Kubernetes**: a Job per command on labelled build nodes, reached with `kubectl`.
- **Modal**: a sandbox per command, with warm bases kept as filesystem snapshots.
- **A Mac over ssh** (`--os macos`), for builds that need macOS.

Unlike a CI run, a job needs no commit or push from you. Unlike a bare SSH command, it runs against a snapshot
of your local edits and brings changes back. See [DESIGN.md](DESIGN.md) for how that works.

This is an early-stage tool. CI tests the three backends with stand-ins, not live infrastructure.
Read the [security notes](#security) before sending a repository to a remote machine.

## Install

```sh
cargo install --locked --git https://github.com/jacobhak/offload
```

offload needs `git` on the machine it runs on, plus `kubectl` for Kubernetes, [uv](https://docs.astral.sh/uv/) for
Modal, or `ssh` for a Mac.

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

- `~/.config/offload/config.toml` (`$XDG_CONFIG_HOME` is honoured): the backend and how to reach it, for every
  repository on this machine.
- `offload.toml` at a repository's root: what that repository's jobs run in and what they get.

Repositories need an `origin` remote. Linux jobs check out at `/home/runner/_work/<repo>/<repo>`, where `<repo>`
is the last segment of the `origin` URL without `.git`. CI can use the same path to make build output reusable.

When a repository has a `rust-toolchain.toml`, the job runs `rustup toolchain install` after checking it out.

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
# cpu = 1                  # requested; no CPU limit (on Modal, bursts up to cargo_jobs CPUs)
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

## Fetching build output and choosing an architecture

Only files git would track come back as changes. A build's output normally sits in an ignored directory (`target/`),
so name what you want with `--fetch`, once per file or directory (relative to the worktree):

```sh
offload run --arch arm64 --fetch target/release/widget -- cargo build --release
```

When the command succeeds, each `--fetch` path is copied out of the job's checkout over the worktree, replacing what is
there; when it fails nothing is fetched, and a path the job did not produce fails the run. Paths must stay inside the
worktree.

`--arch amd64|arm64` (`x86_64` and `aarch64` also work) narrows the nodes a job may land on to one of the
architectures `offload.toml` lists, so a binary built for fetching runs on the machine that fetches it. It is refused
before a job starts when `offload.toml` does not list that architecture.

## macOS jobs over ssh

`offload run --os macos -- <command>` runs the command on a Mac over ssh instead of in a pod. Add to `config.toml`:

```toml
[ssh.macos]
host = "mac-offload"            # required: an ssh destination (a Host alias in ~/.ssh/config)
dir = "offload"                 # default; job directories go under $HOME/<dir> on that host (relative, no ..)
env = { RUSTC_WRAPPER = "sccache" }   # optional: exported in every job
# wrapper = ["build-queue", "--"]     # optional: the command is appended to your wrapper
```

The worktree goes in, output streams back, and changes and `--fetch` paths come back as for Kubernetes. `--os macos` does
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

## Security

- **Trust the destination.** The bundle includes Git history reachable from `HEAD`, tracked edits and non-ignored
  untracked files. Deleting a secret in a later commit doesn't remove it from history. Jobs can also send changes
  back to your machine. `--fetch` replaces local paths without checking for concurrent edits.
- **Limit what jobs can access.** Build scripts and dependencies run with the job's permissions. Keep credentials
  out of images, snapshots and build accounts. SSH jobs share the Mac user's permissions and are not sandboxes.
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
