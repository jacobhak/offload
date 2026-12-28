use crate::backend::{Job, check_platform};
use crate::config::{Os, SshConfig};
use crate::port::{BoundPort, FORWARD_TIMEOUT, PortForwarder, PortSpec, capture_stderr, drain_pipe, stderr_text};
use crate::run::quote;
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpListener;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

fn ssh_binary() -> String {
    std::env::var("OFFLOAD_SSH").ok().filter(|b| !b.is_empty()).unwrap_or_else(|| "ssh".into())
}

/// A host reached over ssh (`$OFFLOAD_SSH` replaces `ssh` in tests). A job is a directory `$HOME/<dir>/<name>` holding
/// `env` (sourced before every command), `work` (the checkout) and `pids` (one process group id per running command).
#[derive(Debug, Clone)]
pub struct Ssh {
    bin: String,
    host: String,
    dir: String,
    env: BTreeMap<String, String>,
    wrapper: Vec<String>,
    os: Os,
    arch: Option<&'static str>,
    limited: bool,
}

impl Ssh {
    pub fn new(config: &SshConfig, os: Os, arch: Option<&'static str>, limited: bool) -> Ssh {
        let bin = ssh_binary();
        Ssh {
            bin,
            host: config.host.clone(),
            dir: config.dir.clone(),
            env: config.env.clone(),
            wrapper: config.wrapper.clone(),
            os,
            arch,
            limited,
        }
    }

    pub(crate) fn doctor_command(config: &SshConfig) -> Command {
        let mut cmd = Command::new(ssh_binary());
        cmd.args([
            "-T",
            "-a",
            "-x",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "UpdateHostKeys=no",
            "-o",
            "CheckHostIP=no",
            "-o",
            "AddKeysToAgent=no",
            "-o",
            "ControlPath=none",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "PermitLocalCommand=no",
            "-o",
            "Tunnel=no",
            "-o",
            "ForkAfterAuthentication=no",
            "--",
            &config.host,
            "exec bash -c 'command -v git >/dev/null && command -v tar >/dev/null && uname -sm'",
        ]);
        cmd
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn wrapper(&self) -> &[String] {
        &self.wrapper
    }

    /// `ssh` running `script` under bash (`set -m` and the glob rules must not depend on the login shell), which
    /// dies with the future that waits for it.
    fn command(&self, script: &str) -> Command {
        let remote = format!("exec bash -c {}", quote(script));
        let mut cmd = Command::new(&self.bin);
        cmd.args(["-T", "-o", "BatchMode=yes", &self.host, &remote]).kill_on_drop(true);
        cmd
    }

    /// The job directory as a shell word.
    fn job_dir(&self, name: &str) -> String {
        format!("\"$HOME\"/{}/{}", quote(&self.dir), quote(name))
    }

    pub async fn check_platform(&self) -> Result<()> {
        if let Some(arch) = self.arch {
            check_platform(self.command("uname -sm"), self.os, arch).await?;
        }
        Ok(())
    }

    /// Creates the job directory and its `env`; returns `<dir>/<name>`, which `exec` addresses.
    pub async fn create(&self, job: &Job<'_>, mut on_cache: impl FnMut(Option<Duration>)) -> Result<String> {
        let j = self.job_dir(job.name);
        let mut env = format!(
            "export OFFLOAD_JOB_DIR={j}\n\
             export OFFLOAD_WORKDIR=\"$OFFLOAD_JOB_DIR\"/work\n\
             export CARGO_BUILD_JOBS={}\n\
             export PATH=\"$HOME/.cargo/bin:{}/usr/local/bin:$PATH\"\n",
            job.resources.cargo_jobs,
            if self.os == Os::Macos { "/opt/homebrew/bin:" } else { "" },
        );
        for (k, v) in &self.env {
            env.push_str(&format!("export {k}={}\n", quote(v)));
        }
        let exclusive = if self.limited { "mkdir -p \"${J%/*}\" && mkdir \"$J\" && " } else { "" };
        let cache_setup = if let Some(cache) = &job.cache
            && !cache.paths.is_empty()
        {
            let base_dir = format!("\"$HOME\"/{}", quote(&self.dir));
            let w = format!("{base_dir}/worktrees/{}", quote(cache.key));
            let inplace_env = format!("export OFFLOAD_WORKDIR={w}/work\nexport OFFLOAD_INPLACE=1");
            let paths = cache.paths.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
            let clone_cmd = if self.os == Os::Macos {
                r#"cp -cR "$W/work/$p" "$J/work/$p" 2>/dev/null || cp -R "$W/work/$p" "$J/work/$p" 2>/dev/null || true"#
            } else {
                r#"cp --reflink=auto -a "$W/work/$p" "$J/work/$p" 2>/dev/null || cp -a "$W/work/$p" "$J/work/$p" 2>/dev/null || true"#
            };
            format!(
                "; printf '%s\\n' offload:cache:start; W={w}; mkdir -p \"$W\"; \
                 if [ -d \"$W/lock\" ]; then \
                   owner=$(cat \"$W/lock/owner\" 2>/dev/null || true); \
                   if [ -n \"$owner\" ] && [ ! -d {base_dir}/\"$owner\" ]; then rm -rf \"$W/lock\"; fi; \
                 fi; \
                 if mkdir \"$W/lock\" 2>/dev/null; then \
                   printf '%s\\n' {} > \"$W/lock/owner\" && \
                   printf '%s\\n' \"$W\" > \"$J/worktree\" && \
                   mkdir -p \"$W/work\" && \
                   printf '%s\\n' {} >> \"$J/env\"; \
                 else \
                   for p in {paths}; do \
                     if [ -e \"$W/work/$p\" ]; then \
                       mkdir -p \"$J/work/$(dirname \"$p\")\" && {clone_cmd}; \
                     fi; \
                   done; \
                 fi; rc=$?; printf '%s\\n' offload:cache:end; exit \"$rc\"",
                quote(job.name),
                quote(&inplace_env),
            )
        } else {
            String::new()
        };
        let remote = format!("J={j}; {exclusive}mkdir -p \"$J/pids\" \"$J/work\" && cat > \"$J/env\"{cache_setup}");
        let mut child = self
            .command(&remote)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("cannot run {}", self.bin))?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        // A refused connection closes the pipe before the write; the exit status says why.
        let _ = stdin.write_all(env.as_bytes()).await;
        drop(stdin);
        let mut lines = BufReader::new(child.stdout.take().context("no stdout")?).split(b'\n');
        let follow = async {
            let mut start = None::<Instant>;
            while let Some(line) = lines.next_segment().await? {
                if line == b"offload:cache:start" {
                    start = Some(Instant::now());
                    on_cache(None);
                } else if line == b"offload:cache:end"
                    && let Some(start) = start.take()
                {
                    on_cache(Some(start.elapsed()));
                }
            }
            Ok(())
        };
        let (out, ()) = tokio::try_join!(child.wait_with_output(), follow)?;
        if !out.status.success() {
            bail!("cannot reach {}: {}", self.host, String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(format!("{}/{}", self.dir, job.name))
    }

    /// Runs `args` in its own process group and returns the command's exit status.
    pub fn exec(&self, target: &str, _stdin: bool, args: &[String]) -> Command {
        let argv = args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ");
        if self.limited {
            // Acquire before launching anything. Only a normally reaped, empty group releases the gate.
            let remote = format!(
                "J=\"$HOME\"/{}; mkdir \"$J/gate\" || exit 1; set -m; \
                 ( . \"$J/env\" && exec {argv} ) & g=$!; echo \"$g\" > \"$J/gate/pgid\"; wait \"$g\"; rc=$?; \
                 if kill -0 -- -\"$g\" 2>/dev/null; then echo 'offload: SSH process group is still active' >&2; exit 1; fi; \
                 rm \"$J/gate/pgid\" && rmdir \"$J/gate\" || exit 1; exit \"$rc\"",
                quote(target),
            );
            return self.command(&remote);
        }
        let remote = format!(
            ". \"$HOME\"/{}/env || exit 1; set -m; {} & g=$!; echo $g > \"$OFFLOAD_JOB_DIR/pids/$$\"; wait $g; rc=$?; \
             rm -f \"$OFFLOAD_JOB_DIR/pids/$$\"; exit $rc",
            quote(target),
            argv
        );
        self.command(&remote)
    }

    /// Opens an SSH `-L` tunnel for `ports` on `127.0.0.1` and waits until the connection and listeners are ready.
    pub async fn forward(&self, ports: &[PortSpec]) -> Result<PortForwarder> {
        let fixed: BTreeSet<u16> = ports.iter().filter(|p| p.local != 0).map(|p| p.local).collect();
        let mut listeners = Vec::new();
        let mut bound = Vec::with_capacity(ports.len());
        for spec in ports {
            let local = if spec.local == 0 {
                // Keep reservations open until all ephemeral ports are chosen so they are distinct and avoid `fixed`.
                loop {
                    let listener = TcpListener::bind(("127.0.0.1", 0)).context("cannot allocate local port")?;
                    let port = listener.local_addr()?.port();
                    listeners.push(listener);
                    if !fixed.contains(&port) {
                        break port;
                    }
                }
            } else {
                spec.local
            };
            bound.push(BoundPort { local, remote: spec.remote });
        }
        // OpenSSH cannot inherit pre-bound sockets, so there is a narrow handoff window caught by ExitOnForwardFailure.
        drop(listeners);

        let mut cmd = Command::new(&self.bin);
        // Disable ControlPath so a shared master cannot keep -L listeners alive after this child exits.
        cmd.args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ControlPath=none",
            "-o",
            "ClearAllForwardings=no",
            "-o",
            "ExitOnForwardFailure=yes",
        ]);
        for b in &bound {
            cmd.arg("-L").arg(format!("127.0.0.1:{}:127.0.0.1:{}", b.local, b.remote));
        }
        cmd.arg(&self.host)
            .arg("exec sh -c 'printf \"%s\\n\" OFFLOAD_FORWARD_READY; exec cat >/dev/null'")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().with_context(|| format!("cannot run {}", self.bin))?;
        let stdin = child.stdin.take().context("no stdin")?;
        let mut stdout = BufReader::new(child.stdout.take().context("no stdout")?);
        let (stderr, stderr_drain) = capture_stderr(child.stderr.take().context("no stderr")?);
        let ready = tokio::time::timeout(FORWARD_TIMEOUT, async {
            let mut line = String::new();
            loop {
                line.clear();
                let n = stdout.read_line(&mut line).await?;
                if n == 0 {
                    bail!("ssh exited before port forwarding was ready");
                }
                if line.trim() == "OFFLOAD_FORWARD_READY" {
                    return Ok(());
                }
            }
        })
        .await;
        match ready {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                drop(stdin);
                let _ = child.wait().await;
                let _ = stderr_drain.await;
                let err = stderr_text(&stderr);
                if err.is_empty() {
                    bail!("cannot forward ports over ssh to {}: {e}", self.host);
                }
                bail!("cannot forward ports over ssh to {}: {err}", self.host);
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = stderr_drain.await;
                let err = stderr_text(&stderr);
                if err.is_empty() {
                    bail!("timed out waiting for ssh port forwarding to {}", self.host);
                }
                bail!("timed out waiting for ssh port forwarding to {}: {err}", self.host);
            }
        }
        Ok(PortForwarder::new(bound, child, Some(stdin), stderr, drain_pipe(stdout), stderr_drain))
    }

    pub async fn stop_confirmed(&self, name: &str) -> Result<()> {
        let j = self.job_dir(name);
        let owner = quote(name);
        // Release the worktree lock only while we still own it and before renaming $J so another job
        // cannot reclaim the lock as stale and have it deleted underneath them.
        let remote = format!(
            "J={j}; mkdir \"$J/gate\" || exit 1; [ ! -e \"$J.stopped\" ] && \
             ( if [ -f \"$J/worktree\" ]; then W=$(cat \"$J/worktree\"); \
               [ \"$(cat \"$W/lock/owner\" 2>/dev/null)\" = {owner} ] && rm -rf \"$W/lock\"; fi; true ) && \
             mv \"$J\" \"$J.stopped\" && rm -rf \"$J.stopped\""
        );
        let out = self.command(&remote).stdin(Stdio::null()).output().await?;
        if !out.status.success() {
            bail!("cannot confirm SSH job cleanup: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// Best effort: ends every command of the job, then removes its directory.
    pub async fn stop(&self, name: &str) {
        let j = self.job_dir(name);
        let owner = quote(name);
        let remote = format!(
            "J={j}\n\
             for f in \"$J\"/pids/*; do [ -f \"$f\" ] && g=$(cat \"$f\") && [ -n \"$g\" ] && kill -TERM -- -\"$g\" 2>/dev/null; done\n\
             for f in \"$J\"/pids/*; do\n\
               [ -f \"$f\" ] || continue\n\
               g=$(cat \"$f\"); [ -n \"$g\" ] || continue\n\
               i=0\n\
               while [ \"$i\" -lt 25 ] && kill -0 -- -\"$g\" 2>/dev/null; do sleep 0.2; i=$((i + 1)); done\n\
               kill -0 -- -\"$g\" 2>/dev/null && kill -KILL -- -\"$g\" 2>/dev/null\n\
             done\n\
             if [ -f \"$J/worktree\" ]; then W=$(cat \"$J/worktree\"); [ \"$(cat \"$W/lock/owner\" 2>/dev/null)\" = {owner} ] && rm -rf \"$W/lock\"; fi\n\
             rm -rf \"$J\"; true"
        );
        let _ = self.command(&remote).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().await;
    }
}
