use crate::artifacts::{self, Fetched};
use crate::backend::{Backend, Job, JobCache};
use crate::config::{Destination, Limits, Os, Repo, RepoRequest, User, worktree_cache_key};
use crate::events::ArtifactStatus;
use crate::git::{self, Applied, Snapshot};
use crate::job;
use crate::kube::PodWait;
use crate::policy::{Decision, Evaluator, INTERVAL, RouteAction, Sample, Stage, Waits};
use crate::port::{PortSpec, validate_ports};
use crate::state::{CommandUsage, Completion, Outcome, Phase, Tracker};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::Path;
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::signal::unix::{SignalKind, signal};

pub struct Ctx {
    pub repo: Repo,
    pub backend: Backend,
    destination: String,
    limits: Option<Limits>,
    observer: Option<Evaluator>,
    waits: Waits,
    routed: bool,
}

impl Ctx {
    pub async fn load(
        cwd: &Path,
        name: Option<&str>,
        os: Option<Os>,
        arch: Option<&str>,
        warm: bool,
        track: &Tracker,
    ) -> Result<Ctx> {
        Self::pinned(cwd, User::load()?, name, os, arch, warm, track).await
    }

    async fn pinned(
        cwd: &Path,
        user: User,
        name: Option<&str>,
        os: Option<Os>,
        arch: Option<&str>,
        warm: bool,
        track: &Tracker,
    ) -> Result<Ctx> {
        if matches!(user, User::Legacy { .. }) && name.is_none() && os == Some(Os::Macos) && arch.is_some() {
            bail!("--arch applies to Linux jobs");
        }
        let destination = user.select(name, os, warm)?;
        track.destination(&destination.name);
        let root = git::toplevel(cwd).await?;
        let origin = git::origin(&root).await;
        track.repository(&root, origin.as_ref().ok().and_then(|o| o.as_deref()));
        let common = if destination.is_named() { Some(git::common_dir(&root).await?) } else { None };
        destination.authorize(common.as_deref())?;
        let request = RepoRequest::read(&root, origin?.as_deref())?;
        let mut ctx = Self::prepare(destination, &request, arch, false)?;
        let os = destination.os();
        if let User::Fleet { destinations, policy: Some(policy) } = user
            && !warm
            && track.is_recording()
        {
            ctx.observer = Some(Evaluator::prepare(policy, &destinations, common.as_deref(), &request, Some(os), arch));
        }
        Ok(ctx)
    }

    fn prepare(destination: &Destination, request: &RepoRequest, arch: Option<&str>, routed: bool) -> Result<Self> {
        Ok(Self {
            repo: request.prepare(destination, arch)?,
            backend: Backend::new(destination)?,
            destination: destination.name.clone(),
            limits: destination.limits,
            observer: None,
            waits: Waits::default(),
            routed,
        })
    }

    pub(crate) fn job_name(&self, snapshot_id: &str) -> String {
        if self.routed || self.limits.is_some() {
            job::job_name(&self.repo.name, &uuid::Uuid::new_v4().simple().to_string())
        } else {
            job::job_name(&self.repo.name, snapshot_id)
        }
    }

    pub(crate) async fn start(&self, job: &Job<'_>, live: &Mutex<Live>, track: &Tracker) -> Result<String> {
        self.backend.preflight().await?;
        if self.limits.is_some() {
            track.set_job(job.name)?;
        }
        live.lock().unwrap().job = Some(RemoteJob { name: job.name.into(), created: None });
        let (created, used_base) = self
            .backend
            .create(job, |duration| {
                if let Some(duration) = duration {
                    track.cache_restore(duration);
                    track.phase(Phase::Start);
                } else {
                    track.phase(Phase::CacheRestore);
                }
            })
            .await?;
        if let Some(remote) = &mut live.lock().unwrap().job {
            remote.created = Some(created.clone());
        }
        if let Some(worker) = self.backend.worker(&created) {
            track.worker(&created, Some(worker), job.base.filter(|_| used_base));
        }
        let mut queued = false;
        let ready = self
            .backend
            .ready(created, |wait| {
                self.waits.set_wait((wait != PodWait::Unknown).then_some(Stage::KubernetesPending));
                let unscheduled = wait == PodWait::Unscheduled;
                if queued != unscheduled {
                    queued = unscheduled;
                    track.phase(if queued { Phase::KubernetesQueue } else { Phase::Start });
                }
            })
            .await;
        self.waits.set_wait(None);
        let (target, node) = ready?;
        if queued {
            track.phase(Phase::Start);
        }
        if matches!(self.backend, Backend::Kube(_)) {
            track.worker(&target, node.as_deref(), None);
        }
        if let Some(node) = node
            && job.cache.is_some()
            && self.backend.kube_cache_enabled()
        {
            track.record_node(&self.destination, &self.repo.root, &node);
        }
        Ok(target)
    }

    async fn admit(&self, track: &Tracker) -> Result<()> {
        if let Some(limits) = self.limits {
            let result = track
                .admit(&self.destination, limits.max_concurrent, || self.waits.set_wait(Some(Stage::LocalQueue)))
                .await;
            self.waits.set_wait(None);
            result?;
        }
        Ok(())
    }

    async fn with_deadline<T: From<Completion>>(&self, work: impl Future<Output = Result<T>>) -> Result<T> {
        if self.limits.is_none() {
            return work.await;
        }
        let seconds = self.repo.resources.timeout;
        match tokio::time::timeout(Duration::from_secs(seconds), work).await {
            Ok(result) => result,
            Err(_) => {
                eprintln!("offload: runtime deadline exceeded ({seconds}s after admission)");
                Ok(Completion { outcome: Outcome::TimedOut, code: 124 }.into())
            }
        }
    }
}

#[derive(Clone)]
struct RemoteJob {
    name: String,
    created: Option<String>,
}

/// What a cancel has to undo: the job and the snapshot ref of the attempt in flight.
#[derive(Default)]
pub(crate) struct Live {
    job: Option<RemoteJob>,
    pub snapshot: Option<String>,
    pub kept: bool,
}

enum Attempt {
    Done(Completion),
    Preempted,
}

/// Lines `receive_script` prints on stdout as it enters each step after the transfer.
const CHECKOUT_MARKER: &str = "offload:phase:checkout";
const TOOLCHAIN_MARKER: &str = "offload:phase:toolchain";
const CHECKOUT_DONE: &str = "offload:done:checkout";
const CACHE_RESTORE_START: &str = "offload:phase:cache_restore";
const CACHE_RESTORE_DONE: &str = "offload:done:cache_restore";

/// Writes the bundle from stdin, checks it out at the checkout path, restores any cached build paths,
/// and installs the pinned toolchain.
fn receive_script(id: &str, cache_paths: &[String]) -> String {
    let mut cache_section = format!("echo {CHECKOUT_DONE}\n");
    if !cache_paths.is_empty() {
        let excludes = cache_paths
            .iter()
            .map(|p| format!("-e {} -e {}", quote(&format!("/{p}")), quote(&format!("/{p}/**"))))
            .collect::<Vec<_>>()
            .join(" ");
        let paths = cache_paths.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
        cache_section = format!(
            r#"if [ -n "${{OFFLOAD_INPLACE:-}}" ]; then
  git clean -q -fdx {excludes}
fi
echo {CHECKOUT_DONE}
if [ -z "${{OFFLOAD_INPLACE:-}}" ] && [ -n "${{OFFLOAD_CACHE_DIR:-}}" ]; then
  echo {CACHE_RESTORE_START}
  src=$(readlink -f "$OFFLOAD_CACHE_DIR/current" 2>/dev/null || true)
  if [ -n "$src" ] && [ -d "$src" ]; then
    for p in {paths}; do
      if [ -e "$src/$p" ]; then
        if git ls-files --error-unmatch -- ":(literal)$p" >/dev/null 2>&1; then
          continue
        fi
        unsafe=0
        q=$p
        while [ "${{q%/*}}" != "$q" ]; do
          q=${{q%/*}}
          if [ -L "$OFFLOAD_WORKDIR/$q" ]; then unsafe=1; break; fi
        done
        if [ "$unsafe" -eq 1 ] || [ -L "$OFFLOAD_WORKDIR/$p" ]; then
          continue
        fi
        rm -rf "$OFFLOAD_WORKDIR/$p"
        mkdir -p "$(dirname "$OFFLOAD_WORKDIR/$p")"
        cp --reflink=auto -a "$src/$p" "$OFFLOAD_WORKDIR/$p" 2>/dev/null || cp -a "$src/$p" "$OFFLOAD_WORKDIR/$p" 2>/dev/null || true
      fi
    done
  fi
  echo {CACHE_RESTORE_DONE}
fi
"#
        );
    }
    format!(
        r#"set -e
b=$(mktemp)
trap 'rm -f "$b"' EXIT
cat > "$b"
echo {CHECKOUT_MARKER}
mkdir -p "$OFFLOAD_WORKDIR"
cd "$OFFLOAD_WORKDIR"
if [ ! -d .git ]; then
  git init -q
fi
git fetch -q "$b" +refs/offload/snapshot/{id}:refs/offload/snapshot
git checkout -q -f --detach refs/offload/snapshot
{cache_section}if [ -f rust-toolchain.toml ]; then
  echo {TOOLCHAIN_MARKER}
  log=$(mktemp)
  rustup toolchain install > "$log" 2>&1 || {{ cat "$log" >&2; exit 1; }}
fi
"#
    )
}

/// Bundles what the command changed since the snapshot to stdout; nothing at all when it changed nothing.
fn result_script(cache_paths: &[String]) -> String {
    let unstage = if cache_paths.is_empty() {
        String::new()
    } else {
        let paths = cache_paths.iter().map(|p| quote(&format!(":(literal){p}"))).collect::<Vec<_>>().join(" ");
        format!("git reset -q -- {paths} 2>/dev/null || true\n")
    };
    format!(
        r#"set -e
cd "$OFFLOAD_WORKDIR"
git add -A
{unstage}if git diff --cached --quiet; then exit 0; fi
git -c user.name=offload -c user.email=offload@localhost -c commit.gpgsign=false commit -q -m "offload result"
git update-ref refs/offload/result HEAD
git bundle create -q - refs/offload/result ^refs/offload/snapshot
"#
    )
}

fn save_cache_script(id: &str, cache_paths: &[String]) -> String {
    let paths = cache_paths.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
    format!(
        r#"set -e
[ -n "${{OFFLOAD_CACHE_DIR:-}}" ] || exit 0
cd "$OFFLOAD_WORKDIR"
gen="gen.{id}"
tmp="$OFFLOAD_CACHE_DIR/$gen"
link="$OFFLOAD_CACHE_DIR/.link.{id}"
prev=$(readlink "$OFFLOAD_CACHE_DIR/current" 2>/dev/null || true)
rm -rf "$tmp" "$link"
trap 'rm -rf "$tmp" "$link"' EXIT
mkdir -p "$tmp"
copied=0
for p in {paths}; do
  if [ -e "$p" ] && [ ! -L "$p" ]; then
    mkdir -p "$tmp/$(dirname "$p")"
    cp --reflink=auto -a "$p" "$tmp/$p" 2>/dev/null || cp -a "$p" "$tmp/$p"
    copied=1
  fi
done
if [ "$copied" -eq 1 ]; then
  ln -s "$gen" "$link"
  mv -fT "$link" "$OFFLOAD_CACHE_DIR/current"
  trap - EXIT
else
  rm -rf "$tmp" "$OFFLOAD_CACHE_DIR/current"
  trap - EXIT
fi
for d in "$OFFLOAD_CACHE_DIR"/gen.*; do
  [ -d "$d" ] || continue
  base=$(basename "$d")
  if [ "$base" != "$gen" ] && [ "$base" != "$prev" ]; then
    rm -rf "$d"
  fi
done
"#
    )
}

const RUN_SCRIPT: &str = r#"cd "$OFFLOAD_WORKDIR" && exec "$@""#;

// The stderr relay proves that a byte came from the remote command, not the transport.
fn traced_run_script(token: &str) -> String {
    format!(
        r#"cd "$OFFLOAD_WORKDIR" || exit
fallback() {{ printf '\036{token}:stdout\n'; exec "$@"; }}
command -v dd >/dev/null 2>&1 || fallback "$@"
trace=$(mktemp -d 2>/dev/null) || fallback "$@"
trap 'rm -rf "$trace"' EXIT
mkfifo "$trace/stderr" 2>/dev/null || {{ rm -rf "$trace"; fallback "$@"; }}
(
  dd bs=1 count=1 of="$trace/first" 2>/dev/null
  if [ -s "$trace/first" ]; then
    printf '\036{token}:stderr\n'
    cat "$trace/first" -
  fi
) < "$trace/stderr" >&2 &
relay=$!
if [ -x /usr/bin/time ] && /usr/bin/time --version 2>/dev/null | LC_ALL=C grep -Eq '^time \(GNU|^GNU time'; then
  printf '\036{token}:stdout\n'
  /usr/bin/time -o "$trace/usage" -f '%U %S %M' -- "$@" 2> "$trace/stderr"
else
  printf '\036{token}:stdout\n'
  (exec "$@") 2> "$trace/stderr"
fi
rc=$?
wait "$relay"
usage=
if [ -s "$trace/usage" ]; then usage=$(tail -n 1 "$trace/usage"); fi
printf '\036{token}:finished %s\n' "$usage"
exit "$rc""#
    )
}

pub struct Fetch {
    pub on_success: Vec<String>,
    pub always: Vec<String>,
}

impl Fetch {
    fn validate(self) -> Result<Self> {
        fn check(flag: &str, paths: Vec<String>) -> Result<Vec<String>> {
            paths
                .iter()
                .map(|path| {
                    let clean = artifacts::relative(Path::new(path)).with_context(|| format!("{flag} {path:?}"))?;
                    Ok(clean.into_os_string().into_string().expect("normalized UTF-8 path"))
                })
                .collect()
        }
        Ok(Self { on_success: check("--fetch", self.on_success)?, always: check("--fetch-always", self.always)? })
    }
}

/// Single-quotes `s` for sh.
pub(crate) fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn fetch_script(path: &str) -> String {
    format!(
        r#"set -e
cd "$OFFLOAD_WORKDIR"
path={}
p=$path
while [ "${{p%/*}}" != "$p" ]; do
    p=${{p%/*}}
    if [ -L "$p" ]; then
        printf 'symlink in artifact path: %s\n' "$p" >&2
        exit 1
    fi
done
exec tar -cf - -- "$path"
"#,
        quote(path)
    )
}

/// Runs `command` in a Job, copies back requested artifacts, and returns its exit status.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    cwd: &Path,
    destination: Option<&str>,
    os: Option<Os>,
    arch: Option<&str>,
    command: Vec<String>,
    fetch: Fetch,
    ports: Vec<PortSpec>,
    no_cache: bool,
    track: &Tracker,
) -> Result<Completion> {
    validate_ports(&ports)?;
    let user = User::load()?;
    let live = Mutex::new(Live::default());
    let fetch = fetch.validate()?;
    let work = RunWork { command: &command, fetch: &fetch, ports: &ports, no_cache, live: &live, track };
    match user {
        User::Fleet { destinations, policy: Some(policy) } if destination.is_none() && policy.automatic => {
            let root = git::toplevel(cwd).await?;
            let origin = git::origin(&root).await;
            track.repository(&root, origin.as_ref().ok().and_then(|o| o.as_deref()));
            let common = git::common_dir(&root).await?;
            let request = RepoRequest::read(&root, origin?.as_deref())?;
            let evaluator = Evaluator::prepare(policy, &destinations, Some(&common), &request, os, arch);
            let route = Route { destinations, evaluator, common: &common, request: &request, arch };
            let mut active = None;
            let result = until_signal(route.run(&root, &work, &mut active)).await;
            finalize(&root, active.as_ref(), &live, track, result).await
        }
        user => {
            let ctx = Ctx::pinned(cwd, user, destination, os, arch, false, track).await?;
            let flow = async {
                let snap = work.snapshot(&ctx.repo.root).await?;
                let started = work.start(&ctx, &snap, false).await?;
                work.finish(&ctx, &snap, started).await
            };
            cancellable(&ctx, &live, track, flow).await
        }
    }
}

/// Drives `work` until a signal cancels it, then undoes what `live` records.
pub(crate) async fn cancellable(
    ctx: &Ctx,
    live: &Mutex<Live>,
    track: &Tracker,
    work: impl Future<Output = Result<Completion>>,
) -> Result<Completion> {
    let result = until_signal(async {
        let admitted_work = async {
            if let Some(observer) = &ctx.observer {
                let result = observer.evaluate(track, Some(&ctx.destination), Stage::Run, Duration::ZERO, None).await;
                track.recommendation(
                    &Sample { stage: Stage::Run, elapsed: Duration::ZERO, at: SystemTime::now(), result },
                    None,
                );
            }
            ctx.admit(track).await?;
            ctx.with_deadline(work).await
        };
        let observe_waits = async {
            if let Some(observer) = &ctx.observer {
                ctx.waits.watch(observer, &ctx.destination, track, None).await;
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            biased;
            result = admitted_work => result,
            () = observe_waits => unreachable!(),
        }
    })
    .await;
    finalize(&ctx.repo.root, Some(ctx), live, track, result).await
}

async fn until_signal(work: impl Future<Output = Result<Completion>>) -> Result<Completion> {
    let mut int = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    tokio::select! {
        biased;
        _ = int.recv() => {},
        _ = term.recv() => {},
        _ = hup.recv() => {},
        result = work => return result,
    }
    eprintln!("offload: cancelled");
    Ok(Completion { outcome: Outcome::Cancelled, code: 130 })
}

async fn finalize(
    root: &Path,
    ctx: Option<&Ctx>,
    live: &Mutex<Live>,
    track: &Tracker,
    result: Result<Completion>,
) -> Result<Completion> {
    track.phase(Phase::Cleanup);
    let stopped = match ctx {
        Some(ctx) => stop_job(ctx, live, track).await,
        None => Ok(()),
    };
    let (snapshot, kept) = {
        let mut l = live.lock().unwrap();
        (l.snapshot.take(), std::mem::take(&mut l.kept))
    };
    if let (Some(id), false) = (snapshot, kept) {
        git::delete_ref(root, &format!("refs/offload/snapshot/{id}")).await;
    }
    if let Err(e) = stopped {
        if result.as_ref().is_ok_and(|completion| completion.code == 0) {
            return Err(e);
        }
        eprintln!("offload: {e:#}");
    }
    result
}

async fn stop_job(ctx: &Ctx, live: &Mutex<Live>, track: &Tracker) -> Result<()> {
    let job = live.lock().unwrap().job.clone();
    let Some(job) = job else { return Ok(()) };
    let result = async {
        if ctx.limits.is_none() && !(ctx.routed && matches!(ctx.backend, Backend::Kube(_))) {
            ctx.backend.stop(&job.name).await;
            return Ok(());
        }
        let created = job.created.as_deref().context("remote creation was not acknowledged")?;
        tokio::time::timeout(Duration::from_secs(30), ctx.backend.stop_confirmed(&job.name, created))
            .await
            .context("remote cleanup timed out")??;
        if ctx.limits.is_some() {
            track.clear_job(&job.name)?;
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;
    live.lock().unwrap().job = None;
    result.with_context(|| {
        if ctx.limits.is_some() {
            format!("slot retained for {}; see offload fleet", job.name)
        } else {
            format!("cleanup not confirmed for {}", job.name)
        }
    })
}

struct Route<'a> {
    destinations: BTreeMap<String, Destination>,
    evaluator: Evaluator,
    common: &'a Path,
    request: &'a RepoRequest,
    arch: Option<&'a str>,
}

impl Route<'_> {
    async fn select(&self, track: &Tracker) -> Result<String> {
        let mut since = None::<Instant>;
        loop {
            let elapsed = since.map_or(Duration::ZERO, |since| since.elapsed());
            let result = self.evaluator.evaluate(track, None, Stage::Run, elapsed, None).await;
            let sample = Sample { stage: Stage::Run, elapsed, at: SystemTime::now(), result };
            if let Some(name) = &sample.result.destination {
                track.route(&sample, RouteAction::Selected, None)?;
                return Ok(name.clone());
            }
            if sample.result.decision != Decision::WaitRequested {
                track.route(&sample, RouteAction::NoSelection, None)?;
                bail!("automatic routing did not select a destination ({:?})", sample.result.decision);
            }
            track.route(&sample, RouteAction::KeepWaiting, None)?;
            if since.is_none() {
                since = Some(Instant::now());
                track.phase(Phase::PolicyWait);
                eprintln!("offload: waiting for routing policy to select a destination");
            }
            tokio::time::sleep(INTERVAL).await;
        }
    }

    async fn run(&self, root: &Path, work: &RunWork<'_>, active: &mut Option<Ctx>) -> Result<Completion> {
        let track = work.track;
        let mut tried = BTreeSet::new();
        let mut name = self.select(track).await?;
        let snap = work.snapshot(root).await?;
        loop {
            let destination = &self.destinations[&name];
            destination.authorize(Some(self.common))?;
            *active = Some(Ctx::prepare(destination, self.request, self.arch, true)?);
            let ctx = active.as_ref().unwrap();
            tried.insert(name.clone());
            let reconsider = || ctx.waits.watch(&self.evaluator, &name, track, Some(&tried));
            let step = tokio::select! {
                biased;
                admitted = ctx.admit(track) => {
                    admitted?;
                    ctx.with_deadline(async {
                        let started = tokio::select! {
                            biased;
                            started = work.start(ctx, &snap, false) => started?,
                            switch = reconsider() => return Ok(RouteStep::Switch(switch)),
                        };
                        work.finish(ctx, &snap, started).await.map(RouteStep::Done)
                    }).await?
                },
                switch = reconsider() => RouteStep::Switch(switch),
            };
            let sample = match step {
                RouteStep::Switch(sample) => sample,
                RouteStep::Done(completion) => return Ok(completion),
            };
            track.route(&sample, RouteAction::SwitchRequested, Some(&name))?;
            track.phase(Phase::RouteCleanup);
            if let Err(error) = stop_job(ctx, work.live, track).await {
                track.recommendation(&sample, Some((RouteAction::WithdrawalUnconfirmed, Some(&name))));
                return Err(error).context("cannot withdraw the pending job; not switching destinations");
            }
            if ctx.limits.is_some() {
                track.release()?;
            }
            track.route(&sample, RouteAction::Switched, Some(&name))?;
            name = sample.result.destination.unwrap();
        }
    }
}

enum RouteStep {
    Done(Completion),
    Switch(Sample),
}

impl From<Completion> for RouteStep {
    fn from(completion: Completion) -> Self {
        Self::Done(completion)
    }
}

struct RunWork<'a> {
    command: &'a [String],
    fetch: &'a Fetch,
    ports: &'a [PortSpec],
    no_cache: bool,
    live: &'a Mutex<Live>,
    track: &'a Tracker,
}

struct Started {
    name: String,
    target: String,
}

impl RunWork<'_> {
    async fn snapshot(&self, root: &Path) -> Result<Snapshot> {
        self.track.phase(Phase::Snapshot);
        let snap = git::snapshot(root).await.context("cannot snapshot the worktree")?;
        self.live.lock().unwrap().snapshot = Some(snap.id.clone());
        Ok(snap)
    }

    async fn start(&self, ctx: &Ctx, snap: &Snapshot, retry: bool) -> Result<Started> {
        let repo = &ctx.repo;
        let name = if retry {
            job::job_name(&repo.name, &uuid::Uuid::new_v4().simple().to_string())
        } else {
            ctx.job_name(&snap.id)
        };
        self.track.phase(Phase::BaseLookup);
        let base = match snap.head.as_deref() {
            Some(head) => ctx.backend.find_base(&repo.root, head, &repo.name, &repo.image).await,
            None => None,
        };
        let remote_ports: Vec<u16> = self.ports.iter().map(|p| p.remote).collect();
        let cache_key = (!self.no_cache && !repo.cache_paths.is_empty() && ctx.backend.cache_enabled())
            .then(|| worktree_cache_key(&repo.name, &repo.root));
        let preferred_node = if cache_key.is_some() && ctx.backend.kube_cache_enabled() {
            self.track.last_node(&ctx.destination, &repo.root)
        } else {
            None
        };
        let cache = cache_key.as_deref().map(|key| JobCache {
            key,
            paths: &repo.cache_paths,
            preferred_node: preferred_node.as_deref(),
        });
        let job = Job {
            name: &name,
            run_id: &snap.id,
            image: &repo.image,
            workdir: &repo.workdir,
            arch: &repo.arch,
            placement: &repo.placement,
            resources: &repo.resources,
            base: base.as_ref().map(|b| b.1.as_str()),
            ports: &remote_ports,
            cache,
        };
        let r = job.resources;
        let scheduled = !matches!(ctx.backend, Backend::Ssh(_));
        self.track.attempt(
            &ctx.destination,
            ctx.backend.name(),
            &name,
            &serde_json::json!({
                "cpu": scheduled.then_some(r.cpu),
                "cpu_limit": matches!(ctx.backend, Backend::Modal(_)).then(|| r.cpu.max(f64::from(r.cargo_jobs))),
                "memory_mib": scheduled.then_some(r.memory_mib),
                "ephemeral_storage": matches!(ctx.backend, Backend::Kube(_)).then_some(&r.ephemeral_storage),
                "cargo_jobs": r.cargo_jobs,
                "timeout_secs": (scheduled || ctx.limits.is_some()).then_some(r.timeout),
            }),
        );
        self.track.phase(Phase::Start);
        let target = ctx.start(&job, self.live, self.track).await?;
        Ok(Started { name, target })
    }

    async fn finish(&self, ctx: &Ctx, snap: &Snapshot, started: Started) -> Result<Completion> {
        match attempt(self, ctx, snap, started, true).await? {
            Attempt::Done(completion) => Ok(completion),
            Attempt::Preempted => {
                self.track.phase(Phase::RetryCleanup);
                stop_job(ctx, self.live, self.track).await?;
                eprintln!("offload: preempted; running again");
                let started = self.start(ctx, snap, true).await?;
                match attempt(self, ctx, snap, started, false).await? {
                    Attempt::Done(completion) => Ok(completion),
                    Attempt::Preempted => unreachable!("a second attempt does not report preemption"),
                }
            }
        }
    }
}

async fn attempt(work: &RunWork<'_>, ctx: &Ctx, snap: &Snapshot, started: Started, may_retry: bool) -> Result<Attempt> {
    let RunWork { command, fetch, ports, no_cache, live, track } = work;
    let Started { name, target: pod } = started;
    let repo = &ctx.repo;
    let cache_paths: &[String] = if *no_cache || !ctx.backend.cache_enabled() { &[] } else { &repo.cache_paths };
    receive(&ctx.backend, &pod, snap, cache_paths, track).await?;

    let mut forwarder = if ports.is_empty() {
        None
    } else {
        let forwarder = ctx.backend.forward(&pod, ports).await?;
        for b in forwarder.bound() {
            track.port(b.local, b.remote);
            eprintln!("offload: forwarding 127.0.0.1:{} -> {}", b.local, b.remote);
        }
        Some(forwarder)
    };

    track.phase(Phase::Command);
    let (code, last) = {
        let cmd = stream(&ctx.backend, &pod, command, track);
        tokio::pin!(cmd);
        let mut warned = false;
        loop {
            tokio::select! {
                res = &mut cmd => break res?,
                msg = async {
                    match &mut forwarder {
                        Some(f) if !warned => f.wait_unexpected().await,
                        _ => std::future::pending().await,
                    }
                } => {
                    warned = true;
                    eprintln!("offload: port forwarding stopped unexpectedly ({msg})");
                }
            }
        }
    };
    drop(forwarder);
    let outcome = if code == 0 {
        Outcome::Succeeded
    } else {
        if may_retry && ctx.backend.preempted(&name).await {
            return Ok(Attempt::Preempted);
        }
        if ctx.backend.connection_lost(code, &last) {
            eprintln!("offload: connection to the job lost; run the command again");
            return Ok(Attempt::Done(Completion { outcome: Outcome::ConnectionLost, code }));
        }
        if code == 137 && oom_killed(&ctx.backend, &pod).await {
            eprintln!("offload: killed: out of memory (limit {})", repo.resources.memory);
            Outcome::OutOfMemory
        } else {
            Outcome::CommandFailed
        }
    };
    let mut completion = Completion { outcome, code };

    track.phase(Phase::Results);
    if !cache_paths.is_empty()
        && ctx.backend.kube_cache_enabled()
        && matches!(outcome, Outcome::Succeeded | Outcome::CommandFailed)
        && let Err(e) = save_cache(&ctx.backend, &pod, &snap.id, cache_paths).await
    {
        eprintln!("offload: could not save cache: {e:#}");
    }
    let result = snap.dir().join("result.bundle");
    match fetch_result(&ctx.backend, &pod, cache_paths, &result).await {
        Ok(()) => {
            if std::fs::metadata(&result).map(|m| m.len() > 0).unwrap_or(false) {
                match git::apply_result(&repo.root, snap, &result).await {
                    Ok(Applied::Clean) => {}
                    Ok(Applied::Kept(paths)) => {
                        eprintln!("{}", git::kept_message(&snap.id, &paths));
                        live.lock().unwrap().kept = true;
                    }
                    Err(e) => {
                        eprintln!("offload: could not apply the result: {e:#}");
                        if code == 0 {
                            completion = Completion { outcome: Outcome::Error, code: 1 };
                        }
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("offload: could not fetch the result: {e:#}");
            if code == 0 {
                completion = Completion { outcome: Outcome::Error, code: 1 };
            }
        }
    }
    let mut paths: BTreeSet<&str> = fetch.always.iter().map(String::as_str).collect();
    if code == 0 {
        paths.extend(fetch.on_success.iter().map(String::as_str));
    }
    let mut fetched = Vec::new();
    let mut fetch_failed = false;
    for (i, path) in paths.into_iter().enumerate() {
        match fetch_path(&ctx.backend, &pod, snap.dir(), i, path).await {
            Ok(item) => {
                match item.install(&repo.root) {
                    Ok(()) => track.artifact(path, ArtifactStatus::Copied, None),
                    Err(e) => {
                        track.artifact(path, ArtifactStatus::CopyFailed, Some(&e));
                        eprintln!("offload: could not copy fetched {path} into the worktree: {e:#}");
                        fetch_failed = true;
                    }
                }
                fetched.push(item);
            }
            Err(e) => {
                track.artifact(path, ArtifactStatus::FetchFailed, Some(&e));
                eprintln!("offload: could not fetch {path}: {e:#}");
                fetch_failed = true;
            }
        }
    }
    match artifacts::retain(track.id(), &fetched) {
        Ok(true) => {
            for item in &fetched {
                track.artifact(item.path(), ArtifactStatus::Retained, None);
            }
            eprintln!("offload: artifacts retained for run {}", track.id());
        }
        Ok(false) => {}
        Err(e) => {
            for item in &fetched {
                track.artifact(item.path(), ArtifactStatus::RetentionFailed, Some(&e));
            }
            eprintln!("offload: could not retain fetched artifacts: {e:#}");
            fetch_failed = true;
        }
    }
    if code == 0 && fetch_failed {
        completion = Completion { outcome: Outcome::Error, code: 1 };
    }
    Ok(Attempt::Done(completion))
}

async fn fetch_path(backend: &Backend, pod: &str, scratch: &Path, index: usize, path: &str) -> Result<Fetched> {
    let args = ["sh".to_string(), "-c".to_string(), fetch_script(path)];
    let archive = scratch.join("fetch.tar");
    let file = std::fs::File::create(&archive)?;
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
    Fetched::unpack(std::fs::File::open(archive)?, path, &scratch.join(format!("artifact-{index}")))
}

pub(crate) async fn receive(
    backend: &Backend,
    pod: &str,
    snap: &git::Snapshot,
    cache_paths: &[String],
    track: &Tracker,
) -> Result<()> {
    track.phase(Phase::Upload);
    let args = ["sh".to_string(), "-c".to_string(), receive_script(&snap.id, cache_paths)];
    let bundle = std::fs::File::open(&snap.bundle).context("cannot open the snapshot bundle")?;
    let mut child = backend
        .exec(pod, true, &args)
        .stdin(Stdio::from(bundle))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().context("no stdout")?).split(b'\n');
    // Stdout is read only for the markers and never forwarded.
    let follow = async {
        let (mut checkout, mut cache) = (None::<Instant>, None::<Instant>);
        while let Some(line) = lines.next_segment().await? {
            if line == CHECKOUT_MARKER.as_bytes() {
                checkout = Some(Instant::now());
                track.phase(Phase::Checkout);
            } else if line == CHECKOUT_DONE.as_bytes() {
                if let Some(started) = checkout.take() {
                    track.checkout(started.elapsed());
                }
            } else if line == CACHE_RESTORE_START.as_bytes() {
                cache = Some(Instant::now());
                track.phase(Phase::CacheRestore);
            } else if line == CACHE_RESTORE_DONE.as_bytes() {
                if let Some(started) = cache.take() {
                    track.cache_restore(started.elapsed());
                }
            } else if line == TOOLCHAIN_MARKER.as_bytes() {
                track.phase(Phase::Toolchain);
            }
        }
        Ok(())
    };
    let (out, ()) = tokio::try_join!(child.wait_with_output(), follow)?;
    if !out.status.success() {
        bail!("cannot copy the worktree into the job: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

struct CommandPipe<R> {
    reader: R,
    marker: Option<String>,
    pending: Vec<u8>,
    eof: bool,
}

impl<R: AsyncReadExt + Unpin> CommandPipe<R> {
    fn new(reader: R, token: Option<&str>) -> Self {
        Self { reader, marker: token.map(|token| format!("\x1e{token}:")), pending: Vec::new(), eof: false }
    }

    // Control records are short and independently framed; command data need not be UTF-8 or line-buffered.
    async fn next(&mut self) -> Result<Option<(bool, Vec<u8>)>> {
        loop {
            if !self.pending.is_empty() {
                let n = self.pending.len();
                let mut data = n;
                if let Some(marker) = &self.marker {
                    let marker = marker.as_bytes();
                    if let Some(start) = self.pending.windows(marker.len()).position(|w| w == marker) {
                        if start != 0 {
                            data = start;
                        } else if let Some(end) = self.pending.iter().position(|&b| b == b'\n') {
                            let mut frame: Vec<_> = self.pending.drain(..=end).collect();
                            frame.pop();
                            frame.drain(..marker.len());
                            return Ok(Some((true, frame)));
                        } else if !self.eof && n < 128 {
                            data = 0;
                        }
                    } else if !self.eof {
                        let partial =
                            (1..marker.len().min(n + 1)).rev().find(|&len| self.pending.ends_with(&marker[..len]));
                        data -= partial.unwrap_or(0);
                    }
                }
                if data != 0 {
                    return Ok(Some((false, self.pending.drain(..data).collect())));
                }
            }
            if self.eof {
                return Ok(None);
            }
            let mut buf = [0; 8192];
            let n = self.reader.read(&mut buf).await?;
            self.eof = n == 0;
            self.pending.extend_from_slice(&buf[..n]);
        }
    }
}

fn command_usage(frame: &[u8]) -> Option<CommandUsage> {
    fn cpu_ms(s: &str) -> Option<u64> {
        let secs: f64 = s.replace(',', ".").parse().ok()?;
        (secs.is_finite() && secs >= 0.0).then(|| (secs * 1000.0).round() as u64)
    }
    let mut parts = std::str::from_utf8(frame).ok()?.split_ascii_whitespace();
    let usage = CommandUsage {
        cpu_user_ms: cpu_ms(parts.next()?)?,
        cpu_system_ms: cpu_ms(parts.next()?)?,
        peak_rss_bytes: parts.next()?.parse::<u64>().ok()?.checked_mul(1024)?,
    };
    parts.next().is_none().then_some(usage)
}

/// Keeps the last stderr line because it tells whether the command ended or the connection did.
pub(crate) async fn stream(backend: &Backend, pod: &str, command: &[String], track: &Tracker) -> Result<(i32, String)> {
    let token = track.tracing_attempt().then(|| track.id());
    let script = token.map_or_else(|| RUN_SCRIPT.into(), traced_run_script);
    let mut args = vec!["sh".into(), "-c".into(), script, "sh".into()];
    args.extend(backend.wrapper().iter().chain(command).cloned());
    let mut child = backend
        .exec(pod, false, &args)
        .stdin(Stdio::null())
        .stdout(if track.json() || token.is_some() { Stdio::piped() } else { Stdio::inherit() })
        .stderr(Stdio::piped())
        .spawn()?;
    let mut err = CommandPipe::new(child.stderr.take().context("no stderr")?, token);
    let stdout = child.stdout.take();
    let copy_stdout = async {
        if let Some(stdout) = stdout {
            let mut pipe = CommandPipe::new(stdout, token);
            let mut out = tokio::io::stdout();
            let mut started = None::<Instant>;
            while let Some((control, bytes)) = pipe.next().await? {
                if control {
                    if bytes == b"stdout" {
                        started = Some(Instant::now());
                    } else if let (Some(started), Some(usage)) = (started, bytes.strip_prefix(b"finished ")) {
                        track.execution(started.elapsed(), command_usage(usage).as_ref());
                    }
                    continue;
                }
                if started.is_some() {
                    track.first_output();
                }
                if track.json() {
                    track.output(Some("stdout"), &bytes);
                } else {
                    out.write_all(&bytes).await?;
                    out.flush().await?;
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    };
    let copy_stderr = async {
        let mut out = tokio::io::stderr();
        let (mut line, mut last) = (Vec::new(), String::new());
        let mut command_output_follows = false;
        while let Some((control, bytes)) = err.next().await? {
            if control {
                command_output_follows |= bytes == b"stderr";
                continue;
            }
            if std::mem::take(&mut command_output_follows) {
                track.first_output();
            }
            if track.json() {
                // The backend writes its own diagnostics into the same pipe as the command's stderr.
                track.output(None, &bytes);
            } else {
                out.write_all(&bytes).await?;
                out.flush().await?;
            }
            for b in bytes {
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
        Ok::<String, anyhow::Error>(last)
    };
    let ((), last) = tokio::try_join!(copy_stdout, copy_stderr)?;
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

/// Persists cached build paths back to the Kubernetes node-local cache directory.
async fn save_cache(backend: &Backend, pod: &str, id: &str, cache_paths: &[String]) -> Result<()> {
    let args = ["sh".to_string(), "-c".to_string(), save_cache_script(id, cache_paths)];
    let out = backend
        .exec(pod, false, &args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?
        .wait_with_output()
        .await?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Saves the result bundle to `path`; an empty file means the command changed nothing.
async fn fetch_result(backend: &Backend, pod: &str, cache_paths: &[String], path: &Path) -> Result<()> {
    let args = ["sh".to_string(), "-c".to_string(), result_script(cache_paths)];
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
