use crate::port::{
    FORWARD_TIMEOUT, PortForwarder, PortSpec, capture_stderr, drain_pipe, parse_kubectl_line, stderr_text,
    wait_for_bindings,
};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::Command;

const POLL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PodWait {
    Unscheduled,
    Pending,
    Unknown,
}

/// Every call to the cluster goes through kubectl (`$KUBECTL`, default `kubectl`).
#[derive(Debug, Clone)]
pub struct Kube {
    bin: String,
    base: Vec<String>,
    cache_host_path: Option<std::path::PathBuf>,
}

impl Kube {
    pub fn new(
        kubeconfig: &Path,
        context: Option<&str>,
        namespace: &str,
        cache_host_path: Option<std::path::PathBuf>,
    ) -> Kube {
        let bin = std::env::var("KUBECTL").ok().filter(|b| !b.is_empty()).unwrap_or_else(|| "kubectl".into());
        let mut base = vec!["--kubeconfig".to_string(), kubeconfig.to_string_lossy().into_owned()];
        if let Some(context) = context {
            base.extend(["--context".to_string(), context.to_string()]);
        }
        base.extend(["-n".to_string(), namespace.to_string()]);
        Kube { bin, base, cache_host_path }
    }

    pub fn cache_host_path(&self) -> Option<&Path> {
        self.cache_host_path.as_deref()
    }

    /// Waits for the Job's pod to run and returns its name and assigned node.
    pub async fn wait_running(&self, job: &str, on_pending: impl FnMut(PodWait)) -> Result<(String, Option<String>)> {
        wait_running(self, job, on_pending).await
    }

    pub async fn preempted(&self, job: &str) -> bool {
        self.pods(job).await.is_ok_and(|p| preempted_by(&p))
    }

    pub async fn stop(&self, job: &str) {
        self.delete_job(job).await;
    }

    /// A kubectl command that dies with the future that waits for it.
    pub fn command<S: AsRef<str>>(&self, args: &[S]) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.args(&self.base).args(args.iter().map(AsRef::as_ref)).kill_on_drop(true);
        cmd
    }

    pub async fn create(&self, spec: &Value) -> Result<()> {
        let mut child = self
            .command(&["create", "-f", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("cannot run {}", self.bin))?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        stdin.write_all(spec.to_string().as_bytes()).await?;
        drop(stdin);
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            bail!("cannot create the job: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// The pods of a job, as kubectl's JSON list.
    pub async fn pods(&self, job: &str) -> Result<Value> {
        let selector = format!("job-name={job}");
        let out = self.command(&["get", "pods", "-l", &selector, "-o", "json"]).stderr(Stdio::piped()).output().await?;
        if !out.status.success() {
            bail!("cannot list pods: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        serde_json::from_slice(&out.stdout).context("kubectl returned invalid JSON")
    }

    /// Best effort: a Job that is already gone is what the caller wants.
    pub async fn delete_job(&self, job: &str) {
        let _ = self
            .command(&["delete", "job", job, "--wait=false", "--ignore-not-found"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    pub async fn stop_confirmed(&self, job: &str) -> Result<()> {
        let out = self
            .command(&[
                "delete",
                "job",
                job,
                "--cascade=foreground",
                "--wait=true",
                "--timeout=25s",
                "--ignore-not-found",
            ])
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            bail!("cannot delete the job: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        if !self.pods(job).await?["items"].as_array().is_some_and(Vec::is_empty) {
            bail!("cannot confirm removal of the job's pods");
        }
        Ok(())
    }

    /// `kubectl exec -c build POD -- ARGS`, with stdin on or off; the caller sets the other streams.
    pub fn exec(&self, pod: &str, stdin: bool, args: &[String]) -> Command {
        let mut cmd = self.command(&["exec"]);
        if stdin {
            cmd.arg("-i");
        }
        cmd.args(["-c", "build"]);
        cmd.arg(pod).arg("--").args(args);
        cmd
    }

    /// Starts `kubectl port-forward` to `pod` on `127.0.0.1` and waits until every port is bound.
    pub async fn forward(&self, pod: &str, ports: &[PortSpec]) -> Result<PortForwarder> {
        let mut args = vec!["port-forward".to_string(), "--address".into(), "127.0.0.1".into(), format!("pod/{pod}")];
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
        let bound = match tokio::time::timeout(
            FORWARD_TIMEOUT,
            wait_for_bindings(&mut stdout, ports.len(), parse_kubectl_line),
        )
        .await
        {
            Ok(Ok(bound)) => bound,
            Ok(Err(e)) => {
                let _ = child.wait().await;
                let _ = stderr_drain.await;
                let err = stderr_text(&stderr);
                if err.is_empty() {
                    bail!("cannot forward ports to pod {pod}: {e}");
                }
                bail!("cannot forward ports to pod {pod}: {err}");
            }
            Err(_) => {
                let _ = child.kill().await;
                let _ = stderr_drain.await;
                let err = stderr_text(&stderr);
                if err.is_empty() {
                    bail!("timed out waiting for kubectl port-forward on pod {pod}");
                }
                bail!("timed out waiting for kubectl port-forward on pod {pod}: {err}");
            }
        };
        Ok(PortForwarder::new(bound, child, None, stderr, drain_pipe(stdout), stderr_drain))
    }
}

fn pod_of(pods: &Value) -> Option<&Value> {
    pods["items"].as_array()?.first()
}

/// The pod is gone, or the scheduler evicted it for a higher-priority pod.
fn preempted_by(pods: &Value) -> bool {
    let Some(pod) = pod_of(pods) else { return true };
    pod["status"]["conditions"]
        .as_array()
        .is_some_and(|cs| cs.iter().any(|c| c["type"] == "DisruptionTarget" && c["reason"] == "PreemptionByScheduler"))
}

async fn wait_running(kube: &Kube, job: &str, mut on_pending: impl FnMut(PodWait)) -> Result<(String, Option<String>)> {
    let started = Instant::now();
    let mut said = false;
    loop {
        let pods = kube.pods(job).await?;
        if let Some(pod) = pod_of(&pods) {
            let name = pod["metadata"]["name"].as_str().unwrap_or_default().to_string();
            let phase = pod["status"]["phase"].as_str().unwrap_or_default();
            match phase {
                "Running" => {
                    let node = pod["spec"]["nodeName"].as_str().filter(|s| !s.is_empty()).map(String::from);
                    return Ok((name, node));
                }
                "Succeeded" | "Failed" => bail!("the job's pod ended before the command ran"),
                _ => {}
            }
            let waiting = &pod["status"]["containerStatuses"][0]["state"]["waiting"];
            if let Some(reason) = waiting["reason"].as_str()
                && matches!(reason, "ImagePullBackOff" | "InvalidImageName" | "CreateContainerConfigError")
            {
                bail!("cannot start the job: {reason}: {}", waiting["message"].as_str().unwrap_or_default());
            }
            let scheduled =
                pod["status"]["conditions"].as_array().and_then(|cs| cs.iter().find(|c| c["type"] == "PodScheduled"));
            if let Some(c) = scheduled
                && c["status"] == "False"
                && c["reason"] == "Unschedulable"
                && !said
            {
                eprintln!("offload: waiting for capacity ({})", c["message"].as_str().unwrap_or_default());
                said = true;
            }
            let assigned = pod["spec"]["nodeName"].as_str().is_some_and(|name| !name.is_empty())
                || scheduled.is_some_and(|c| c["status"] == "True");
            on_pending(match phase {
                "Pending" if !assigned => PodWait::Unscheduled,
                "Pending" => PodWait::Pending,
                _ => PodWait::Unknown,
            });
        } else {
            on_pending(if pods["items"].as_array().is_some_and(Vec::is_empty) {
                PodWait::Pending
            } else {
                PodWait::Unknown
            });
            if !said && started.elapsed() > Duration::from_secs(20) {
                eprintln!("offload: waiting for capacity (the job has no pod yet)");
                said = true;
            }
        }
        tokio::time::sleep(POLL).await;
    }
}
