use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const IDENTITY: [&str; 6] =
    ["-c", "user.name=offload", "-c", "user.email=offload@localhost", "-c", "commit.gpgsign=false"];

pub struct Out {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Out {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_string()
    }
}

/// Runs git in `root`; a failing exit is reported in the result, only a failure to run is an error.
pub async fn run(root: &Path, args: &[&str], env: &[(&str, &Path)], stdin: Option<&[u8]>) -> Result<Out> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().context("cannot run git")?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A git that exits early closes the pipe; its status says why.
        let _ = pipe.write_all(bytes).await;
    }
    let out = child.wait_with_output().await?;
    Ok(Out {
        ok: out.status.success(),
        stdout: out.stdout,
        stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

/// Like `run`, but a failing git is an error carrying its message.
pub async fn ok(root: &Path, args: &[&str], env: &[(&str, &Path)]) -> Result<Out> {
    let out = run(root, args, env, None).await?;
    if !out.ok {
        bail!("git {}: {}", args.first().copied().unwrap_or(""), out.stderr);
    }
    Ok(out)
}

fn output_path(out: &Out) -> &Path {
    Path::new(OsStr::from_bytes(out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout)))
}

/// The worktree's root, from the current directory.
pub async fn toplevel(cwd: &Path) -> Result<PathBuf> {
    let out = run(cwd, &["rev-parse", "--show-toplevel"], &[], None).await?;
    if !out.ok {
        bail!("not inside a git repository");
    }
    Ok(output_path(&out).to_path_buf())
}

/// The local directory shared by a clone and its linked worktrees.
pub async fn common_dir(root: &Path) -> Result<PathBuf> {
    let out = ok(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"], &[]).await?;
    let path = output_path(&out);
    if !path.is_absolute() {
        bail!("git did not report an absolute common directory");
    }
    path.canonicalize().with_context(|| format!("cannot resolve Git common directory {}", path.display()))
}

pub async fn origin(root: &Path) -> Result<Option<String>> {
    let out = run(root, &["remote", "get-url", "origin"], &[], None).await?;
    Ok(out.ok.then(|| out.text()))
}

/// The first-parent history of `rev`, newest first, at most `max` commits; empty when `rev` does not resolve.
pub async fn first_parents(root: &Path, rev: &str, max: usize) -> Result<Vec<String>> {
    let limit = format!("--max-count={max}");
    let out = run(root, &["rev-list", "--first-parent", &limit, rev], &[], None).await?;
    Ok(if out.ok { out.text().lines().map(String::from).collect() } else { Vec::new() })
}

/// The worktree as one commit on top of `HEAD`, kept under `refs/offload/snapshot/<id>` and bundled whole.
pub struct Snapshot {
    pub id: String,
    pub commit: String,
    pub(crate) head: Option<String>,
    pub bundle: PathBuf,
    dir: PathBuf,
}

impl Snapshot {
    pub fn refname(&self) -> String {
        format!("refs/offload/snapshot/{}", self.id)
    }

    /// A scratch directory that lives as long as the snapshot.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

pub async fn snapshot(root: &Path) -> Result<Snapshot> {
    let id = new_id();
    let dir = std::env::temp_dir().join(format!("offload-{id}"));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let mut snap = Snapshot { commit: String::new(), head: None, bundle: dir.join("in.bundle"), dir, id };
    // The scratch directory goes away with `snap`, also on an error below.
    let index = snap.dir.join("index");
    let real = ok(root, &["rev-parse", "--git-path", "index"], &[]).await?.text();
    let real = root.join(real);
    if real.exists() {
        std::fs::copy(&real, &index).with_context(|| format!("cannot copy {}", real.display()))?;
    }
    let env = [("GIT_INDEX_FILE", index.as_path())];
    ok(root, &["add", "-A"], &env).await?;
    let tree = ok(root, &["write-tree"], &env).await?.text();
    let head = run(root, &["rev-parse", "-q", "--verify", "HEAD"], &[], None).await?;
    snap.head = head.ok.then(|| head.text());
    let mut args: Vec<&str> = IDENTITY.to_vec();
    args.extend(["commit-tree", &tree]);
    if let Some(head) = &snap.head {
        args.extend(["-p", head]);
    }
    args.extend(["-m", "offload snapshot"]);
    let commit = ok(root, &args, &[]).await?.text();
    let refname = format!("refs/offload/snapshot/{}", snap.id);
    ok(root, &["update-ref", &refname, &commit], &[]).await?;
    let bundle = snap.bundle.to_string_lossy().into_owned();
    ok(root, &["bundle", "create", "-q", &bundle, &refname], &[]).await?;
    snap.commit = commit;
    Ok(snap)
}

pub async fn delete_ref(root: &Path, name: &str) {
    let _ = run(root, &["update-ref", "-d", name], &[], None).await;
}

pub enum Applied {
    /// The result is in the worktree, and its refs are gone.
    Clean,
    /// Files the result touches changed meanwhile; the result stays as a ref.
    Kept(Vec<String>),
}

pub fn result_ref(id: &str) -> String {
    format!("refs/offload/result/{id}")
}

pub fn kept_message(id: &str, paths: &[String]) -> String {
    format!(
        "offload: not applied, changed while the job ran: {}; the result is {result} (git diff refs/offload/snapshot/{id} {result})",
        paths.join(", "),
        result = result_ref(id),
    )
}

/// Applies a result bundle to the worktree when every file it touches is as the snapshot had it.
pub async fn apply_result(root: &Path, snap: &Snapshot, bundle: &Path) -> Result<Applied> {
    let bundle_arg = bundle.to_string_lossy().into_owned();
    ok(root, &["bundle", "verify", "-q", &bundle_arg], &[]).await.context("the result bundle is not valid")?;
    let result = result_ref(&snap.id);
    let spec = format!("refs/offload/result:{result}");
    ok(root, &["fetch", "-q", &bundle_arg, &spec], &[]).await?;
    let snapshot = snap.refname();
    let names = ok(root, &["diff", "--name-only", "-z", &snapshot, &result], &[]).await?;
    let mut changed = Vec::new();
    for path in String::from_utf8_lossy(&names.stdout).split('\0').filter(|p| !p.is_empty()) {
        let then = run(root, &["rev-parse", "-q", "--verify", &format!("{snapshot}:{path}")], &[], None).await?;
        let then = then.ok.then(|| then.text());
        let now = if root.join(path).symlink_metadata().is_ok() {
            Some(ok(root, &["hash-object", "--", path], &[]).await?.text())
        } else {
            None
        };
        if then != now {
            changed.push(path.to_string());
        }
    }
    if !changed.is_empty() {
        return Ok(Applied::Kept(changed));
    }
    let patch = ok(root, &["diff", "--binary", &snapshot, &result], &[]).await?;
    if !patch.stdout.is_empty() {
        let applied = run(root, &["apply", "--whitespace=nowarn"], &[], Some(&patch.stdout)).await?;
        if !applied.ok {
            bail!("git apply: {}", applied.stderr);
        }
    }
    delete_ref(root, &snapshot).await;
    delete_ref(root, &result).await;
    Ok(Applied::Clean)
}
