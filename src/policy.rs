use crate::config::{BackendConfig, Destination, Os, Rejected, RepoRequest};
use crate::state::Tracker;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;

pub(crate) const INTERVAL: Duration = Duration::from_secs(1);
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_JSON: usize = 16 * 1024;

#[derive(Debug)]
pub struct Policy {
    pub(crate) automatic: bool,
    rule: Rule,
}

#[derive(Debug)]
enum Rule {
    Ordered(Vec<Entry>),
    Program(PathBuf),
    Invalid,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    destination: String,
    max_wait_secs: Option<u64>,
}

impl Policy {
    pub(crate) fn parse(value: toml::Value, destinations: &BTreeMap<String, Destination>) -> Self {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            order: Option<Vec<Entry>>,
            program: Option<PathBuf>,
            #[serde(rename = "automatic")]
            _automatic: Option<bool>,
        }
        let automatic = value.get("automatic").and_then(toml::Value::as_bool) == Some(true);
        let rule = match value.try_into::<Raw>() {
            Ok(Raw { order: Some(order), program: None, .. }) if !order.is_empty() => {
                let mut names = BTreeSet::new();
                if order.iter().all(|e| destinations.contains_key(&e.destination) && names.insert(&e.destination)) {
                    Rule::Ordered(order)
                } else {
                    Rule::Invalid
                }
            }
            Ok(Raw { order: None, program: Some(program), .. }) if program.is_absolute() => Rule::Program(program),
            _ => Rule::Invalid,
        };
        Self { automatic, rule }
    }

    pub(crate) fn valid(&self) -> bool {
        !matches!(self.rule, Rule::Invalid)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    Run,
    LocalQueue,
    KubernetesPending,
}

#[derive(Clone, Copy)]
struct Wait {
    stage: Stage,
    since: Instant,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum BackendKind {
    Kubernetes,
    Modal,
    Ssh,
}

#[derive(Serialize)]
struct Candidate {
    destination: String,
    backend: BackendKind,
    os: Os,
    arch: Vec<String>,
    #[serde(skip)]
    max_concurrent: Option<u32>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Exclusion {
    RepoNotAllowed,
    OsMismatch,
    PlatformMismatch,
    BackendRequirements,
    ResourceLimits,
    LocalSlotsUnavailable,
    WaitThresholdReached,
    AlreadyTried,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Decision {
    Recommended,
    WaitRequested,
    NoEligibleDestination,
    InvalidPolicy,
    StateUnavailable,
    Abstained,
    ProgramUnavailable,
    ProgramFailed,
    ProgramTimedOut,
    InputTooLarge,
    OutputTooLarge,
    InvalidResponse,
    IneligibleRecommendation,
}

#[derive(PartialEq, Eq, Serialize)]
pub(crate) struct Recommendation {
    pub(crate) decision: Decision,
    pub(crate) destination: Option<String>,
    excluded: BTreeMap<String, Exclusion>,
}

pub(crate) struct Evaluator {
    policy: Policy,
    candidates: Vec<Candidate>,
    excluded: BTreeMap<String, Exclusion>,
}

impl Evaluator {
    pub(crate) fn prepare(
        policy: Policy,
        destinations: &BTreeMap<String, Destination>,
        common: Option<&Path>,
        request: &RepoRequest,
        os: Option<Os>,
        arch: Option<&str>,
    ) -> Self {
        let mut candidates = Vec::new();
        let mut excluded = BTreeMap::new();
        let destinations: Vec<_> = match &policy.rule {
            Rule::Ordered(order) => order.iter().map(|e| &destinations[&e.destination]).collect(),
            Rule::Program(_) => destinations.values().collect(),
            Rule::Invalid => Vec::new(),
        };
        for d in destinations {
            let result = if d.authorize(common).is_err() {
                Err(Exclusion::RepoNotAllowed)
            } else if os.is_some_and(|os| os != d.os()) {
                Err(Exclusion::OsMismatch)
            } else {
                request.prepare(d, arch).map_err(|why| match why {
                    Rejected::Backend(_) => Exclusion::BackendRequirements,
                    Rejected::Platform(_) => Exclusion::PlatformMismatch,
                    Rejected::Limits(_) => Exclusion::ResourceLimits,
                })
            };
            match result {
                Ok(repo) => candidates.push(Candidate {
                    destination: d.name.clone(),
                    backend: match d.backend {
                        BackendConfig::Kubernetes { .. } => BackendKind::Kubernetes,
                        BackendConfig::Modal { .. } => BackendKind::Modal,
                        BackendConfig::Ssh { .. } => BackendKind::Ssh,
                    },
                    os: d.os(),
                    arch: repo.arch,
                    max_concurrent: d.limits.map(|limits| limits.max_concurrent),
                }),
                Err(why) => {
                    excluded.insert(d.name.clone(), why);
                }
            }
        }
        Self { policy, candidates, excluded }
    }

    fn wait_limit(&self, destination: &str) -> Option<Duration> {
        let Rule::Ordered(order) = &self.policy.rule else { return None };
        order.iter().find(|e| e.destination == destination)?.max_wait_secs.map(Duration::from_secs)
    }

    pub(crate) async fn evaluate(
        &self,
        track: &Tracker,
        actual: Option<&str>,
        stage: Stage,
        elapsed: Duration,
        tried: Option<&BTreeSet<String>>,
    ) -> Recommendation {
        let mut excluded = self.excluded.clone();
        let mut candidates = Vec::new();
        let slots = if self.candidates.iter().any(|c| c.max_concurrent.is_some()) {
            match track.policy_slots() {
                Ok(slots) => slots,
                Err(_) => return Recommendation { decision: Decision::StateUnavailable, destination: None, excluded },
            }
        } else {
            BTreeMap::new()
        };
        let mut retain = None;
        let mut slots_unavailable = false;
        for c in &self.candidates {
            let current = stage != Stage::Run && actual == Some(c.destination.as_str());
            let limit = self.wait_limit(&c.destination);
            let reason = if !current && tried.is_some_and(|tried| tried.contains(&c.destination)) {
                Some(Exclusion::AlreadyTried)
            } else if current && limit.is_some_and(|limit| elapsed >= limit) {
                Some(Exclusion::WaitThresholdReached)
            } else if !limit.is_some_and(|limit| !limit.is_zero())
                && c.max_concurrent
                    .is_some_and(|max| slots.get(&c.destination).is_some_and(|slot| !slot.available(max)))
            {
                slots_unavailable = true;
                Some(Exclusion::LocalSlotsUnavailable)
            } else {
                if current && limit.is_some() {
                    retain = Some(&c.destination);
                }
                None
            };
            if let Some(reason) = reason {
                excluded.insert(c.destination.clone(), reason);
            } else {
                candidates.push(c);
            }
        }
        let result = match &self.policy.rule {
            Rule::Invalid => Err(Decision::InvalidPolicy),
            Rule::Ordered(_) => retain
                .or_else(|| candidates.first().map(|c| &c.destination))
                .cloned()
                .ok_or(Decision::NoEligibleDestination),
            Rule::Program(_) if candidates.is_empty() && !slots_unavailable => Err(Decision::NoEligibleDestination),
            Rule::Program(program) => {
                let query = Query {
                    version: 1,
                    stage,
                    elapsed_wait_ms: elapsed.as_millis(),
                    destination: actual,
                    candidates: &candidates,
                };
                match invoke(program, &query).await {
                    Ok(Reply::Action { action: Action::Wait }) => Err(Decision::WaitRequested),
                    Ok(Reply::Destination { destination: None }) => Err(Decision::Abstained),
                    Ok(Reply::Destination { destination: Some(choice) }) => {
                        match candidates.iter().find(|c| c.destination == choice) {
                            Some(c) => match c.max_concurrent {
                                Some(max) => match track.policy_slots() {
                                    Ok(slots) if slots.get(&choice).is_some_and(|slot| !slot.available(max)) => {
                                        excluded.insert(choice, Exclusion::LocalSlotsUnavailable);
                                        Err(Decision::IneligibleRecommendation)
                                    }
                                    Ok(_) => Ok(choice),
                                    Err(_) => Err(Decision::StateUnavailable),
                                },
                                None => Ok(choice),
                            },
                            None => Err(Decision::IneligibleRecommendation),
                        }
                    }
                    Err(why) => Err(why),
                }
            }
        };
        match result {
            Ok(destination) => {
                Recommendation { decision: Decision::Recommended, destination: Some(destination), excluded }
            }
            Err(decision) => Recommendation { decision, destination: None, excluded },
        }
    }
}

pub(crate) struct Waits(watch::Sender<Option<Wait>>);

impl Default for Waits {
    fn default() -> Self {
        Self(watch::Sender::new(None))
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RouteAction {
    Selected,
    NoSelection,
    KeepWaiting,
    SwitchRequested,
    WithdrawalUnconfirmed,
    Switched,
}

pub(crate) struct Sample {
    pub(crate) stage: Stage,
    pub(crate) elapsed: Duration,
    pub(crate) at: SystemTime,
    pub(crate) result: Recommendation,
}

impl Waits {
    pub(crate) fn set_wait(&self, stage: Option<Stage>) {
        self.0.send_if_modified(|wait| {
            if wait.map(|w| w.stage) == stage {
                return false;
            }
            *wait = stage.map(|stage| Wait { stage, since: Instant::now() });
            true
        });
    }

    pub(crate) async fn watch(
        &self,
        evaluator: &Evaluator,
        destination: &str,
        track: &Tracker,
        tried: Option<&BTreeSet<String>>,
    ) -> Sample {
        let mut receiver = self.0.subscribe();
        loop {
            let wait = *receiver.borrow_and_update();
            let Some(wait) = wait else {
                let _ = receiver.changed().await;
                continue;
            };
            let mut pending = VecDeque::<Sample>::new();
            let mut recorded = None;
            loop {
                let elapsed = wait.since.elapsed();
                let result = tokio::select! {
                    biased;
                    _ = receiver.changed() => break,
                    result = evaluator.evaluate(track, Some(destination), wait.stage, elapsed, tried) => result,
                };
                let sample = Sample { stage: wait.stage, elapsed, at: SystemTime::now(), result };
                if tried.is_some() && sample.result.destination.as_deref().is_some_and(|name| name != destination) {
                    return sample;
                }
                if pending.back().map(|sample| &sample.result).or(recorded.as_ref()) != Some(&sample.result) {
                    if pending.len() == 63 {
                        pending.pop_front();
                    }
                    pending.push_back(sample);
                }
                // A busy ledger must not block work or replace a sampled decision with a newer one.
                while let Some(sample) = pending.front() {
                    let action = tried.map(|_| (RouteAction::KeepWaiting, Some(destination)));
                    if !track.recommendation(sample, action) {
                        break;
                    }
                    recorded = pending.pop_front().map(|sample| sample.result);
                }
                let interval = evaluator
                    .wait_limit(destination)
                    .filter(|&limit| limit > elapsed)
                    .map_or(INTERVAL, |limit| INTERVAL.min(limit.saturating_sub(wait.since.elapsed())));
                tokio::select! {
                    _ = receiver.changed() => break,
                    _ = tokio::time::sleep(interval) => {}
                }
            }
        }
    }
}

#[derive(Serialize)]
struct Query<'a> {
    version: u8,
    stage: Stage,
    elapsed_wait_ms: u128,
    destination: Option<&'a str>,
    candidates: &'a [&'a Candidate],
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Reply {
    Destination {
        #[serde(deserialize_with = "Deserialize::deserialize")]
        destination: Option<String>,
    },
    Action {
        action: Action,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Wait,
}

struct ProcessGroup(i32);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if self.0 > 0 {
            // SAFETY: the negative child PID targets the process group created for this invocation.
            unsafe { libc::kill(-self.0, libc::SIGKILL) };
        }
    }
}

async fn invoke(program: &Path, query: &Query<'_>) -> Result<Reply, Decision> {
    let mut input = serde_json::to_vec(query).map_err(|_| Decision::InputTooLarge)?;
    if input.len() >= MAX_JSON {
        return Err(Decision::InputTooLarge);
    }
    input.push(b'\n');
    let mut child = Command::new(program)
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .process_group(0)
        .spawn()
        .map_err(|_| Decision::ProgramUnavailable)?;
    let mut group = ProcessGroup(child.id().and_then(|id| i32::try_from(id).ok()).ok_or(Decision::ProgramFailed)?);
    let mut stdin = child.stdin.take().ok_or(Decision::ProgramFailed)?;
    let mut stdout = child.stdout.take().ok_or(Decision::ProgramFailed)?.take(MAX_JSON as u64 + 1);
    let mut output = Vec::new();
    let io = async {
        tokio::try_join!(async move { stdin.write_all(&input).await }, stdout.read_to_end(&mut output),)
            .map_err(|_| Decision::ProgramFailed)?;
        if output.len() > MAX_JSON {
            return Err(Decision::OutputTooLarge);
        }
        let status = child.wait().await.map_err(|_| Decision::ProgramFailed)?;
        group.0 = 0;
        if !status.success() {
            return Err(Decision::ProgramFailed);
        }
        serde_json::from_slice(&output).map_err(|_| Decision::InvalidResponse)
    };
    tokio::time::timeout(PROGRAM_TIMEOUT, io).await.map_err(|_| Decision::ProgramTimedOut)?
}
