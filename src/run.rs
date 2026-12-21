use crate::backend::{Backend, Job};
use crate::config::{Os, Repo, User};
use crate::git::{self, Applied};
use crate::job;
use anyhow::{Context, Result, bail};
use std::future::Future;
use std::path::{Component, Path};
use std::process::Stdio;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::signal::unix::{SignalKind, signal};

pub struct Ctx {
    pub repo: Repo,
    pub backend: Backend,
}

impl Ctx {
    pub async fn load(cwd: &Path, os: Os) -> Result<Ctx> {
        let user = User::load()?;
        let root = git::toplevel(cwd).await?;
        let origin = git::origin(&root).await?;
        let repo = Repo::parse(&root, origin.as_deref(), &user, os)?;
        Ok(Ctx { repo, backend: Backend::new(&user, os)? })
    }
}

/// What a cancel has to undo: the job and the snapshot ref of the attempt in flight.
#[derive(Default)]
pub(crate) struct Live {
    pub job: Option<String>,
    pub snapshot: Option<String>,
    pub kept: bool,
}

enum Attempt {
    Done(i32),
    Preempted,
}

const CANCELLED: i32 = 130;

/// Writes the bundle from stdin, checks it out at the checkout path and installs the pinned toolchain.
fn receive_script(id: &str) -> String {
    format!(
        r#"set -e
b=$(mktemp)
trap 'rm -f "$b"' EXIT
cat > "$b"
mkdir -p "$OFFLOAD_WORKDIR"
cd "$OFFLOAD_WORKDIR"
git init -q
git fetch -q "$b" refs/offload/snapshot/{id}:refs/offload/snapshot
git checkout -q -f --detach refs/offload/snapshot
if [ -f rust-toolchain.toml ]; then
  log=$(mktemp)
  rustup toolchain install > "$log" 2>&1 || {{ cat "$log" >&2; exit 1; }}
fi
"#
    )
}

/// Bundles what the command changed since the snapshot to stdout; nothing at all when it changed nothing.
const RESULT_SCRIPT: &str = r#"set -e
cd "$OFFLOAD_WORKDIR"
git add -A
if git diff --cached --quiet; then exit 0; fi
git -c user.name=offload -c user.email=offload@localhost -c commit.gpgsign=false commit -q -m "offload result"
git update-ref refs/offload/result HEAD
git bundle create -q - refs/offload/result ^refs/offload/snapshot
"#;

const RUN_SCRIPT: &str = r#"cd "$OFFLOAD_WORKDIR" && exec "$@""#;

/// Checks that each path stays inside the worktree (relative, no `..`) and returns them without `./` and trailing slashes.
pub fn check_fetch(paths: &[String]) -> Result<Vec<String>> {
    paths
        .iter()
        .map(|p| {
            let path = Path::new(p);
            let mut parts = Vec::new();
            for c in path.components() {
                match c {
                    Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
                    Component::CurDir => {}
                    _ => bail!("--fetch {p}: a path must be relative and stay inside the worktree"),
                }
            }
            if parts.is_empty() {
                bail!("--fetch {p}: not a path inside the worktree");
            }
            Ok(parts.join("/"))
        })
        .collect()
}

/// Single-quotes `s` for sh.
pub(crate) fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Writes the named files and directories of the checkout to stdout as a tar archive.
fn fetch_script(paths: &[String]) -> String {
    let list: Vec<String> = paths.iter().map(|p| quote(p)).collect();
    format!("cd \"$OFFLOAD_WORKDIR\" && exec tar -cf - -- {}", list.join(" "))
}

/// Runs `command` in a Job and returns its exit status; SIGINT, SIGTERM and SIGHUP cancel it. When the command
/// succeeds, the files and directories in `fetch` (relative to the worktree, ignored ones included) are copied back.
pub async fn run(ctx: &Ctx, command: Vec<String>, fetch: Vec<String>) -> Result<i32> {
    let fetch = check_fetch(&fetch)?;
    let live = Mutex::new(Live::default());
    cancellable(ctx, &live, flow(ctx, &command, &fetch, &live)).await
}

/// Drives `work` until a signal cancels it, then undoes what `live` records.
pub(crate) async fn cancellable(ctx: &Ctx, live: &Mutex<Live>, work: impl Future<Output = Result<i32>>) -> Result<i32> {
    let mut int = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    let outcome = tokio::select! {
        r = work => Some(r),
        _ = int.recv() => None,
        _ = term.recv() => None,
        _ = hup.recv() => None,
    };
    cleanup(ctx, live).await;
    match outcome {
        Some(result) => result,
        None => {
            eprintln!("offload: cancelled");
            Ok(CANCELLED)
        }
    }
}

pub(crate) async fn cleanup(ctx: &Ctx, live: &Mutex<Live>) {
    let (job, snapshot, kept) = {
        let mut l = live.lock().unwrap();
        (l.job.take(), l.snapshot.take(), std::mem::take(&mut l.kept))
    };
    if let Some(job) = job {
        ctx.backend.stop(&job).await;
    }
    if let (Some(id), false) = (snapshot, kept) {
        git::delete_ref(&ctx.repo.root, &format!("refs/offload/snapshot/{id}")).await;
    }
}

async fn flow(ctx: &Ctx, command: &[String], fetch: &[String], live: &Mutex<Live>) -> Result<i32> {
    match attempt(ctx, command, fetch, live, true).await? {
        Attempt::Done(code) => Ok(code),
        Attempt::Preempted => {
            eprintln!("offload: preempted; running again");
            cleanup(ctx, live).await;
            match attempt(ctx, command, fetch, live, false).await? {
                Attempt::Done(code) => Ok(code),
                Attempt::Preempted => unreachable!("a second attempt does not report preemption"),
            }
        }
    }
}

async fn attempt(
    ctx: &Ctx,
    command: &[String],
    fetch: &[String],
    live: &Mutex<Live>,
    may_retry: bool,
) -> Result<Attempt> {
    let repo = &ctx.repo;
    let snap = git::snapshot(&repo.root).await.context("cannot snapshot the worktree")?;
    live.lock().unwrap().snapshot = Some(snap.id.clone());
    let name = job::job_name(&repo.name, &snap.id);
    live.lock().unwrap().job = Some(name.clone());
    let base = ctx.backend.find_base(&repo.root, &repo.name, &repo.image).await;
    let job = Job {
        name: &name,
        run_id: &snap.id,
        image: &repo.image,
        workdir: &repo.workdir,
        arch: &repo.arch,
        placement: &repo.placement,
        resources: &repo.resources,
        base: base.as_ref().map(|b| b.1.as_str()),
    };
    let pod = ctx.backend.start(&job).await?;
    receive(&ctx.backend, &pod, &snap).await?;

    let (mut code, last) = stream(&ctx.backend, &pod, command).await?;
    if code != 0 {
        if may_retry && ctx.backend.preempted(&name).await {
            return Ok(Attempt::Preempted);
        }
        if ctx.backend.connection_lost(code, &last) {
            eprintln!("offload: connection to the job lost; run the command again");
            return Ok(Attempt::Done(code));
        }
        if code == 137 && oom_killed(&ctx.backend, &pod).await {
            eprintln!("offload: killed: out of memory (limit {})", repo.resources.memory);
        }
    }

    let result = snap.dir().join("result.bundle");
    match fetch_result(&ctx.backend, &pod, &result).await {
        Ok(()) => {
            if std::fs::metadata(&result).map(|m| m.len() > 0).unwrap_or(false) {
                match git::apply_result(&repo.root, &snap, &result).await {
                    Ok(Applied::Clean) => {}
                    Ok(Applied::Kept(paths)) => {
                        eprintln!("{}", git::kept_message(&snap.id, &paths));
                        live.lock().unwrap().kept = true;
                    }
                    Err(e) => {
                        eprintln!("offload: could not apply the result: {e:#}");
                        code = if code == 0 { 1 } else { code };
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("offload: could not fetch the result: {e:#}");
            code = if code == 0 { 1 } else { code };
        }
    }
    if code == 0
        && !fetch.is_empty()
        && let Err(e) = fetch_paths(&ctx.backend, &pod, &repo.root, &snap.dir().join("fetch.tar"), fetch).await
    {
        eprintln!("offload: could not fetch {}: {e:#}", fetch.join(", "));
        code = 1;
    }
    Ok(Attempt::Done(code))
}

/// Copies `paths` out of the job's checkout into `root`, replacing what is there. `scratch` holds the archive meanwhile.
async fn fetch_paths(backend: &Backend, pod: &str, root: &Path, scratch: &Path, paths: &[String]) -> Result<()> {
    let args = ["sh".to_string(), "-c".to_string(), fetch_script(paths)];
    let file = std::fs::File::create(scratch)?;
    let out = backend
        .exec(pod, false, &args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::piped())
        .spawn()?
        .wait_with_output()
        .await?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let untar = tokio::process::Command::new("tar")
        .arg("-xf")
        .arg(scratch)
        .arg("-C")
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .context("cannot run tar")?;
    if !untar.status.success() {
        bail!("tar: {}", String::from_utf8_lossy(&untar.stderr).trim());
    }
    Ok(())
}

pub(crate) async fn receive(backend: &Backend, pod: &str, snap: &git::Snapshot) -> Result<()> {
    let args = ["sh".to_string(), "-c".to_string(), receive_script(&snap.id)];
    let bundle = std::fs::File::open(&snap.bundle).context("cannot open the snapshot bundle")?;
    let out = backend
        .exec(pod, true, &args)
        .stdin(Stdio::from(bundle))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?
        .wait_with_output()
        .await?;
    if !out.status.success() {
        bail!("cannot copy the worktree into the job: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Runs the command in the job's checkout. Output goes straight through; the last line the backend wrote to stderr
/// is kept, because it says whether the command ended or the connection did.
pub(crate) async fn stream(backend: &Backend, pod: &str, command: &[String]) -> Result<(i32, String)> {
    let mut args: Vec<String> = ["sh", "-c", RUN_SCRIPT, "sh"].map(String::from).to_vec();
    args.extend(backend.wrapper().iter().chain(command).cloned());
    let mut child = backend.exec(pod, false, &args).stdin(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    let mut err = child.stderr.take().context("no stderr")?;
    let mut out = tokio::io::stderr();
    let (mut buf, mut line, mut last) = ([0u8; 8192], Vec::new(), String::new());
    loop {
        let n = err.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).await?;
        out.flush().await?;
        for &b in &buf[..n] {
            if b == b'\n' {
                if !line.is_empty() {
                    last = String::from_utf8_lossy(&line).into_owned();
                }
                line.clear();
            } else if line.len() < 4096 {
                line.push(b);
            }
        }
    }
    if !line.is_empty() {
        last = String::from_utf8_lossy(&line).into_owned();
    }
    let status = child.wait().await?;
    Ok((status.code().unwrap_or(1), last))
}

async fn oom_killed(backend: &Backend, pod: &str) -> bool {
    let args = ["cat", "/sys/fs/cgroup/memory.events"].map(String::from);
    let Ok(out) = backend.exec(pod, false, &args).stdin(Stdio::null()).stderr(Stdio::null()).output().await else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("oom_kill "))
        .any(|n| n.trim().parse::<u64>().is_ok_and(|n| n > 0))
}

/// Saves the result bundle to `path`; an empty file means the command changed nothing.
async fn fetch_result(backend: &Backend, pod: &str, path: &Path) -> Result<()> {
    let args = ["sh".to_string(), "-c".to_string(), RESULT_SCRIPT.to_string()];
    let file = std::fs::File::create(path)?;
    let out = backend
        .exec(pod, false, &args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::piped())
        .spawn()?
        .wait_with_output()
        .await?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}
