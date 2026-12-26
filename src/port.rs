use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::task::JoinHandle;

pub(crate) const FORWARD_TIMEOUT: Duration = Duration::from_secs(30);
const STDERR_CAP: usize = 4096;

/// `local == 0` requests an OS-assigned ephemeral port on `127.0.0.1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortSpec {
    pub local: u16,
    pub remote: u16,
}

impl FromStr for PortSpec {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (local, remote) = match s.split_once(':') {
            None => {
                let remote = parse_remote(s)?;
                (remote, remote)
            }
            Some((l, r)) => {
                if r.contains(':') {
                    bail!("invalid port {s:?}: expected REMOTE or [LOCAL]:REMOTE");
                }
                let local = if l.is_empty() {
                    0
                } else {
                    l.parse::<u16>().with_context(|| format!("invalid local port {l:?}"))?
                };
                let remote = parse_remote(r)?;
                (local, remote)
            }
        };
        Ok(PortSpec { local, remote })
    }
}

fn parse_remote(s: &str) -> Result<u16> {
    let port = s.parse::<u16>().with_context(|| format!("invalid remote port {s:?}"))?;
    if port == 0 {
        bail!("remote port must be between 1 and 65535");
    }
    Ok(port)
}

impl fmt::Display for PortSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.local, self.remote)
    }
}

pub fn validate_ports(ports: &[PortSpec]) -> Result<()> {
    let mut remotes = BTreeSet::new();
    let mut locals = BTreeSet::new();
    for spec in ports {
        if !remotes.insert(spec.remote) {
            bail!("duplicate remote port {}", spec.remote);
        }
        if spec.local != 0 && !locals.insert(spec.local) {
            bail!("duplicate local port {}", spec.local);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundPort {
    pub local: u16,
    pub remote: u16,
}

/// Keeps a backend's port-forwarding child process alive until dropped.
pub struct PortForwarder {
    bound: Vec<BoundPort>,
    child: Child,
    _stdin: Option<ChildStdin>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_drain: Option<JoinHandle<()>>,
    stdout_drain: JoinHandle<()>,
}

impl PortForwarder {
    pub(crate) fn new(
        bound: Vec<BoundPort>,
        child: Child,
        stdin: Option<ChildStdin>,
        stderr: Arc<Mutex<Vec<u8>>>,
        stdout_drain: JoinHandle<()>,
        stderr_drain: JoinHandle<()>,
    ) -> Self {
        Self { bound, child, _stdin: stdin, stderr, stderr_drain: Some(stderr_drain), stdout_drain }
    }

    pub fn bound(&self) -> &[BoundPort] {
        &self.bound
    }

    /// Resolves if the forwarding child exits unexpectedly before teardown.
    pub(crate) async fn wait_unexpected(&mut self) -> String {
        let status = self.child.wait().await;
        if let Some(drain) = self.stderr_drain.take() {
            let _ = drain.await;
        }
        let detail = stderr_text(&self.stderr);
        match (status, detail.is_empty()) {
            (Ok(s), false) => format!("exited with {s}: {detail}"),
            (Ok(s), true) => format!("exited with {s}"),
            (Err(e), false) => format!("{e}: {detail}"),
            (Err(e), true) => e.to_string(),
        }
    }
}

impl Drop for PortForwarder {
    fn drop(&mut self) {
        self.stdout_drain.abort();
        if let Some(drain) = &self.stderr_drain {
            drain.abort();
        }
    }
}

/// Drains `reader` in the background so the child process cannot block on a full pipe.
pub(crate) fn drain_pipe<R: AsyncRead + Unpin + Send + 'static>(mut reader: R) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    })
}

/// Drains stderr concurrently from spawn and retains the latest bounded diagnostics.
pub(crate) fn capture_stderr<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
) -> (Arc<Mutex<Vec<u8>>>, JoinHandle<()>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    let handle = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let mut lock = sink.lock().unwrap();
            lock.extend_from_slice(&buf[..n]);
            if lock.len() > STDERR_CAP {
                let drop_n = lock.len() - STDERR_CAP;
                lock.drain(..drop_n);
            }
        }
    });
    (captured, handle)
}

pub(crate) fn stderr_text(captured: &Mutex<Vec<u8>>) -> String {
    let lock = captured.lock().unwrap();
    String::from_utf8_lossy(&lock).trim().to_string()
}

pub(crate) async fn wait_for_bindings<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    expected: usize,
    mut parse: impl FnMut(&str) -> Option<BoundPort>,
) -> Result<Vec<BoundPort>> {
    let mut bound = Vec::with_capacity(expected);
    let mut line = String::new();
    while bound.len() < expected {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            bail!("port forwarder exited before binding all ports");
        }
        if let Some(item) = parse(&line) {
            bound.push(item);
        }
    }
    Ok(bound)
}

/// Parses a `kubectl port-forward` line: `Forwarding from 127.0.0.1:8080 -> 3000`.
pub(crate) fn parse_kubectl_line(line: &str) -> Option<BoundPort> {
    let rest = line.trim().strip_prefix("Forwarding from ")?;
    let (left, right) = rest.split_once(" -> ")?;
    let local_str = left.trim().strip_prefix("127.0.0.1:")?;
    let local = local_str.parse::<u16>().ok()?;
    let remote = right.trim().parse::<u16>().ok()?;
    (local != 0 && remote != 0).then_some(BoundPort { local, remote })
}

/// Parses an `offload-modal forward` line: `FORWARD 8080 3000`.
pub(crate) fn parse_modal_line(line: &str) -> Option<BoundPort> {
    let mut fields = line.split_whitespace();
    if fields.next() != Some("FORWARD") {
        return None;
    }
    let local = fields.next()?.parse::<u16>().ok()?;
    let remote = fields.next()?.parse::<u16>().ok()?;
    if fields.next().is_some() || local == 0 || remote == 0 {
        return None;
    }
    Some(BoundPort { local, remote })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_port_specs() {
        assert_eq!("3000".parse::<PortSpec>().unwrap(), PortSpec { local: 3000, remote: 3000 });
        assert_eq!("8080:3000".parse::<PortSpec>().unwrap(), PortSpec { local: 8080, remote: 3000 });
        assert_eq!("0:3000".parse::<PortSpec>().unwrap(), PortSpec { local: 0, remote: 3000 });
        assert_eq!(":3000".parse::<PortSpec>().unwrap(), PortSpec { local: 0, remote: 3000 });
        assert!("0".parse::<PortSpec>().is_err());
        assert!("8080:0".parse::<PortSpec>().is_err());
        assert!(":0".parse::<PortSpec>().is_err());
        assert!("1:2:3".parse::<PortSpec>().is_err());
        assert!("".parse::<PortSpec>().is_err());
        assert!("abc".parse::<PortSpec>().is_err());
        assert!("70000".parse::<PortSpec>().is_err());
    }

    #[test]
    fn validate_port_lists() {
        assert!(validate_ports(&[PortSpec { local: 0, remote: 3000 }, PortSpec { local: 0, remote: 4000 }]).is_ok());
        assert!(
            validate_ports(&[PortSpec { local: 3000, remote: 3000 }, PortSpec { local: 4000, remote: 4000 }]).is_ok()
        );
        assert!(
            validate_ports(&[PortSpec { local: 8080, remote: 3000 }, PortSpec { local: 8081, remote: 3000 }]).is_err()
        );
        assert!(
            validate_ports(&[PortSpec { local: 8080, remote: 3000 }, PortSpec { local: 8080, remote: 4000 }]).is_err()
        );
    }

    #[test]
    fn parse_backend_lines() {
        assert_eq!(
            parse_kubectl_line("Forwarding from 127.0.0.1:41234 -> 3000\n"),
            Some(BoundPort { local: 41234, remote: 3000 })
        );
        assert_eq!(parse_kubectl_line("Forwarding from [::1]:41234 -> 3000\n"), None);
        assert_eq!(parse_kubectl_line("Handling connection for 41234\n"), None);

        assert_eq!(parse_modal_line("FORWARD 41234 3000\n"), Some(BoundPort { local: 41234, remote: 3000 }));
        assert_eq!(parse_modal_line("FORWARD 0 3000\n"), None);
        assert_eq!(parse_modal_line("other line\n"), None);
    }
}
