use anyhow::{Result, bail};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The kind of machine a job runs on.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Os {
    #[default]
    Linux,
    Macos,
}

/// The user's settings: which backend runs jobs and how to reach it.
#[derive(Debug, Clone)]
pub struct User {
    pub backend: BackendConfig,
    /// Defaults for where Kubernetes jobs land; a repository's `[placement]` overrides them key by key.
    pub placement: PlacementSettings,
    /// The `[ssh.macos]` table: where `--os macos` jobs run.
    pub ssh_macos: Option<SshConfig>,
}

/// A Mac reached over ssh.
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
    fn resolve(raw: RawSshHost) -> Result<SshConfig> {
        const WHERE: &str = "~/.config/offload/config.toml: ssh.macos";
        let Some(host) = raw.host.filter(|h| !h.is_empty()) else { bail!("{WHERE}.host is required") };
        let dir = raw.dir.unwrap_or_else(|| "offload".into());
        let stays_inside =
            !dir.is_empty() && Path::new(&dir).components().all(|c| matches!(c, std::path::Component::Normal(_)));
        if !stays_inside {
            bail!("{WHERE}.dir {dir} must be a relative path without ..");
        }
        if let Some(bad) = raw.env.keys().find(|k| !is_env_name(k)) {
            bail!("{WHERE}.env: {bad} is not a variable name");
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
    Kubernetes { registry: String, kubeconfig: PathBuf, context: Option<String>, namespace: String },
    Modal { app: String, environment: Option<String> },
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawUser {
    backend: Option<String>,
    registry: Option<String>,
    kubeconfig: Option<String>,
    context: Option<String>,
    namespace: Option<String>,
    modal: Option<RawUserModal>,
    ssh: Option<RawSsh>,
    placement: Option<PlacementSettings>,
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
    /// CPUs requested. Kubernetes sets no CPU limit; on Modal the sandbox may burst to `cargo_jobs` CPUs.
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
    match digits.parse::<u64>() {
        Ok(n) if n > 0 => Ok(n * unit),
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

impl User {
    pub fn load() -> Result<User> {
        let path = config_dir().join("config.toml");
        let raw: RawUser = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => RawUser::default(),
            Err(e) => bail!("{}: {e}", path.display()),
        };
        Self::from_raw(raw)
    }

    fn from_raw(raw: RawUser) -> Result<User> {
        let backend = match raw.backend.as_deref().filter(|b| !b.is_empty()) {
            None | Some("kubernetes") => {
                let Some(registry) = raw.registry.filter(|r| !r.is_empty()) else {
                    bail!("~/.config/offload/config.toml has no registry");
                };
                BackendConfig::Kubernetes {
                    registry,
                    kubeconfig: raw.kubeconfig.map(|k| expand(&k)).unwrap_or_else(|| config_dir().join("kubeconfig")),
                    context: raw.context.filter(|c| !c.is_empty()),
                    namespace: raw.namespace.filter(|n| !n.is_empty()).unwrap_or_else(|| "offload".into()),
                }
            }
            Some("modal") => {
                let modal = raw.modal.unwrap_or_default();
                BackendConfig::Modal {
                    app: modal.app.filter(|a| !a.is_empty()).unwrap_or_else(|| "offload".into()),
                    environment: modal.environment.filter(|e| !e.is_empty()),
                }
            }
            Some(other) => bail!("~/.config/offload/config.toml: unknown backend {other} (kubernetes or modal)"),
        };
        let ssh_macos = raw.ssh.and_then(|s| s.macos).map(SshConfig::resolve).transpose()?;
        Ok(User { backend, placement: raw.placement.unwrap_or_default(), ssh_macos })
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
    pub placement: Placement,
    pub resources: Resources,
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

    /// `os` decides which settings name the image: a macOS job runs on the host as it is and has none.
    pub fn parse(root: &Path, origin: Option<&str>, user: &User, os: Os) -> Result<Repo> {
        let text = match std::fs::read_to_string(root.join("offload.toml")) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("no offload.toml in {}", root.display()),
            Err(e) => bail!("{}: {e}", root.join("offload.toml").display()),
        };
        let raw: RawRepo = toml::from_str(&text).map_err(|e| anyhow::anyhow!("offload.toml: {e}"))?;
        let Some(name) = origin.and_then(repo_name) else {
            bail!("the repository has no origin remote, which names the checkout path");
        };
        let arch = parse_arch(raw.arch)?;
        let placement = Placement::resolve(&user.placement, raw.placement.unwrap_or_default());
        let resources = Resources::resolve(raw.resources.unwrap_or_default())?;
        let image = match &user.backend {
            _ if os == Os::Macos => String::new(),
            BackendConfig::Kubernetes { registry, .. } => {
                let Some(image) = raw.image else { bail!("offload.toml has no image") };
                qualify_image(registry, &image)
            }
            BackendConfig::Modal { .. } => {
                let Some(modal) = raw.modal else { bail!("offload.toml has no [modal] image") };
                modal.image
            }
        };
        let workdir = format!("/home/runner/_work/{name}/{name}");
        Ok(Repo { root: root.to_path_buf(), workdir, image, arch, placement, resources, name })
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
        let mut repo = Repo::parse(&root, Some("https://h/o/w.git"), &user, Os::Linux).unwrap();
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
        let parsed = Repo::parse(&root, Some("https://h/o/w.git"), &user, Os::Linux);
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
        match User::from_raw(raw).unwrap().backend {
            BackendConfig::Modal { app, environment } => {
                assert_eq!(app, "offload");
                assert_eq!(environment, None);
            }
            other => panic!("{other:?}"),
        }
    }

    fn ssh_macos(text: &str) -> Result<Option<SshConfig>> {
        let raw = toml::from_str(&format!("registry = \"reg.x\"\n{text}")).unwrap();
        Ok(User::from_raw(raw)?.ssh_macos)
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
