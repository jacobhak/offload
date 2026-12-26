# offload

**Run builds and tests on another machine, straight from your Git worktree.**

When several coding agents build and test at once, they compete for CPU, memory and disk.
With offload, they can share a development machine without running every build on it.

```sh
offload run -- cargo test
offload run -- npm run build
offload run --os macos -- cargo test
```

## What offload isn't

- **CI.** Test the edits in your worktree before you commit or push.
- **A remote development environment.** Send individual commands rather than opening a remote workspace.
- **A build system.** Keep your existing build commands and scripts.
- **A compute provider.** Bring your own SSH host, Kubernetes cluster or Modal account.

## What happens when you run a command

Offload sends a snapshot of your worktree, including uncommitted edits and non-ignored untracked files.
The command runs in a fresh checkout. Output streams back as it runs, and you get the command's exit status.

If a command like `cargo fmt` changes source files, offload applies the changes to your worktree. If you edited
any of those files in the meantime, offload keeps the whole result [for inspection](docs/runs.md#when-a-run-does-not-apply)
instead. To bring back ignored build output, use [`--fetch`](docs/runs.md#fetching-build-output-and-choosing-an-architecture).
To reach a dev server or API running inside a job from `127.0.0.1`, use [`--port`](docs/runs.md#forwarding-ports).

Starting a job and transferring the checkout take time. A short command may be faster on the development machine.
See [how it works](DESIGN.md) and read the [security notes](#security) before sending a repository.

## Install

[Releases](https://github.com/jacobhak/offload/releases) have statically linked binaries for Linux x86_64 and arm64,
and binaries for macOS on Apple Silicon. With the [GitHub CLI](https://cli.github.com/) (a version with
`gh attestation`):

```sh
tag=v0.3.0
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

Install `git` and the [client tools for your backend](#from-one-host-to-a-fleet) alongside offload.

## First run on a Mac over SSH

With a [Mac set up for builds](docs/backends.md#macos-jobs-over-ssh), check that `ssh -o BatchMode=yes mac-build git --version`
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

Expect a detached checkout: your edits are part of the snapshot commit. If setup fails, run
[`offload doctor --os macos --connect`](docs/runs.md#diagnose-setup).

## Using offload with coding agents

Tell the agent which commands to send and when. For a Rust project with Cargo on the Mac, try:

> Run `offload run --os macos -- cargo test` after each change and summarize any failures.

Use `offload ps` to see what's running and `offload history` to see [outcomes and timings](docs/runs.md#local-run-history).
For structured output, `offload run --os macos --json -- cargo test` emits [live events](docs/runs.md#live-run-events).

## From one host to a fleet

| Backend | Where each command runs | What the client needs besides Git |
| --- | --- | --- |
| [SSH](docs/backends.md#ssh) | A job directory on a Linux or macOS build host | `ssh` |
| [Kubernetes](docs/backends.md#kubernetes) | A Linux Job using your repository's image | `kubectl` |
| [Modal](docs/backends.md#modal) | A Linux sandbox, optionally starting from a [warm snapshot](docs/backends.md#warm-bases) | `uv` and Modal credentials |

With [named destinations](docs/fleet.md#named-destinations), you decide which clones can use each destination.
Pin a command with `offload run --destination mac-build -- cargo test` or configure
[automatic routing](docs/fleet.md#routing-policy) to try another destination when one is busy.
[Concurrency limits](docs/fleet.md#operational-limits) let agents sharing a local state database queue for slots.

## Reference

- [Backend setup](docs/backends.md): host requirements, cluster setup, images and warm bases.
- [Configuration and fleets](docs/fleet.md): repository access, resource limits, recovery and routing policy.
- [Running commands](docs/runs.md): diagnostics, events, artifacts, conflicts and run history.

## Security

This is an early-stage tool. CI tests the three backends with stand-ins, not live infrastructure.

- **Trust the destination.** Offload sends Git history reachable from `HEAD`, tracked edits and non-ignored
  untracked files. Deleting a secret in a later commit doesn't remove it from history. Jobs can also send changes
  back to your machine. Both fetch flags replace local files without checking for concurrent edits. Retained artifacts
  are separate per run even when runs write to the same worktree.
- **Limit what jobs can access.** Build scripts and dependencies run with the job's permissions. Keep credentials
  out of images, snapshots and build accounts. SSH jobs share the remote user's permissions and are not sandboxes.
- **Check Kubernetes isolation.** offload disables automatic service account token mounting in its build pods.
  The client can create Jobs, execute commands and forward ports to pods in the build namespace. Use a dedicated namespace.
  The example policy requires a network plugin that enforces NetworkPolicy. It selects `app: offload` pods,
  permits DNS to `kube-system` and allows outbound IPv4 traffic outside the three RFC 1918 ranges. It does not
  block all internal services or link-local metadata endpoints. Check routing and other policies before use.

## Development

`scripts/ci-checks.sh` runs formatting, clippy and the tests, which run the whole flow against fakes of `kubectl`, the
Modal helper and `ssh` in `tests/`. CI runs the same script.

## License

MIT; see [LICENSE](LICENSE).
