use crate::config::{BackendConfig, Destination, Os, Placement, Resources, normalize_arch};
use crate::kube::{Kube, PodWait};
use crate::modal::Modal;
use crate::port::{PortForwarder, PortSpec};
use crate::ssh::Ssh;
use anyhow::{Result, bail};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Worktree-scoped incremental build cache settings for a job.
pub struct JobCache<'a> {
    pub key: &'a str,
    pub paths: &'a [String],
    pub preferred_node: Option<&'a str>,
}

/// What a backend needs to start a job.
pub struct Job<'a> {
    pub name: &'a str,
    pub run_id: &'a str,
    pub image: &'a str,
    pub workdir: &'a str,
    pub arch: &'a [String],
    pub placement: &'a Placement,
    pub resources: &'a Resources,
    /// A warm base to start from instead of `image`.
    pub base: Option<&'a str>,
    /// Remote ports to expose at job creation (used by Modal's encrypted_ports).
    pub ports: &'a [u16],
    /// Incremental worktree cache settings, when enabled for this run.
    pub cache: Option<JobCache<'a>>,
}

/// Where jobs run. Methods dispatch on the variant; the futures are not boxed.
pub enum Backend {
    Kube(Kube),
    Modal(Modal),
    Ssh(Ssh),
}

fn uname_os(os: Os) -> &'static str {
    match os {
        Os::Linux => "Linux",
        Os::Macos => "Darwin",
    }
}

pub(crate) fn platform_matches(platform: &str, os: Os, arch: Option<&str>) -> bool {
    let mut fields = platform.split_whitespace();
    fields.next() == Some(uname_os(os))
        && fields.next().and_then(normalize_arch).is_some_and(|got| arch.is_none_or(|want| got == want))
        && fields.next().is_none()
}

pub(crate) async fn check_platform(mut cmd: Command, os: Os, arch: &str) -> Result<()> {
    let out = cmd.stdin(Stdio::null()).output().await?;
    if !out.status.success() {
        bail!("cannot check remote platform: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let platform = String::from_utf8_lossy(&out.stdout);
    if !platform_matches(&platform, os, Some(arch)) {
        bail!("remote platform is {:?}, expected {} {arch}", platform.trim(), uname_os(os));
    }
    Ok(())
}

impl Backend {
    pub fn new(destination: &Destination) -> Result<Backend> {
        Ok(match &destination.backend {
            BackendConfig::Kubernetes { kubeconfig, context, namespace, cache_host_path, .. } => {
                Backend::Kube(Kube::new(kubeconfig, context.as_deref(), namespace, cache_host_path.clone()))
            }
            BackendConfig::Modal { app, environment } => Backend::Modal(Modal::new(
                app,
                environment.as_deref(),
                destination.is_named().then_some(destination.name.as_str()),
            )?),
            BackendConfig::Ssh { config, os, arch } => {
                Backend::Ssh(Ssh::new(config, *os, *arch, destination.limits.is_some()))
            }
        })
    }

    pub async fn preflight(&self) -> Result<()> {
        match self {
            Backend::Ssh(s) => s.check_platform().await,
            _ => Ok(()),
        }
    }

    pub fn kube_cache_enabled(&self) -> bool {
        matches!(self, Backend::Kube(k) if k.cache_host_path().is_some())
    }

    pub fn cache_enabled(&self) -> bool {
        matches!(self, Backend::Ssh(_)) || self.kube_cache_enabled()
    }

    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Kube(_) => "kubernetes",
            Self::Modal(_) => "modal",
            Self::Ssh(_) => "ssh",
        }
    }

    pub(crate) fn worker<'a>(&'a self, target: &'a str) -> Option<&'a str> {
        match self {
            Self::Kube(_) => None,
            Self::Modal(_) => Some(target),
            Self::Ssh(ssh) => Some(ssh.host()),
        }
    }

    /// Returns the acknowledged resource's identity and whether a warm image was used.
    pub async fn create(&self, job: &Job<'_>, on_cache: impl FnMut(Option<Duration>)) -> Result<(String, bool)> {
        match self {
            Backend::Kube(k) => {
                k.create(&crate::job::spec(job, k.cache_host_path())).await?;
                Ok((job.name.into(), false))
            }
            Backend::Modal(m) => m.create(job).await,
            Backend::Ssh(s) => Ok((s.create(job, on_cache).await?, false)),
        }
    }

    /// Returns what `exec` addresses (pod name, sandbox id, or SSH directory) and, on Kubernetes, the assigned node.
    pub async fn ready(&self, created: String, on_pending: impl FnMut(PodWait)) -> Result<(String, Option<String>)> {
        match self {
            Backend::Kube(k) => k.wait_running(&created, on_pending).await,
            Backend::Modal(m) => {
                m.check_platform(&created).await?;
                Ok((created, None))
            }
            Backend::Ssh(_) => Ok((created, None)),
        }
    }

    pub fn exec(&self, target: &str, stdin: bool, args: &[String]) -> Command {
        match self {
            Backend::Kube(k) => k.exec(target, stdin, args),
            Backend::Modal(m) => m.exec(target, stdin, args),
            Backend::Ssh(s) => s.exec(target, stdin, args),
        }
    }

    pub async fn forward(&self, target: &str, ports: &[PortSpec]) -> Result<PortForwarder> {
        match self {
            Backend::Kube(k) => k.forward(target, ports).await,
            Backend::Modal(m) => m.forward(target, ports).await,
            Backend::Ssh(s) => s.forward(ports).await,
        }
    }

    /// What the user's command is run through: the SSH wrapper, and nothing elsewhere.
    pub fn wrapper(&self) -> &[String] {
        match self {
            Backend::Ssh(s) => s.wrapper(),
            Backend::Kube(_) | Backend::Modal(_) => &[],
        }
    }

    /// Best effort, by job name.
    pub async fn stop(&self, name: &str) {
        match self {
            Backend::Kube(k) => k.stop(name).await,
            Backend::Modal(m) => m.stop(name).await,
            Backend::Ssh(s) => s.stop(name).await,
        }
    }

    pub async fn stop_confirmed(&self, name: &str, created: &str) -> Result<()> {
        match self {
            Backend::Kube(k) => k.stop_confirmed(name).await,
            Backend::Modal(m) => m.stop_confirmed(created).await,
            Backend::Ssh(s) => s.stop_confirmed(name).await,
        }
    }

    /// The job lost its machine to a higher-priority workload. CPU sandboxes on Modal are not preempted.
    pub async fn preempted(&self, name: &str) -> bool {
        match self {
            Backend::Kube(k) => k.preempted(name).await,
            Backend::Modal(_) | Backend::Ssh(_) => false,
        }
    }

    /// The newest base on `rev`'s first-parent history: `(commit, image id)`. Kubernetes has none.
    pub async fn find_base(&self, root: &Path, rev: &str, repo: &str, image: &str) -> Option<(String, String)> {
        match self {
            Backend::Kube(_) | Backend::Ssh(_) => None,
            Backend::Modal(m) => m.find_base(root, rev, repo, image).await,
        }
    }

    /// A command that failed with `code` and printed `last` last on stderr ended because the connection did, not
    /// because the command ran and failed.
    pub fn connection_lost(&self, code: i32, last: &str) -> bool {
        match self {
            Backend::Kube(_) | Backend::Modal(_) => !last.starts_with("command terminated with exit code"),
            Backend::Ssh(_) => code == 255,
        }
    }
}
