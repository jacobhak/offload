# Backend setup

For [named destinations](fleet.md#named-destinations), put backend settings under the destination in your user
config. The top-level `config.toml` examples below are for use without a named fleet.

## SSH

A [named SSH destination](fleet.md#named-destinations) can be a Linux or macOS host. Each job gets a directory
on the host, not a sandbox. Use a dedicated, unprivileged account without credentials. The host needs bash, git,
tar and the tools your build uses, including rustup if the repository pins a Rust toolchain. Login must work
without a prompt (`BatchMode`). Check it with `offload doctor --destination NAME --connect`.

### macOS jobs over SSH

Without a named fleet, `offload run --os macos -- <command>` runs the command on a Mac over SSH instead of
using the Linux backend. Add to `config.toml`:

```toml
[ssh.macos]
host = "mac-offload"            # required: an ssh destination (a Host alias in ~/.ssh/config)
dir = "offload"                 # default; job directories go under $HOME/<dir> on that host (relative, no ..)
env = { RUSTC_WRAPPER = "sccache" }   # optional: exported in every job
# wrapper = ["build-queue", "--"]     # optional: the command is appended to your wrapper
```

In this configuration `--os macos` does not take `--arch` and ignores `image`. Offload adds `~/.cargo/bin`,
`/opt/homebrew/bin` and `/usr/local/bin` to `PATH`. Programs named in `env` must be on that path. Omit the
`env` line if the Mac doesn't have `sccache`. Exit status 255 is read as a lost connection.
`offload warm` is Linux only.

`wrapper` runs only the command itself through a program on the Mac, for example one that makes jobs queue for a free
slot; copying the worktree in and the results out does not wait for it. A cancelled run ends the wrapper with the rest
of the command's process group.

## Kubernetes

### The cluster

[deploy/kubernetes.yml](../deploy/kubernetes.yml) creates the `offload` namespace, a low priority class for builds, a
quota, a namespace-scoped Role for the client and an example network policy for build pods.
Apply it, then label the nodes that may run builds:

```sh
kubectl apply -f deploy/kubernetes.yml
kubectl label node <node>... offload/build=true
```

Jobs tolerate the taint `offload/build=dedicated:NoSchedule` by default, so dedicated build nodes can carry it to
keep other pods off. Size the quota in the manifest to your nodes.

With `cache_host_path`, also apply [deploy/cache-prune.yml](../deploy/cache-prune.yml): the kubelet does not count a
`hostPath` toward the node's storage, so an unbounded cache fills the node until pods are evicted for DiskPressure.
It keeps the cache under `CAP_GB` (40 by default) on every build node, removing the least recently used worktree
keys first and never one used in the last 2 hours. Set the cap well below the node's free space.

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
To start warm, the image can carry a `target/` built at that path from a commit of main (see [DESIGN.md](../DESIGN.md#reusing-build-output)).

### config.toml

```toml
registry = "registry.example.com"          # required: prefixed to a repository's image
kubeconfig = "~/.config/offload/kubeconfig" # default
# context = "..."                            # default: the kubeconfig's current context
# namespace = "offload"                      # default
# cache_host_path = "/var/cache/offload"     # optional: node-local dir for worktree cache_paths (requires relaxing baseline PSS)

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
# cache_paths = ["target"]           # optional: relative build-output paths preserved per worktree across runs (--no-cache skips)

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
