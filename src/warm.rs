use crate::backend::{Backend, Job};
use crate::git;
use crate::job;
use crate::run::{Ctx, Live, cancellable, receive, stream};
use anyhow::{Result, bail};
use std::process::Stdio;
use std::sync::Mutex;

/// Everything but the build output goes, so a later job's checkout holds only its own files.
const CLEAR_SCRIPT: &str =
    r#"cd "$OFFLOAD_WORKDIR" && find . -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} +"#;

/// Builds HEAD with `command` in a sandbox and records the sandbox's filesystem as the base of that commit.
pub async fn warm(ctx: &Ctx, command: Vec<String>) -> Result<i32> {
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
        let snap = git::snapshot(root).await?;
        live.lock().unwrap().snapshot = Some(snap.id.clone());
        let name = job::job_name(&repo.name, &snap.id);
        live.lock().unwrap().job = Some(name.clone());
        let base = ctx.backend.find_base(root, &repo.name, &repo.image).await;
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
        let target = ctx.backend.start(&job).await?;
        receive(&ctx.backend, &target, &snap).await?;

        let (code, last) = stream(&ctx.backend, &target, &command).await?;
        if code != 0 {
            if !last.starts_with("command terminated with exit code") {
                eprintln!("offload: connection to the job lost; run the command again");
            }
            return Ok(code);
        }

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
        Ok(0)
    };
    cancellable(ctx, &live, build).await
}
