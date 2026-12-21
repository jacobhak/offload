use crate::backend::Job;
use crate::config::SshConfig;
use crate::run::quote;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// A Mac reached over ssh (`$OFFLOAD_SSH` replaces `ssh` in tests). A job is a directory `$HOME/<dir>/<name>` holding
/// `env` (sourced before every command), `work` (the checkout) and `pids` (one process group id per running command).
#[derive(Debug, Clone)]
pub struct Ssh {
    bin: String,
    host: String,
    dir: String,
    env: BTreeMap<String, String>,
    wrapper: Vec<String>,
}

impl Ssh {
    pub fn new(config: &SshConfig) -> Ssh {
        let bin = std::env::var("OFFLOAD_SSH").ok().filter(|b| !b.is_empty()).unwrap_or_else(|| "ssh".into());
        Ssh {
            bin,
            host: config.host.clone(),
            dir: config.dir.clone(),
            env: config.env.clone(),
            wrapper: config.wrapper.clone(),
        }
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

    /// Creates the job directory and its `env`; returns `<dir>/<name>`, which `exec` addresses.
    pub async fn start(&self, job: &Job<'_>) -> Result<String> {
        let j = self.job_dir(job.name);
        let mut env = format!(
            "export OFFLOAD_JOB_DIR={j}\n\
             export OFFLOAD_WORKDIR=\"$OFFLOAD_JOB_DIR\"/work\n\
             export CARGO_BUILD_JOBS={}\n\
             export PATH=\"$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\"\n",
            job.resources.cargo_jobs
        );
        for (k, v) in &self.env {
            env.push_str(&format!("export {k}={}\n", quote(v)));
        }
        let remote = format!("J={j}; mkdir -p \"$J/pids\" \"$J/work\" && cat > \"$J/env\"");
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

    /// Runs `args` in its own process group, so `stop` can end the whole tree; the status is the command's.
    pub fn exec(&self, target: &str, _stdin: bool, args: &[String]) -> Command {
        let argv: Vec<String> = args.iter().map(|a| quote(a)).collect();
        let remote = format!(
            ". \"$HOME\"/{}/env || exit 1; set -m; {} & g=$!; echo $g > \"$OFFLOAD_JOB_DIR/pids/$$\"; wait $g; rc=$?; \
             rm -f \"$OFFLOAD_JOB_DIR/pids/$$\"; exit $rc",
            quote(target),
            argv.join(" ")
        );
        self.command(&remote)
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
