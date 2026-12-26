use crate::backend::{Job, check_platform};
use crate::config::{Os, SshConfig};
use crate::run::quote;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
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
    pub async fn create(&self, job: &Job<'_>) -> Result<String> {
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
        let remote = format!("J={j}; {exclusive}mkdir -p \"$J/pids\" \"$J/work\" && cat > \"$J/env\"");
        let mut child = self
            .command(&remote)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("cannot run {}", self.bin))?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        // A refused connection closes the pipe before the write; the exit status says why.
        let _ = stdin.write_all(env.as_bytes()).await;
        drop(stdin);
        let out = child.wait_with_output().await?;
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

    pub async fn stop_confirmed(&self, name: &str) -> Result<()> {
        let j = self.job_dir(name);
        // Rename with the gate still held so a delayed exec cannot enter during directory removal.
        let remote = format!(
            "J={j}; mkdir \"$J/gate\" || exit 1; [ ! -e \"$J.stopped\" ] && \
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
             rm -rf \"$J\"; true"
        );
        let _ = self.command(&remote).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().await;
    }
}
