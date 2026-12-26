use crate::backend::{Backend, Job};
use crate::git;
use crate::run::{Ctx, Live, cancellable, receive, stream};
use crate::state::{Completion, Outcome, Phase, Tracker};
use anyhow::{Result, bail};
use std::process::Stdio;
use std::sync::Mutex;

/// Everything but the build output goes, so a later job's checkout holds only its own files.
const CLEAR_SCRIPT: &str =
    r#"cd "$OFFLOAD_WORKDIR" && find . -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} +"#;

/// Builds HEAD with `command` in a sandbox and records the sandbox's filesystem as the base of that commit.
pub async fn warm(ctx: &Ctx, command: Vec<String>, track: &Tracker) -> Result<Completion> {
    let Backend::Modal(modal) = &ctx.backend else {
        bail!("warm needs the modal backend");
    };
    let root = &ctx.repo.root;
    if !git::ok(root, &["status", "--porcelain"], &[]).await?.stdout.is_empty() {
        bail!("warm builds a commit as it is; the worktree has changes");
    }
    let head = git::run(root, &["rev-parse", "--verify", "HEAD"], &[], None).await?;
    if !head.ok {
        bail!("warm needs a commit");
    }
    let head = head.text();

    let live = Mutex::new(Live::default());
    let build = async {
        let repo = &ctx.repo;
        track.phase(Phase::Snapshot);
        let snap = git::snapshot(root).await?;
        live.lock().unwrap().snapshot = Some(snap.id.clone());
        let parent = format!("{}^", snap.commit);
        let tree = format!("{}^{{tree}}", snap.commit);
        let head_tree = format!("{head}^{{tree}}");
        let revs = git::run(root, &["rev-parse", &parent, &tree, &head_tree], &[], None).await?;
        let revs_text = revs.text();
        if !revs.ok || !matches!(revs_text.lines().collect::<Vec<_>>().as_slice(), [p, t, h] if *p == head && t == h) {
            bail!("warm builds a commit as it is; HEAD or the worktree changed before the snapshot");
        }
        let name = ctx.job_name(&snap.id);
        track.phase(Phase::BaseLookup);
        let base = ctx.backend.find_base(root, &head, &repo.name, &repo.image).await;
        let job = Job {
            name: &name,
            run_id: &snap.id,
            image: &repo.image,
            workdir: &repo.workdir,
            arch: &repo.arch,
            placement: &repo.placement,
            resources: &repo.resources,
            base: base.as_ref().map(|b| b.1.as_str()),
            ports: &[],
            cache: None,
        };
        track.phase(Phase::Start);
        let target = ctx.start(&job, &live, track).await?;
        receive(&ctx.backend, &target, &snap, &[], track).await?;

        track.phase(Phase::Command);
        let (code, last) = stream(&ctx.backend, &target, &command, track).await?;
        if code != 0 {
            let outcome = if ctx.backend.connection_lost(code, &last) {
                eprintln!("offload: connection to the job lost; run the command again");
                Outcome::ConnectionLost
            } else {
                Outcome::CommandFailed
            };
            return Ok(Completion { outcome, code });
        }

        track.phase(Phase::Publish);
        let args = ["sh".to_string(), "-c".to_string(), CLEAR_SCRIPT.to_string()];
        let cleared = ctx
            .backend
            .exec(&target, false, &args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?
            .wait_with_output()
            .await?;
        if !cleared.status.success() {
            bail!("cannot clear the checkout: {}", String::from_utf8_lossy(&cleared.stderr).trim());
        }

        let image = modal.snapshot(&target).await?;
        modal.put_base(&repo.name, &head, &image).await?;
        eprintln!("offload: the base of {} is {image}", &head[..head.len().min(12)]);
        Ok(Completion { outcome: Outcome::Succeeded, code: 0 })
    };
    cancellable(ctx, &live, track, build).await
}
