use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The kind of machine a job runs on.
#[derive(clap::ValueEnum, Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    #[default]
    Linux,
    Macos,
}

#[derive(Debug)]
pub enum User {
    Legacy { linux: Box<Destination>, macos: Option<Box<Destination>> },
    Fleet { destinations: BTreeMap<String, Destination>, policy: Option<crate::policy::Policy> },
}

#[derive(Debug)]
pub struct Destination {
    pub name: String,
    pub backend: BackendConfig,
    pub limits: Option<Limits>,
    placement: PlacementSettings,
    // None is legacy; an empty fleet allowlist grants no access.
    allow_repos: Option<Vec<PathBuf>>,
}

/// A host reached over ssh.
#[derive(Debug, Clone, PartialEq)]
pub struct SshConfig {
    /// An ssh destination (a `Host` alias in `~/.ssh/config`).
    pub host: String,
    /// Job directories go under `$HOME/<dir>` on the host; relative, without `..`.
    pub dir: String,
    /// Exported in every job.
    pub env: BTreeMap<String, String>,
    /// A command on the host that the job's command is appended to, such as one that queues for a free slot. The
    /// copying of the worktree and of results does not go through it.
    pub wrapper: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSsh {
    macos: Option<RawSshHost>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSshHost {
    host: Option<String>,
    dir: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    wrapper: Vec<String>,
}

impl SshConfig {
    fn resolve(raw: RawSshHost, table: &str) -> Result<SshConfig> {
        let Some(host) = raw.host.filter(|h| !h.is_empty()) else { bail!("{table}.host is required") };
        let dir = raw.dir.unwrap_or_else(|| "offload".into());
        let stays_inside =
            !dir.is_empty() && Path::new(&dir).components().all(|c| matches!(c, std::path::Component::Normal(_)));
        if !stays_inside {
            bail!("{table}.dir {dir} must be a relative path without ..");
        }
        if let Some(bad) = raw.env.keys().find(|k| !is_env_name(k)) {
            bail!("{table}.env: {bad} is not a variable name");
        }
        Ok(SshConfig { host, dir, env: raw.env, wrapper: raw.wrapper })
    }
}

fn is_env_name(k: &str) -> bool {
    let mut chars = k.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(Debug, Clone)]
pub enum BackendConfig {
    Kubernetes {
        registry: String,
        kubeconfig: PathBuf,
        context: Option<String>,
        namespace: String,
        cache_host_path: Option<PathBuf>,
    },
    Modal {
        app: String,
        environment: Option<String>,
    },
    Ssh {
        config: SshConfig,
        os: Os,
        arch: Option<&'static str>,
    },
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawUser {
    #[serde(default = "default_retention", deserialize_with = "parse_retention_days")]
    retention_days: Option<u32>,
    #[serde(default = "default_artifact_retention", deserialize_with = "parse_artifact_retention")]
    artifact_retention_hours: Option<u32>,
    backend: Option<String>,
    registry: Option<String>,
    kubeconfig: Option<String>,
    context: Option<String>,
    namespace: Option<String>,
    cache_host_path: Option<String>,
    modal: Option<RawUserModal>,
    ssh: Option<RawSsh>,
    placement: Option<PlacementSettings>,
    destinations: Option<BTreeMap<String, RawDestination>>,
    policy: Option<toml::Value>,
}

fn default_retention() -> Option<u32> {
    Some(30)
}

fn default_artifact_retention() -> Option<u32> {
    Some(24)
}

fn parse_retention_days<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<u32>, D::Error> {
    parse_retention(input, "retention_days")
}

fn parse_artifact_retention<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<u32>, D::Error> {
    parse_retention(input, "artifact_retention_hours")
}

fn parse_retention<'de, D: serde::Deserializer<'de>>(input: D, field: &str) -> Result<Option<u32>, D::Error> {
    match toml::Value::deserialize(input)? {
        toml::Value::String(s) if s == "forever" => Ok(None),
        toml::Value::Integer(n) if u32::try_from(n).is_ok() => Ok(Some(n as u32)),
        _ => Err(serde::de::Error::custom(format!("{field} must be a nonnegative integer or \"forever\""))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDestination {
    #[serde(default)]
    allow_repos: Vec<String>,
    limits: Option<Limits>,
    kubernetes: Option<RawKubernetes>,
    modal: Option<RawUserModal>,
    ssh: Option<RawNamedSsh>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKubernetes {
    registry: String,
    kubeconfig: Option<String>,
    context: Option<String>,
    namespace: Option<String>,
    cache_host_path: Option<String>,
    #[serde(default)]
    placement: PlacementSettings,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNamedSsh {
    os: Os,
    arch: String,
    host: String,
    dir: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    wrapper: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawUserModal {
    app: Option<String>,
    environment: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepo {
    image: Option<String>,
    #[serde(default)]
    arch: Vec<String>,
    #[serde(default)]
    cache_paths: Vec<String>,
    modal: Option<RawRepoModal>,
    placement: Option<PlacementSettings>,
    resources: Option<RawResources>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRepoModal {
    image: String,
}

/// A node toleration. Without a `value` it matches any value of the key; without an `effect`, any effect.
#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Toleration {
    pub key: String,
    pub value: Option<String>,
    pub effect: Option<String>,
}

/// The `[placement]` table, in `config.toml` or `offload.toml`; a key left out falls through to the other file, then to
/// the default. Kubernetes only.
#[derive(Deserialize, Debug, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct PlacementSettings {
    pub node_selector: Option<BTreeMap<String, String>>,
    pub tolerations: Option<Vec<Toleration>>,
    pub priority_class: Option<String>,
    pub avoid_node_labels: Option<Vec<String>>,
}

/// Where a Kubernetes job may and should land.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    /// Node labels a node must carry.
    pub node_selector: BTreeMap<String, String>,
    pub tolerations: Vec<Toleration>,
    pub priority_class: Option<String>,
    /// Nodes carrying any of these labels are used only when no other node fits.
    pub avoid_node_labels: Vec<String>,
}

impl Placement {
    fn resolve(user: &PlacementSettings, repo: PlacementSettings) -> Placement {
        let default_selector = BTreeMap::from([("offload/build".to_string(), "true".to_string())]);
        let default_toleration = Toleration {
            key: "offload/build".into(),
            value: Some("dedicated".into()),
            effect: Some("NoSchedule".into()),
        };
        let priority_class =
            repo.priority_class.or_else(|| user.priority_class.clone()).unwrap_or_else(|| "offload-build".into());
        Placement {
            node_selector: repo.node_selector.or_else(|| user.node_selector.clone()).unwrap_or(default_selector),
            tolerations: repo.tolerations.or_else(|| user.tolerations.clone()).unwrap_or(vec![default_toleration]),
            // An empty priority class means none.
            priority_class: Some(priority_class).filter(|p| !p.is_empty()),
            avoid_node_labels: repo.avoid_node_labels.or_else(|| user.avoid_node_labels.clone()).unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub max_concurrent: u32,
    max_cpu: f64,
    max_memory_mib: u64,
    max_ephemeral_storage_mib: Option<u64>,
    max_cargo_jobs: u32,
    max_timeout_secs: u32,
}

impl Limits {
    fn validate(&self, backend: &BackendConfig) -> Result<()> {
        if self.max_concurrent == 0
            || !(self.max_cpu.is_finite() && self.max_cpu > 0.0)
            || self.max_memory_mib == 0
            || self.max_ephemeral_storage_mib == Some(0)
            || self.max_cargo_jobs == 0
            || self.max_timeout_secs == 0
        {
            bail!("limits must be finite and positive");
        }
        if matches!(backend, BackendConfig::Kubernetes { .. }) != self.max_ephemeral_storage_mib.is_some() {
            bail!("limits.max_ephemeral_storage_mib is required for Kubernetes and unsupported elsewhere");
        }
        Ok(())
    }

    fn check(&self, r: &Resources, backend: &BackendConfig) -> Result<()> {
        fn cap<T: PartialOrd + std::fmt::Display>(field: &str, request: T, max: T) -> Result<()> {
            if request > max {
                bail!("request exceeds limits.{field}: {request} > {max}");
            }
            Ok(())
        }
        let cpu = match backend {
            BackendConfig::Modal { .. } => r.cpu.max(f64::from(r.cargo_jobs)),
            _ => r.cpu,
        };
        cap("max_cpu", cpu, self.max_cpu)?;
        cap("max_memory_mib", r.memory_mib, self.max_memory_mib)?;
        cap("max_cargo_jobs", r.cargo_jobs, self.max_cargo_jobs)?;
        cap("max_timeout_secs", r.timeout, u64::from(self.max_timeout_secs))?;
        if let Some(max) = self.max_ephemeral_storage_mib {
            cap("max_ephemeral_storage_mib", quantity_mib("resources.ephemeral_storage", &r.ephemeral_storage)?, max)?;
        }
        Ok(())
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawResources {
    cpu: Option<f64>,
    memory: Option<String>,
    ephemeral_storage: Option<String>,
    cargo_jobs: Option<u32>,
    timeout: Option<u64>,
}

/// What a job gets, from the repository's `[resources]` table.
#[derive(Debug, Clone, PartialEq)]
pub struct Resources {
    /// CPUs requested. Kubernetes sets no CPU limit; Modal sets its limit to `max(cpu, cargo_jobs)`.
    pub cpu: f64,
    /// Memory request and limit, as Kubernetes writes it (`6Gi`).
    pub memory: String,
    pub memory_mib: u64,
    /// Kubernetes only.
    pub ephemeral_storage: String,
    /// Parallel rustc processes (`CARGO_BUILD_JOBS`).
    pub cargo_jobs: u32,
    /// Seconds a job may live.
    pub timeout: u64,
}

/// Mebibytes in a quantity written as a whole number of `Mi` or `Gi`.
fn quantity_mib(what: &str, q: &str) -> Result<u64> {
    let (digits, unit) = match (q.strip_suffix("Gi"), q.strip_suffix("Mi")) {
        (Some(n), _) => (n, 1024),
        (_, Some(n)) => (n, 1),
        _ => bail!("offload.toml: {what} {q} must be a whole number of Mi or Gi (6Gi)"),
    };
    match digits.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)) {
        Some(n) if n > 0 => Ok(n),
        _ => bail!("offload.toml: {what} {q} must be a whole number of Mi or Gi (6Gi)"),
    }
}

impl Resources {
    fn resolve(raw: RawResources) -> Result<Resources> {
        let memory = raw.memory.unwrap_or_else(|| "6Gi".into());
        let ephemeral_storage = raw.ephemeral_storage.unwrap_or_else(|| "10Gi".into());
        let memory_mib = quantity_mib("resources.memory", &memory)?;
        quantity_mib("resources.ephemeral_storage", &ephemeral_storage)?;
        let cpu = raw.cpu.unwrap_or(1.0);
        if !(cpu.is_finite() && cpu > 0.0) {
            bail!("offload.toml: resources.cpu must be above 0");
        }
        let cargo_jobs = raw.cargo_jobs.unwrap_or(4);
        if cargo_jobs == 0 {
            bail!("offload.toml: resources.cargo_jobs must be at least 1");
        }
        let timeout = raw.timeout.unwrap_or(3600);
        if timeout == 0 {
            bail!("offload.toml: resources.timeout must be at least 1 second");
        }
        Ok(Resources { cpu, memory, memory_mib, ephemeral_storage, cargo_jobs, timeout })
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

pub fn config_dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x).join("offload"),
        None => home().join(".config/offload"),
    }
}

pub fn cache_dir() -> PathBuf {
    match std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x).join("offload"),
        None => home().join(".cache/offload"),
    }
}

fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(path),
    }
}

fn parse_host_path(path: Option<String>, field: &str) -> Result<Option<PathBuf>> {
    let Some(path) = path.filter(|p| !p.is_empty()) else { return Ok(None) };
    let p = PathBuf::from(&path);
    if !p.is_absolute() || p.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        bail!("{field} {path:?} must be an absolute path without ..");
    }
    Ok(Some(p))
}

impl BackendConfig {
    fn kubernetes(
        registry: String,
        kubeconfig: Option<String>,
        context: Option<String>,
        namespace: Option<String>,
        cache_host_path: Option<PathBuf>,
    ) -> Self {
        Self::Kubernetes {
            registry,
            kubeconfig: kubeconfig.map(|k| expand(&k)).unwrap_or_else(|| config_dir().join("kubeconfig")),
            context: context.filter(|c| !c.is_empty()),
            namespace: namespace.filter(|n| !n.is_empty()).unwrap_or_else(|| "offload".into()),
            cache_host_path,
        }
    }

    fn modal(raw: RawUserModal) -> Self {
        Self::Modal {
            app: raw.app.filter(|a| !a.is_empty()).unwrap_or_else(|| "offload".into()),
            environment: raw.environment.filter(|e| !e.is_empty()),
        }
    }
}

impl User {
    pub fn select(&self, name: Option<&str>, os: Option<Os>, warm: bool) -> Result<&Destination> {
        let selected = match self {
            Self::Fleet { destinations, .. } => {
                let Some(name) = name else { bail!("fleet configuration requires --destination") };
                destinations.get(name).with_context(|| format!("unknown destination {name:?}"))?
            }
            Self::Legacy { linux, macos } => {
                if name.is_some() {
                    bail!("--destination requires [destinations] in the user config");
                }
                match os.unwrap_or_default() {
                    Os::Linux => linux,
                    Os::Macos => macos.as_ref().context("~/.config/offload/config.toml has no [ssh.macos]")?,
                }
            }
        };
        if os.is_some_and(|want| want != selected.os()) {
            bail!("--os does not match destination {:?}", selected.name);
        }
        if warm && !matches!(selected.backend, BackendConfig::Modal { .. }) {
            bail!("warm needs the modal backend");
        }
        Ok(selected)
    }

    pub(crate) fn retention_days() -> Result<Option<u32>> {
        Ok(Self::read_raw()?.map_or_else(default_retention, |raw| raw.retention_days))
    }

    pub(crate) fn artifact_retention_hours() -> Result<Option<u32>> {
        Ok(Self::read_raw()?.map_or_else(default_artifact_retention, |raw| raw.artifact_retention_hours))
    }

    pub fn configured_destinations() -> Result<Vec<String>> {
        let Some(raw) = Self::read_raw()? else { return Ok(Vec::new()) };
        Ok(match Self::from_raw(raw)? {
            Self::Legacy { linux, macos } => std::iter::once(linux.name).chain(macos.map(|d| d.name)).collect(),
            Self::Fleet { destinations, .. } => destinations.into_keys().collect(),
        })
    }

    fn read_raw() -> Result<Option<RawUser>> {
        let path = config_dir().join("config.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let raw: RawUser = toml::from_str(&text).with_context(|| format!("{}", path.display()))?;
                if raw.destinations.is_some() && !path.is_absolute() {
                    bail!("fleet configuration must come from an absolute user config path");
                }
                Ok(Some(raw))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("{}", path.display())),
        }
    }

    pub fn load() -> Result<User> {
        Self::from_raw(Self::read_raw()?.unwrap_or_default())
    }

    pub(crate) fn load_if_present() -> Result<Option<Self>> {
        Self::read_raw()?.map(Self::from_raw).transpose()
    }

    fn from_raw(raw: RawUser) -> Result<User> {
        if let Some(destinations) = raw.destinations {
            if raw.backend.is_some()
                || raw.registry.is_some()
                || raw.kubeconfig.is_some()
                || raw.context.is_some()
                || raw.namespace.is_some()
                || raw.cache_host_path.is_some()
                || raw.modal.is_some()
                || raw.ssh.is_some()
                || raw.placement.is_some()
            {
                bail!("[destinations] cannot be combined with legacy backend settings");
            }
            let destinations = destinations
                .into_iter()
                .map(|(name, raw)| {
                    let destination =
                        Destination::from_raw(&name, raw).with_context(|| format!("destinations.{name}"))?;
                    Ok((name, destination))
                })
                .collect::<Result<_>>()?;
            let policy = raw.policy.map(|value| crate::policy::Policy::parse(value, &destinations));
            return Ok(Self::Fleet { destinations, policy });
        }
        let (name, backend) = match raw.backend.as_deref().filter(|b| !b.is_empty()) {
            None | Some("kubernetes") => {
                let Some(registry) = raw.registry.filter(|r| !r.is_empty()) else {
                    bail!("~/.config/offload/config.toml has no registry");
                };
                let cache_host_path = parse_host_path(raw.cache_host_path, "cache_host_path")?;
                (
                    "kubernetes",
                    BackendConfig::kubernetes(registry, raw.kubeconfig, raw.context, raw.namespace, cache_host_path),
                )
            }
            Some("modal") => ("modal", BackendConfig::modal(raw.modal.unwrap_or_default())),
            Some(other) => bail!("~/.config/offload/config.toml: unknown backend {other} (kubernetes or modal)"),
        };
        let linux = Box::new(Destination {
            name: name.into(),
            backend,
            placement: raw.placement.unwrap_or_default(),
            allow_repos: None,
            limits: None,
        });
        let macos = raw
            .ssh
            .and_then(|s| s.macos)
            .map(|raw| {
                let config = SshConfig::resolve(raw, "~/.config/offload/config.toml: ssh.macos")?;
                Ok::<_, anyhow::Error>(Box::new(Destination {
                    name: "ssh.macos".into(),
                    backend: BackendConfig::Ssh { config, os: Os::Macos, arch: None },
                    placement: PlacementSettings::default(),
                    allow_repos: None,
                    limits: None,
                }))
            })
            .transpose()?;
        Ok(Self::Legacy { linux, macos })
    }
}

impl Destination {
    fn from_raw(name: &str, raw: RawDestination) -> Result<Self> {
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            bail!("destination names use only ASCII letters, digits, hyphens and underscores");
        }
        let (backend, placement) = match (raw.kubernetes, raw.modal, raw.ssh) {
            (Some(k), None, None) => {
                if k.registry.is_empty() {
                    bail!("kubernetes.registry is required");
                }
                let cache_host_path = parse_host_path(k.cache_host_path, "kubernetes.cache_host_path")?;
                let backend =
                    BackendConfig::kubernetes(k.registry, k.kubeconfig, k.context, k.namespace, cache_host_path);
                if matches!(&backend, BackendConfig::Kubernetes { kubeconfig, .. } if !kubeconfig.is_absolute()) {
                    bail!("kubernetes.kubeconfig must be an absolute path");
                }
                (backend, k.placement)
            }
            (None, Some(m), None) => (BackendConfig::modal(m), PlacementSettings::default()),
            (None, None, Some(s)) => {
                let arch = normalize_arch(&s.arch)
                    .with_context(|| format!("unknown ssh.arch {:?} (amd64 or arm64)", s.arch))?;
                let config = SshConfig::resolve(
                    RawSshHost { host: Some(s.host), dir: s.dir, env: s.env, wrapper: s.wrapper },
                    "ssh",
                )?;
                (BackendConfig::Ssh { config, os: s.os, arch: Some(arch) }, PlacementSettings::default())
            }
            _ => bail!("configure exactly one of kubernetes, modal or ssh"),
        };
        let allow_repos: Vec<_> = raw.allow_repos.iter().map(|p| expand(p)).collect();
        if allow_repos.iter().any(|p| !p.is_absolute()) {
            bail!("allow_repos entries must be absolute Git common directory paths");
        }
        if let Some(limits) = raw.limits {
            limits.validate(&backend)?;
        }
        Ok(Self { name: name.into(), backend, placement, allow_repos: Some(allow_repos), limits: raw.limits })
    }

    pub fn is_named(&self) -> bool {
        self.allow_repos.is_some()
    }

    pub fn os(&self) -> Os {
        match self.backend {
            BackendConfig::Ssh { os, .. } => os,
            _ => Os::Linux,
        }
    }

    pub fn authorize(&self, common: Option<&Path>) -> Result<()> {
        if let Some(allowed) = &self.allow_repos {
            let common = common.context("missing Git common directory")?;
            if !allowed.iter().any(|p| p.canonicalize().is_ok_and(|p| p == common)) {
                bail!("Git common directory {} is not allowed for destination {:?}", common.display(), self.name);
            }
        }
        Ok(())
    }

    pub fn check_limits(&self, resources: &Resources) -> Result<()> {
        if let Some(limits) = self.limits {
            limits.check(resources, &self.backend).with_context(|| format!("destination {:?}", self.name))?;
        }
        Ok(())
    }

    pub fn constrain(&self, repo: &mut Repo) -> Result<()> {
        if !self.is_named() {
            return Ok(());
        }
        let fixed_arch = match &self.backend {
            BackendConfig::Kubernetes { .. } => {
                let labels = &mut repo.placement.node_selector;
                let os = labels.entry("kubernetes.io/os".into()).or_insert_with(|| "linux".into());
                if os != "linux" {
                    bail!("destination {:?} requires Linux nodes", self.name);
                }
                match labels.get("kubernetes.io/arch") {
                    Some(value) => match value.as_str() {
                        "amd64" => Some("amd64"),
                        "arm64" => Some("arm64"),
                        _ => bail!("destination {:?} has an unsupported kubernetes.io/arch label", self.name),
                    },
                    None => None,
                }
            }
            BackendConfig::Modal { .. } => Some("amd64"),
            BackendConfig::Ssh { arch, .. } => *arch,
        };
        if let Some(arch) = fixed_arch {
            if !repo.arch.iter().any(|a| a == arch) {
                bail!("destination {:?} requires {arch}, but the job allows {}", self.name, repo.arch.join(", "));
            }
            repo.arch = vec![arch.into()];
        }
        Ok(())
    }
}

/// What a repository says about itself in `offload.toml`, with its checkout path in a job.
#[derive(Debug, Clone)]
pub struct Repo {
    pub root: PathBuf,
    pub name: String,
    pub image: String,
    pub workdir: String,
    /// Architectures the image is built for; a job only lands on nodes of these.
    pub arch: Vec<String>,
    /// Relative paths preserved across runs in the same worktree when the backend supports incremental caching.
    pub cache_paths: Vec<String>,
    pub placement: Placement,
    pub resources: Resources,
}

/// Deterministic, filesystem-safe key isolating incremental caches per `(repo, worktree)`.
pub fn worktree_cache_key(repo: &str, root: &Path) -> String {
    let prefix: String =
        repo.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(32).collect();
    let prefix = prefix.trim_matches('-');
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in canonical.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    if prefix.is_empty() { format!("{hash:016x}") } else { format!("{prefix}-{hash:016x}") }
}

fn parse_cache_paths(raw: Vec<String>) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(raw.len());
    for path in raw {
        let clean = crate::artifacts::relative(Path::new(&path))
            .with_context(|| format!("offload.toml: cache_paths {path:?}"))?;
        let s = clean.into_os_string().into_string().expect("normalized UTF-8 path");
        if s.starts_with(':') || s.chars().any(|c| matches!(c, '*' | '?' | '[' | ']' | '\\' | '!')) {
            bail!("offload.toml: cache_paths {path:?} must be a literal path without pattern characters");
        }
        if !out.contains(&s) {
            out.push(s);
        }
    }
    Ok(out)
}

/// The architectures an image supports: `amd64` when `offload.toml` names none.
fn parse_arch(raw: Vec<String>) -> Result<Vec<String>> {
    if let Some(bad) = raw.iter().find(|a| !matches!(a.as_str(), "amd64" | "arm64")) {
        bail!("offload.toml: unknown arch {bad} (amd64 or arm64)");
    }
    Ok(if raw.is_empty() { vec!["amd64".into()] } else { raw })
}

/// `amd64` or `arm64` for either spelling (`x86_64`, `aarch64`) a `uname -m` or a Rust target may give.
pub fn normalize_arch(arch: &str) -> Option<&'static str> {
    match arch {
        "amd64" | "x86_64" => Some("amd64"),
        "arm64" | "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// An image name gets the registry in front unless it already names a host (a `.` before the first `/`).
pub fn qualify_image(registry: &str, image: &str) -> String {
    match image.split_once('/') {
        Some((host, _)) if host.contains('.') => image.to_string(),
        _ => format!("{}/{image}", registry.trim_end_matches('/')),
    }
}

/// The last path segment of an origin URL without `.git`.
pub fn repo_name(origin: &str) -> Option<String> {
    let origin = if origin.contains("://") { origin.split(['?', '#']).next()? } else { origin };
    let trimmed = origin.trim().trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    (!name.is_empty()).then(|| name.to_string())
}

impl Repo {
    /// Narrows the architectures a job may land on to `arch`, which `offload.toml` must list.
    pub fn select_arch(&mut self, arch: &str) -> Result<()> {
        let want = normalize_arch(arch).ok_or_else(|| anyhow::anyhow!("unknown arch {arch} (amd64 or arm64)"))?;
        if !self.arch.iter().any(|a| a == want) {
            bail!("offload.toml does not build for {want} (it lists {})", self.arch.join(", "));
        }
        self.arch = vec![want.to_string()];
        Ok(())
    }

    pub fn parse(root: &Path, origin: Option<&str>, destination: &Destination) -> Result<Repo> {
        RepoRequest::read(root, origin)?.resolve(destination)
    }
}

pub(crate) struct RepoRequest {
    root: PathBuf,
    name: String,
    raw: RawRepo,
    arch: Vec<String>,
    cache_paths: Vec<String>,
    resources: Resources,
}

impl RepoRequest {
    pub(crate) fn read(root: &Path, origin: Option<&str>) -> Result<Self> {
        let text = match std::fs::read_to_string(root.join("offload.toml")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("no offload.toml in {}", root.display()),
            Err(e) => bail!("{}: {e}", root.join("offload.toml").display()),
        };
        let mut raw: RawRepo = toml::from_str(&text).map_err(|e| anyhow::anyhow!("offload.toml: {e}"))?;
        let Some(name) = origin.and_then(repo_name) else {
            bail!("the repository has no origin remote, which names the checkout path");
        };
        let arch = parse_arch(std::mem::take(&mut raw.arch))?;
        let cache_paths = parse_cache_paths(std::mem::take(&mut raw.cache_paths))?;
        let resources = Resources::resolve(raw.resources.take().unwrap_or_default())?;
        Ok(Self { root: root.to_path_buf(), name, raw, arch, cache_paths, resources })
    }

    fn resolve(&self, destination: &Destination) -> Result<Repo> {
        let raw = &self.raw;
        let name = &self.name;
        let repo_placement = if destination.is_named() {
            PlacementSettings::default()
        } else {
            raw.placement.clone().unwrap_or_default()
        };
        let placement = Placement::resolve(&destination.placement, repo_placement);
        let image = match &destination.backend {
            BackendConfig::Ssh { .. } => String::new(),
            BackendConfig::Kubernetes { registry, .. } => {
                let image = raw.image.as_deref().context("offload.toml has no image")?;
                qualify_image(registry, image)
            }
            BackendConfig::Modal { .. } => {
                raw.modal.as_ref().context("offload.toml has no [modal] image")?.image.clone()
            }
        };
        let workdir = format!("/home/runner/_work/{name}/{name}");
        Ok(Repo {
            root: self.root.clone(),
            workdir,
            image,
            arch: self.arch.clone(),
            cache_paths: self.cache_paths.clone(),
            placement,
            resources: self.resources.clone(),
            name: name.clone(),
        })
    }

    pub(crate) fn prepare(&self, destination: &Destination, arch: Option<&str>) -> Result<Repo, Rejected> {
        let mut repo = self.resolve(destination).map_err(Rejected::Backend)?;
        if let Some(arch) = arch {
            repo.select_arch(arch).map_err(Rejected::Platform)?;
        }
        destination.constrain(&mut repo).map_err(Rejected::Platform)?;
        destination.check_limits(&repo.resources).map_err(Rejected::Limits)?;
        Ok(repo)
    }
}

pub(crate) enum Rejected {
    Backend(anyhow::Error),
    Platform(anyhow::Error),
    Limits(anyhow::Error),
}

impl From<Rejected> for anyhow::Error {
    fn from(rejected: Rejected) -> Self {
        match rejected {
            Rejected::Backend(e) | Rejected::Platform(e) | Rejected::Limits(e) => e,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_are_qualified_unless_they_name_a_host() {
        assert_eq!(qualify_image("reg.x", "base/widget:main"), "reg.x/base/widget:main");
        assert_eq!(qualify_image("reg.x/", "widget:main"), "reg.x/widget:main");
        assert_eq!(qualify_image("reg.x", "other.io/base/widget:main"), "other.io/base/widget:main");
    }

    #[test]
    fn repo_names_come_from_the_origin_url() {
        assert_eq!(repo_name("git@github.com:acme/widget.git").as_deref(), Some("widget"));
        assert_eq!(repo_name("https://github.com/acme/widget").as_deref(), Some("widget"));
        assert_eq!(repo_name("https://github.com/acme/widget.git/\n").as_deref(), Some("widget"));
        assert_eq!(repo_name("https://github.com/acme/widget.git?key=private#fragment").as_deref(), Some("widget"));
        assert_eq!(repo_name(""), None);
    }

    #[test]
    fn arch_defaults_to_amd64_and_rejects_unknown_values() {
        assert_eq!(parse_arch(vec![]).unwrap(), ["amd64"]);
        assert_eq!(parse_arch(vec!["amd64".into(), "arm64".into()]).unwrap(), ["amd64", "arm64"]);
        let err = parse_arch(vec!["amd64".into(), "riscv".into()]).unwrap_err();
        assert_eq!(err.to_string(), "offload.toml: unknown arch riscv (amd64 or arm64)");
    }

    #[test]
    fn an_arch_can_be_picked_among_the_listed_ones() {
        let user = User::from_raw(RawUser { registry: Some("reg.x".into()), ..RawUser::default() }).unwrap();
        let root = std::env::temp_dir().join(format!("offload-cfg-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("offload.toml"), "image = \"b/w:main\"\narch = [\"amd64\", \"arm64\"]\n").unwrap();
        let mut repo = Repo::parse(&root, Some("https://h/o/w.git"), user.select(None, None, false).unwrap()).unwrap();
        repo.select_arch("aarch64").unwrap();
        assert_eq!(repo.arch, ["arm64"]);
        let err = repo.select_arch("x86_64").unwrap_err();
        assert_eq!(err.to_string(), "offload.toml does not build for amd64 (it lists arm64)");
        assert_eq!(repo.select_arch("riscv").unwrap_err().to_string(), "unknown arch riscv (amd64 or arm64)");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn repo_with(user: &str, repo: &str) -> Result<Repo> {
        let user = User::from_raw(toml::from_str(&format!("registry = \"reg.x\"\n{user}")).unwrap()).unwrap();
        let root = std::env::temp_dir().join(format!("offload-cfg-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("offload.toml"), format!("image = \"b/w:main\"\n{repo}")).unwrap();
        let parsed = Repo::parse(&root, Some("https://h/o/w.git"), user.select(None, None, false)?);
        let _ = std::fs::remove_dir_all(&root);
        parsed
    }

    #[test]
    fn placement_and_resources_default_to_the_build_pool() {
        let repo = repo_with("", "").unwrap();
        assert_eq!(repo.placement.node_selector, BTreeMap::from([("offload/build".to_string(), "true".to_string())]));
        assert_eq!(
            repo.placement.tolerations,
            [Toleration {
                key: "offload/build".into(),
                value: Some("dedicated".into()),
                effect: Some("NoSchedule".into())
            }]
        );
        assert_eq!(repo.placement.priority_class.as_deref(), Some("offload-build"));
        assert!(repo.placement.avoid_node_labels.is_empty());
        let r = repo.resources;
        assert_eq!((r.cpu, r.memory.as_str(), r.memory_mib, r.ephemeral_storage.as_str()), (1.0, "6Gi", 6144, "10Gi"));
        assert_eq!((r.cargo_jobs, r.timeout), (4, 3600));
    }

    #[test]
    fn a_repository_overrides_the_users_placement_key_by_key() {
        let user = "[placement]\navoid_node_labels = [\"example.com/slow-disk\"]\npriority_class = \"low\"\n";
        let repo = "[placement]\npriority_class = \"\"\nnode_selector = {}\n";
        let p = repo_with(user, repo).unwrap().placement;
        assert_eq!(p.avoid_node_labels, ["example.com/slow-disk"]);
        assert_eq!(p.priority_class, None);
        assert!(p.node_selector.is_empty());
        let p = repo_with(user, "").unwrap().placement;
        assert_eq!(p.priority_class.as_deref(), Some("low"));
    }

    #[test]
    fn resources_are_read_and_checked() {
        let r = repo_with("", "[resources]\ncpu = 2\nmemory = \"8192Mi\"\ncargo_jobs = 6\ntimeout = 600\n")
            .unwrap()
            .resources;
        assert_eq!((r.cpu, r.memory_mib, r.cargo_jobs, r.timeout), (2.0, 8192, 6, 600));
        let err = repo_with("", "[resources]\nmemory = \"6G\"\n").unwrap_err();
        assert_eq!(err.to_string(), "offload.toml: resources.memory 6G must be a whole number of Mi or Gi (6Gi)");
        let err = repo_with("", "[resources]\ncargo_jobs = 0\n").unwrap_err();
        assert_eq!(err.to_string(), "offload.toml: resources.cargo_jobs must be at least 1");
        assert!(repo_with("", "[resources]\ncpu = 0\n").is_err());
        assert!(repo_with("", "[resources]\ntimeout = 0\n").is_err());
        assert!(repo_with("", "[resources]\nbogus = 1\n").is_err());
    }

    #[test]
    fn a_registry_is_required() {
        let err = User::from_raw(RawUser::default()).unwrap_err();
        assert_eq!(err.to_string(), "~/.config/offload/config.toml has no registry");
    }

    #[test]
    fn the_modal_backend_defaults_its_app() {
        let raw = RawUser { backend: Some("modal".into()), ..RawUser::default() };
        let user = User::from_raw(raw).unwrap();
        match &user.select(None, None, false).unwrap().backend {
            BackendConfig::Modal { app, environment } => {
                assert_eq!(app, "offload");
                assert_eq!(*environment, None);
            }
            other => panic!("{other:?}"),
        }
    }

    fn ssh_macos(text: &str) -> Result<Option<SshConfig>> {
        let raw = toml::from_str(&format!("registry = \"reg.x\"\n{text}")).unwrap();
        let User::Legacy { macos, .. } = User::from_raw(raw)? else { unreachable!() };
        Ok(macos.map(|d| match d.backend {
            BackendConfig::Ssh { config, .. } => config,
            _ => unreachable!(),
        }))
    }

    #[test]
    fn the_ssh_macos_table_is_read_and_checked() {
        assert_eq!(ssh_macos("").unwrap(), None);
        let c = ssh_macos("[ssh.macos]\nhost = \"m\"\n").unwrap().unwrap();
        assert_eq!((c.host.as_str(), c.dir.as_str(), c.env.len()), ("m", "offload", 0));
        let c = ssh_macos("[ssh.macos]\nhost = \"m\"\ndir = \"a/b\"\nenv = { RUSTC_WRAPPER = \"sccache\" }\n")
            .unwrap()
            .unwrap();
        assert_eq!(c.dir, "a/b");
        assert_eq!(c.env["RUSTC_WRAPPER"], "sccache");
        assert_eq!(c.wrapper, Vec::<String>::new());
        let c = ssh_macos("[ssh.macos]\nhost = \"m\"\nwrapper = [\"q\", \"--\"]\n").unwrap().unwrap();
        assert_eq!(c.wrapper, ["q", "--"]);
        let err = |t: &str| ssh_macos(t).unwrap_err().to_string();
        let w = "~/.config/offload/config.toml: ssh.macos";
        assert_eq!(err("[ssh.macos]\nhost = \"\"\n"), format!("{w}.host is required"));
        assert_eq!(err("[ssh.macos]\n"), format!("{w}.host is required"));
        for dir in ["/abs", "a/../b", "..", ""] {
            let toml = format!("[ssh.macos]\nhost = \"m\"\ndir = \"{dir}\"\n");
            assert_eq!(err(&toml), format!("{w}.dir {dir} must be a relative path without .."));
        }
        let toml = "[ssh.macos]\nhost = \"m\"\nenv = { \"A B\" = \"x\" }\n";
        assert_eq!(err(toml), format!("{w}.env: A B is not a variable name"));
    }

    #[test]
    fn an_unknown_backend_is_rejected() {
        let raw = RawUser { backend: Some("x".into()), ..RawUser::default() };
        let err = User::from_raw(raw).unwrap_err();
        assert_eq!(err.to_string(), "~/.config/offload/config.toml: unknown backend x (kubernetes or modal)");
    }
}
