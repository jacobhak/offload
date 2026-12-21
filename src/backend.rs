use crate::config::{BackendConfig, Os, Placement, Resources, User};
use crate::kube::Kube;
use crate::modal::Modal;
use crate::ssh::Ssh;
use anyhow::Result;
use std::path::Path;
use tokio::process::Command;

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
}

/// Where jobs run. Methods dispatch on the variant; the futures are not boxed.
pub enum Backend {
    Kube(Kube),
    Modal(Modal),
    Ssh(Ssh),
}

impl Backend {
    /// The backend for jobs on `os`: the configured one for Linux, the `[ssh.macos]` host for macOS.
    pub fn new(user: &User, os: Os) -> Result<Backend> {
        if os == Os::Macos {
            let Some(ssh) = &user.ssh_macos else { anyhow::bail!("~/.config/offload/config.toml has no [ssh.macos]") };
            return Ok(Backend::Ssh(Ssh::new(ssh)));
        }
        Ok(match &user.backend {
            BackendConfig::Kubernetes { kubeconfig, context, namespace, .. } => {
                Backend::Kube(Kube::new(kubeconfig, context.as_deref(), namespace))
            }
            BackendConfig::Modal { app, environment } => Backend::Modal(Modal::new(app, environment.as_deref())?),
        })
    }

    /// Creates the job and waits until it can run commands; returns what `exec` addresses (pod name / sandbox id).
    pub async fn start(&self, job: &Job<'_>) -> Result<String> {
        match self {
            Backend::Kube(k) => k.start(job).await,
            Backend::Modal(m) => m.start(job).await,
            Backend::Ssh(s) => s.start(job).await,
        }
    }

    pub fn exec(&self, target: &str, stdin: bool, args: &[String]) -> Command {
        match self {
            Backend::Kube(k) => k.exec(target, stdin, args),
            Backend::Modal(m) => m.exec(target, stdin, args),
            Backend::Ssh(s) => s.exec(target, stdin, args),
        }
    }

    /// What the user's command is run through: `[ssh.macos] wrapper`, and nothing elsewhere.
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

    /// The job lost its machine to a higher-priority workload. CPU sandboxes on Modal are not preempted.
    pub async fn preempted(&self, name: &str) -> bool {
        match self {
            Backend::Kube(k) => k.preempted(name).await,
            Backend::Modal(_) | Backend::Ssh(_) => false,
        }
    }

    /// The newest base on HEAD's first-parent history: `(commit, image id)`. Kubernetes has none.
    pub async fn find_base(&self, root: &Path, repo: &str, image: &str) -> Option<(String, String)> {
        match self {
            Backend::Kube(_) | Backend::Ssh(_) => None,
            Backend::Modal(m) => m.find_base(root, repo, image).await,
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
