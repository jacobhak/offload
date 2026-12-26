use crate::backend::platform_matches;
use crate::config::{BackendConfig, Destination, Os, Rejected, RepoRequest, User, repo_name};
use crate::{git, kube::Kube, modal::Modal, ssh::Ssh, state};
use rustix::fs::{Access, access};
use serde::Serialize;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::{Instant, timeout_at};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROBE_OUTPUT: usize = 4096;
type CheckResult = Result<(), &'static str>;

#[derive(Serialize)]
struct Report {
    version: u8,
    ok: bool,
    destination: Option<Selected>,
    checks: Vec<Check>,
}

#[derive(Serialize)]
struct Selected {
    name: String,
    backend: &'static str,
    os: Os,
    arch: Option<Vec<String>>,
}

#[derive(Serialize)]
struct Check {
    id: &'static str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
}

impl Report {
    fn add(&mut self, id: &'static str, result: CheckResult) {
        self.ok &= result.is_ok();
        let status = if result.is_ok() { "ok" } else { "error" };
        self.checks.push(Check { id, status, code: result.err() });
    }
}

pub async fn check(name: Option<&str>, os: Option<Os>, arch: Option<&str>, connect: bool) -> anyhow::Result<i32> {
    let mut report = Report { version: 1, ok: true, destination: None, checks: Vec::new() };
    let user = User::load_if_present();
    let user_result = match &user {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err("missing_user_config"),
        Err(e) if e.downcast_ref::<io::Error>().is_some() => Err("unreadable_user_config"),
        Err(_) => Err("invalid_user_config"),
    };
    report.add("user_config", user_result);
    let user = user.ok().flatten();
    if let Some(User::Fleet { policy: Some(policy), .. }) = &user {
        report.add("policy", policy.valid().then_some(()).ok_or("invalid_policy"));
    }

    let destination = user.as_ref().and_then(|user| {
        let selected = select(user, name, os);
        report.add("destination", selected.map(|_| ()));
        selected.ok()
    });
    if let Some(d) = destination {
        let backend = match d.backend {
            BackendConfig::Kubernetes { .. } => "kubernetes",
            BackendConfig::Modal { .. } => "modal",
            BackendConfig::Ssh { .. } => "ssh",
        };
        report.destination = Some(Selected { name: d.name.clone(), backend, os: d.os(), arch: None });
    }

    let git_available = executable(OsStr::new("git"));
    report.add("git", git_available.then_some(()).ok_or("missing_git"));
    if git_available {
        let root = match std::env::current_dir() {
            Ok(cwd) => git::toplevel(&cwd).await.ok(),
            Err(_) => None,
        };
        report.add("repository", root.as_ref().map(|_| ()).ok_or("git_worktree_required"));
        if let Some(root) = root {
            if let Some(d) = destination {
                let grant = if d.is_named() {
                    match git::common_dir(&root).await {
                        Ok(common) => d.authorize(Some(&common)).map_err(|_| "repo_not_allowed"),
                        Err(_) => Err("git_common_dir_unavailable"),
                    }
                } else {
                    Ok(())
                };
                report.add("repo_grant", grant);
            }
            let origin = git::origin(&root).await.ok().flatten().filter(|o| repo_name(o).is_some());
            report.add("origin", origin.as_ref().map(|_| ()).ok_or("origin_required"));
            let path = root.join("offload.toml");
            let request = match (regular_file(&path), origin.as_deref()) {
                (Ok(()), Some(origin)) => {
                    RepoRequest::read(&root, Some(origin)).map(Some).map_err(|_| "invalid_repo_config")
                }
                (Ok(()), None) => Ok(None),
                (Err(e), _) if e.kind() == ErrorKind::NotFound => Err("missing_repo_config"),
                (Err(_), _) => Err("unreadable_repo_config"),
            };
            if !matches!(request, Ok(None)) {
                report.add("repo_config", request.as_ref().map(|_| ()).map_err(|code| *code));
            }
            if let (Ok(Some(request)), Some(d), Some(selected)) = (request, destination, &mut report.destination) {
                let result = if !d.is_named() && d.os() == Os::Macos && arch.is_some() {
                    Err("arch_not_supported_for_legacy_macos")
                } else {
                    match request.prepare(d, arch) {
                        Ok(repo) => {
                            selected.arch = Some(repo.arch);
                            Ok(())
                        }
                        Err(Rejected::Backend(_)) => Err("backend_requirements"),
                        Err(Rejected::Platform(_)) => Err("platform_mismatch"),
                        Err(Rejected::Limits(_)) => Err("resource_limits"),
                    }
                };
                report.add("request", result);
            }
        }
    }
    if destination.is_some_and(|d| d.limits.is_some()) {
        report.add("state_permissions", check_state().map_err(|_| "state_unavailable"));
    }
    let probe = destination.map(|d| Probe::prepare(d, &mut report, connect));
    match (probe, connect, report.ok) {
        (Some(probe), true, true) => report.add("connectivity", probe.run().await),
        _ => report.checks.push(Check {
            id: "connectivity",
            status: "skipped",
            code: Some(if connect { "local_checks_failed" } else { "not_requested" }),
        }),
    }

    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &report)?;
    writeln!(stdout)?;
    Ok(i32::from(!report.ok))
}

fn select<'a>(user: &'a User, name: Option<&str>, os: Option<Os>) -> Result<&'a Destination, &'static str> {
    match user {
        User::Fleet { destinations, .. } => {
            let name = name.ok_or("destination_required")?;
            let selected = destinations.get(name).ok_or("unknown_destination")?;
            if os.is_some_and(|want| want != selected.os()) {
                return Err("os_mismatch");
            }
            Ok(selected)
        }
        User::Legacy { .. } if name.is_some() => Err("named_destination_requires_fleet"),
        User::Legacy { .. } => user.select(None, os, false).map_err(|_| "legacy_backend_not_configured"),
    }
}

fn executable(bin: &OsStr) -> bool {
    let path = Path::new(bin);
    let test = |path: &Path| path.is_file() && access(path, Access::EXEC_OK).is_ok();
    if bin.is_empty() {
        false
    } else if path.parent().is_some_and(|p| p != Path::new("")) {
        test(path)
    } else {
        let paths = std::env::var_os("PATH").unwrap_or_else(|| "/bin:/usr/bin".into());
        std::env::split_paths(&paths).any(|dir| test(&dir.join(bin)))
    }
}

fn regular_file(path: &Path) -> io::Result<()> {
    if !fs::metadata(path)?.is_file() {
        return Err(ErrorKind::InvalidInput.into());
    }
    access(path, Access::READ_OK).map_err(Into::into)
}

fn check_state() -> anyhow::Result<()> {
    let dir = state::state_dir()?;
    match fs::symlink_metadata(&dir) {
        Ok(meta) => {
            anyhow::ensure!(meta.is_dir() && meta.permissions().mode() & 0o077 == 0);
            access(&dir, Access::WRITE_OK | Access::EXEC_OK)?;
            let db = dir.join("runs.sqlite3");
            match fs::symlink_metadata(&db) {
                Ok(meta) => {
                    anyhow::ensure!(meta.is_file() && meta.permissions().mode() & 0o077 == 0);
                    access(&db, Access::READ_OK | Access::WRITE_OK)?;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let parent = dir.ancestors().skip(1).find(|p| p.exists()).ok_or(e)?;
            anyhow::ensure!(parent.is_dir());
            access(parent, Access::WRITE_OK | Access::EXEC_OK)?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

enum Probe<'a> {
    Kubernetes(Kube, &'a str),
    Modal(Command),
    Ssh(Command, Os, Option<&'static str>),
}

impl<'a> Probe<'a> {
    fn prepare(d: &'a Destination, report: &mut Report, connect: bool) -> Self {
        let available = |cmd: &Command, code| executable(cmd.as_std().get_program()).then_some(()).ok_or(code);
        match &d.backend {
            BackendConfig::Kubernetes { kubeconfig, context, namespace, cache_host_path, .. } => {
                let kube = Kube::new(kubeconfig, context.as_deref(), namespace, cache_host_path.clone());
                report.add("backend_tool", available(&kube.command(&["version"]), "missing_kubectl"));
                report.add("kubeconfig", regular_file(kubeconfig).map_err(|_| "kubeconfig_unreadable"));
                Self::Kubernetes(kube, namespace)
            }
            BackendConfig::Modal { app, environment } => {
                let (runner, probe) = Modal::doctor_commands(app, environment.as_deref());
                report.add("backend_tool", available(&runner, "missing_modal_runner"));
                if connect {
                    report.add("probe_tool", available(&probe, "missing_modal_probe_runner"));
                }
                Self::Modal(probe)
            }
            BackendConfig::Ssh { config, os, arch } => {
                let cmd = Ssh::doctor_command(config);
                report.add("backend_tool", available(&cmd, "missing_ssh"));
                Self::Ssh(cmd, *os, *arch)
            }
        }
    }

    async fn run(self) -> CheckResult {
        let deadline = Instant::now() + PROBE_TIMEOUT;
        match self {
            Self::Kubernetes(kube, namespace) => {
                if !valid_namespace(namespace) {
                    return Err("invalid_namespace");
                }
                // Credential plugins can run commands or persist refreshed credentials.
                let plugins = kube.command(&[
                    "config",
                    "view",
                    "--minify",
                    "-o=jsonpath={.users[*].user.exec.command}{.users[*].user.auth-provider.name}",
                ]);
                if !probe_command(plugins, true, deadline).await?.is_empty() {
                    return Err("kubeconfig_uses_auth_plugin");
                }
                let path = format!("/api/v1/namespaces/{namespace}/pods?limit=1");
                probe_command(kube.command(&["get", "--raw", &path]), false, deadline).await?;
            }
            Self::Modal(cmd) => {
                probe_command(cmd, false, deadline).await?;
            }
            Self::Ssh(cmd, os, arch) => {
                let output = probe_command(cmd, true, deadline).await?;
                if !platform_matches(&String::from_utf8_lossy(&output), os, arch) {
                    return Err("remote_platform_mismatch");
                }
            }
        }
        Ok(())
    }
}

fn valid_namespace(namespace: &str) -> bool {
    let bytes = namespace.as_bytes();
    let alnum = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    bytes.len() <= 63
        && bytes.first().is_some_and(alnum)
        && bytes.last().is_some_and(alnum)
        && bytes.iter().all(|b| alnum(b) || *b == b'-')
}

async fn probe_command(mut cmd: Command, capture: bool, deadline: Instant) -> Result<Vec<u8>, &'static str> {
    if Instant::now() >= deadline {
        return Err("probe_timed_out");
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(if capture { Stdio::piped() } else { Stdio::null() })
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()
        .map_err(|_| "probe_unavailable")?;
    let result = timeout_at(deadline, async {
        let mut output = Vec::new();
        if let Some(pipe) = child.stdout.take() {
            pipe.take((MAX_PROBE_OUTPUT + 1) as u64).read_to_end(&mut output).await.map_err(|_| "probe_failed")?;
            if output.len() > MAX_PROBE_OUTPUT {
                return Err("probe_output_too_large");
            }
        }
        let status = child.wait().await.map_err(|_| "probe_failed")?;
        status.success().then_some(output).ok_or("probe_failed")
    })
    .await
    .unwrap_or(Err("probe_timed_out"));
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: this child is unreaped and its PID identifies the new process group.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    result
}
