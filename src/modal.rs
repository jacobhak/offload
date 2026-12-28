use crate::backend::{Job, check_platform};
use crate::config::{Os, cache_dir};
use crate::git;
use crate::port::{
    FORWARD_TIMEOUT, PortForwarder, PortSpec, capture_stderr, drain_pipe, parse_modal_line, stderr_text,
    wait_for_bindings,
};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Stdio;
use tokio::io::BufReader;
use tokio::process::Command;

const SCRIPT: &str = include_str!("offload-modal.py");

/// How many first-parent commits back a job looks for a base.
pub const BASE_DEPTH: usize = 100;

/// Every call to Modal goes through a Python helper run by uv (`$OFFLOAD_MODAL` replaces it in tests).
#[derive(Debug, Clone)]
pub struct Modal {
    bin: String,
    pre: Vec<String>,
    base: Vec<String>,
    base_scope: Option<String>,
}

impl Modal {
    pub fn new(app: &str, environment: Option<&str>, destination: Option<&str>) -> Result<Modal> {
        let (bin, pre) = match helper_override() {
            Some(bin) => (bin, Vec::new()),
            None => {
                let path = write_script()?;
                let pre = ["run", "--quiet", "--script"].map(String::from).into_iter();
                ("uv".to_string(), pre.chain([path.to_string_lossy().into_owned()]).collect())
            }
        };
        let base = helper_args(app, environment);
        let base_scope = destination.map(|name| format!("{app}:{name}"));
        Ok(Modal { bin, pre, base, base_scope })
    }

    pub(crate) fn doctor_commands(app: &str, environment: Option<&str>) -> (Command, Command) {
        let (runner, mut probe) = match helper_override() {
            Some(bin) => (Command::new(&bin), Command::new(bin)),
            None => {
                let mut probe = Command::new("python3");
                // Do not install dependencies, write bytecode, or import from the worktree.
                probe.args(["-B", "-P", "-c", SCRIPT]);
                (Command::new("uv"), probe)
            }
        };
        probe.args(helper_args(app, environment)).arg("doctor");
        (runner, probe)
    }

    /// A helper command that dies with the future that waits for it.
    fn command<S: AsRef<str>>(&self, args: &[S]) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.args(&self.pre).args(&self.base).args(args.iter().map(AsRef::as_ref)).kill_on_drop(true);
        cmd
    }

    /// Runs a helper verb for its stdout; a failure carries the helper's stderr.
    async fn output(&self, args: &[&str], what: &str) -> Result<String> {
        let out = self
            .command(args)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("cannot run {}", self.bin))?;
        if !out.status.success() {
            bail!("{what}: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Creates the sandbox; returns its id.
    pub async fn create(&self, job: &Job<'_>) -> Result<(String, bool)> {
        let r = job.resources;
        let mut args: Vec<String> =
            ["create", "--name", job.name, "--image", job.image, "--workdir", job.workdir].map(String::from).into();
        args.extend([
            "--cpu".into(),
            r.cpu.to_string(),
            "--memory-mib".into(),
            r.memory_mib.to_string(),
            "--cargo-jobs".into(),
            r.cargo_jobs.to_string(),
            "--timeout".into(),
            r.timeout.to_string(),
        ]);
        if let Some(base) = job.base {
            args.extend(["--base".into(), base.to_string()]);
        }
        for &port in job.ports {
            args.extend(["--port".into(), port.to_string()]);
        }
        let out = self
            .command(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("cannot run {}", self.bin))?
            .wait_with_output()
            .await?;
        if !out.status.success() {
            bail!("cannot start the job");
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut lines = stdout.trim().lines();
        let id = lines.next().unwrap_or_default();
        if !id.starts_with("sb-") || !id[3..].bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') || id.len() <= 3 {
            bail!("create did not return a sandbox id");
        }
        Ok((id.into(), lines.next() == Some("warm-base")))
    }

    pub async fn check_platform(&self, id: &str) -> Result<()> {
        if self.base_scope.is_some() {
            check_platform(self.exec(id, false, &["uname".into(), "-sm".into()]), Os::Linux, "amd64").await?;
        }
        Ok(())
    }

    pub fn exec(&self, id: &str, stdin: bool, args: &[String]) -> Command {
        let mut cmd = self.command(&["exec"]);
        if stdin {
            cmd.arg("-i");
        }
        cmd.arg(id).arg("--").args(args);
        cmd
    }

    /// Bridges Modal sandbox `encrypted_ports` tunnels to `127.0.0.1` via the Python helper.
    pub async fn forward(&self, id: &str, ports: &[PortSpec]) -> Result<PortForwarder> {
        let mut args = vec!["forward".to_string(), id.to_string()];
        args.extend(ports.iter().map(PortSpec::to_string));
        let mut child = self
            .command(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("cannot run {}", self.bin))?;
        let mut stdout = BufReader::new(child.stdout.take().context("no stdout")?);
        let (stderr, stderr_drain) = capture_stderr(child.stderr.take().context("no stderr")?);
        let bound =
            match tokio::time::timeout(FORWARD_TIMEOUT, wait_for_bindings(&mut stdout, ports.len(), parse_modal_line))
                .await
            {
                Ok(Ok(bound)) => bound,
                Ok(Err(e)) => {
                    let _ = child.wait().await;
                    let _ = stderr_drain.await;
                    let err = stderr_text(&stderr);
                    if err.is_empty() {
                        bail!("cannot forward ports to sandbox {id}: {e}");
                    }
                    bail!("cannot forward ports to sandbox {id}: {err}");
                }
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = stderr_drain.await;
                    let err = stderr_text(&stderr);
                    if err.is_empty() {
                        bail!("timed out waiting for Modal port forwarding on sandbox {id}");
                    }
                    bail!("timed out waiting for Modal port forwarding on sandbox {id}: {err}");
                }
            };
        Ok(PortForwarder::new(bound, child, None, stderr, drain_pipe(stdout), stderr_drain))
    }

    /// Best effort: a sandbox that is already gone is what the caller wants.
    pub async fn stop(&self, name: &str) {
        let _ = self
            .command(&["terminate", name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    pub async fn stop_confirmed(&self, id: &str) -> Result<()> {
        self.output(&["terminate-id", id], "cannot confirm sandbox termination").await?;
        Ok(())
    }

    /// The newest recorded base among `rev`'s first-parent commits. A failed lookup never fails the job.
    pub async fn find_base(&self, root: &Path, rev: &str, repo: &str, image: &str) -> Option<(String, String)> {
        let shas = match git::first_parents(root, rev, BASE_DEPTH).await {
            Ok(shas) if !shas.is_empty() => shas,
            Ok(_) => return None,
            Err(e) => {
                eprintln!("offload: cannot look up a base: {e:#}");
                return None;
            }
        };
        let repo = self.base_key(repo);
        let mut args = vec!["base-get", &repo];
        args.extend(shas.iter().map(String::as_str));
        let found = match self.output(&args, "cannot look up a base").await {
            Ok(out) => out,
            Err(e) => {
                eprintln!("offload: {e:#}");
                return None;
            }
        };
        match found.split_once(' ') {
            Some((sha, id)) => {
                eprintln!("offload: starting from the base of {}", &sha[..sha.len().min(12)]);
                Some((sha.to_string(), id.trim().to_string()))
            }
            None => {
                eprintln!("offload: no base found; starting from {image}");
                None
            }
        }
    }

    /// Snapshots the sandbox's filesystem; returns the image id.
    pub async fn snapshot(&self, id: &str) -> Result<String> {
        self.output(&["snapshot", id], "cannot snapshot the job").await
    }

    pub async fn put_base(&self, repo: &str, sha: &str, image: &str) -> Result<()> {
        self.output(&["base-put", &self.base_key(repo), sha, image], "cannot record the base").await?;
        Ok(())
    }

    fn base_key(&self, repo: &str) -> String {
        self.base_scope.as_ref().map_or_else(|| repo.into(), |scope| format!("{scope}:{repo}"))
    }
}

fn helper_override() -> Option<String> {
    std::env::var("OFFLOAD_MODAL").ok().filter(|b| !b.is_empty())
}

fn helper_args(app: &str, environment: Option<&str>) -> Vec<String> {
    let mut base = vec!["--app".to_string(), app.to_string()];
    if let Some(e) = environment {
        base.extend(["--env".to_string(), e.to_string()]);
    }
    base
}

/// The helper lives in the cache dir, named by version, and is rewritten when its content differs.
fn write_script() -> Result<std::path::PathBuf> {
    let dir = cache_dir();
    let path = dir.join(format!("offload-modal-{}.py", env!("CARGO_PKG_VERSION")));
    if std::fs::read_to_string(&path).is_ok_and(|text| text == SCRIPT) {
        return Ok(path);
    }
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!(".offload-modal-{}.tmp", std::process::id()));
        std::fs::write(&tmp, SCRIPT)?;
        std::fs::rename(&tmp, &path)
    };
    write().with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}
