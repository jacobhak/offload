use crate::config::User;
use crate::state::{private_directory, state_dir};
use anyhow::{Context, Result, bail};
use rustix::fs::{AtFlags, Mode, OFlags, linkat, mkdirat, open, openat, renameat, unlinkat};
use rustix::io::Errno;
use serde::Serialize;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

const DIRECTORY: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

pub(crate) fn relative(path: &Path) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) if !name.eq_ignore_ascii_case(".git") => clean.push(name),
            Component::CurDir => {}
            _ => bail!("path must stay inside the worktree and outside .git: {}", path.display()),
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("not a file or directory inside the worktree: {}", path.display());
    }
    Ok(clean)
}

pub(crate) struct Fetched {
    path: String,
    source: PathBuf,
}

impl Fetched {
    pub(crate) fn unpack(archive: File, path: &str, stage: &Path) -> Result<Self> {
        fs::create_dir(stage)?;
        let requested = Path::new(path);
        for entry in tar::Archive::new(archive).entries()? {
            let mut entry = entry?;
            let member = relative(&entry.path()?)?;
            if !member.starts_with(requested) {
                bail!("unexpected archive entry {}", member.display());
            }
            let dest = stage.join(member);
            let kind = entry.header().entry_type();
            if kind.is_dir() {
                fs::create_dir_all(dest)?;
            } else if kind.is_file() {
                fs::create_dir_all(dest.parent().expect("archive entry has a parent"))?;
                let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dest)?;
                io::copy(&mut entry, &mut file)?;
                if entry.header().mode()? & 0o111 != 0 {
                    file.set_permissions(fs::Permissions::from_mode(0o700))?;
                }
            } else {
                bail!("not a regular file or directory: {}", dest.strip_prefix(stage)?.display());
            }
        }
        let source = stage.join(requested);
        if !source.exists() {
            bail!("archive did not contain {path}");
        }
        Ok(Self { path: path.into(), source })
    }

    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    pub(crate) fn install(&self, root: &Path) -> Result<()> {
        let mut dir = open(root, DIRECTORY, Mode::empty())?;
        let path = Path::new(&self.path);
        for component in path.parent().expect("relative path has a parent").components() {
            dir = child_directory(&dir, component.as_os_str(), true)
                .with_context(|| format!("unsafe or inaccessible directory in {}", self.path))?;
        }
        copy_node(&self.source, &dir, path.file_name().expect("validated path has a name"), true)
    }
}

fn child_directory(parent: &OwnedFd, name: &OsStr, replace: bool) -> Result<OwnedFd> {
    match mkdirat(parent, name, Mode::RUSR | Mode::WUSR | Mode::XUSR) {
        Ok(()) => {}
        Err(Errno::EXIST) if replace => {}
        Err(err) => return Err(err.into()),
    }
    Ok(openat(parent, name, DIRECTORY, Mode::empty())?)
}

fn copy_node(source: &Path, parent: &OwnedFd, name: &OsStr, replace: bool) -> Result<()> {
    let meta = fs::symlink_metadata(source)?;
    if meta.is_dir() {
        let dir = child_directory(parent, name, replace)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_node(&entry.path(), &dir, &entry.file_name(), replace)?;
        }
        return Ok(());
    }
    if !meta.is_file() {
        bail!("not a regular file or directory: {}", source.display());
    }
    let mut input = File::open(source)?;
    // Replace the directory entry, not the inode: local symlinks and hard links must not redirect writes.
    let temp = format!(".offload-{}", uuid::Uuid::new_v4().simple());
    let mode = Mode::from_bits_truncate((meta.permissions().mode() & 0o700) as _);
    let mut output = File::from(openat(
        parent,
        temp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        mode,
    )?);
    let result = (|| -> Result<()> {
        io::copy(&mut input, &mut output)?;
        if replace {
            renameat(parent, temp.as_str(), parent, name)?;
        } else {
            linkat(parent, temp.as_str(), parent, name, AtFlags::empty())?;
        }
        Ok(())
    })();
    if !replace || result.is_err() {
        let _ = unlinkat(parent, temp.as_str(), AtFlags::empty());
    }
    result
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

struct Store {
    dir: PathBuf,
    _lock: File,
    enabled: bool,
}

impl Store {
    fn open() -> Result<Self> {
        let hours = User::artifact_retention_hours()?;
        let state = state_dir()?;
        private_directory(&state)?;
        let dir = state.join("artifacts");
        private_directory(&dir)?;
        let lock = File::from(open(&dir, DIRECTORY, Mode::empty())?);
        lock.lock()?;
        let store = Self { dir, _lock: lock, enabled: hours != Some(0) };
        let max_age = hours.map(|n| Duration::from_secs(u64::from(n) * 3600));
        let now = SystemTime::now();
        for entry in fs::read_dir(&store.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !entry.file_type()?.is_dir() {
                continue;
            }
            // Every writer holds the lock from staging through publication, so leftover staging is abandoned.
            let abandoned = name.strip_prefix('.').is_some_and(valid_id);
            let expired = if valid_id(name)
                && let Some(max_age) = max_age
            {
                max_age.is_zero() || now.duration_since(entry.metadata()?.modified()?).is_ok_and(|age| age >= max_age)
            } else {
                false
            };
            if abandoned || expired {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(store)
    }

    fn paths(&self, id: &str) -> Result<Vec<String>> {
        if !valid_id(id) {
            bail!("invalid run ID: {id:?}");
        }
        let run = self.dir.join(id);
        if !run.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
            bail!("no retained artifacts for run {id}");
        }
        Ok(serde_json::from_reader(File::open(run.join("paths.json"))?)?)
    }
}

pub(crate) fn retain(run_id: &str, fetched: &[Fetched]) -> Result<bool> {
    if fetched.is_empty() {
        return Ok(false);
    }
    let store = Store::open()?;
    if !store.enabled {
        return Ok(false);
    }
    let pending = store.dir.join(format!(".{run_id}"));
    fs::create_dir(&pending)?;
    let result = (|| -> Result<()> {
        let dir = open(&pending, DIRECTORY, Mode::empty())?;
        for (i, item) in fetched.iter().enumerate() {
            let slot = i.to_string();
            copy_node(&item.source, &dir, slot.as_ref(), false)?;
        }
        let paths: Vec<&str> = fetched.iter().map(|item| item.path.as_str()).collect();
        serde_json::to_writer(File::create(pending.join("paths.json"))?, &paths)?;
        fs::rename(&pending, store.dir.join(run_id))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(pending);
    }
    result.map(|()| true)
}

pub fn list(run_id: Option<&str>) -> Result<()> {
    #[derive(Serialize)]
    struct RunArtifacts {
        run_id: String,
        paths: Vec<String>,
    }
    let store = Store::open()?;
    let mut runs = Vec::new();
    if let Some(id) = run_id {
        runs.push(RunArtifacts { run_id: id.into(), paths: store.paths(id)? });
    } else {
        for entry in fs::read_dir(&store.dir)? {
            let entry = entry?;
            if let Ok(id) = entry.file_name().into_string()
                && valid_id(&id)
                && entry.file_type()?.is_dir()
            {
                runs.push(RunArtifacts { paths: store.paths(&id)?, run_id: id });
            }
        }
        runs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    }
    println!("{}", serde_json::to_string_pretty(&runs)?);
    Ok(())
}

pub fn get(run_id: &str, path: &Path, output: Option<&Path>) -> Result<()> {
    let path = relative(path)?;
    let store = Store::open()?;
    let paths = store.paths(run_id)?;
    let source = paths
        .iter()
        .enumerate()
        .filter_map(|(i, root)| path.strip_prefix(root).ok().map(|suffix| (root.len(), i, suffix)))
        .max_by_key(|(len, _, _)| *len)
        .map(|(_, i, suffix)| {
            let slot = store.dir.join(run_id).join(i.to_string());
            if suffix.as_os_str().is_empty() { slot } else { slot.join(suffix) }
        })
        .filter(|source| source.exists())
        .with_context(|| format!("no retained path {} for run {run_id}", path.display()))?;
    let output = output.unwrap_or_else(|| Path::new(path.file_name().expect("validated path has a name")));
    let name = output.file_name().context("output must name a new file or directory")?;
    let parent = output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let dir = open(parent, DIRECTORY, Mode::empty())?;
    copy_node(&source, &dir, name, false).with_context(|| format!("cannot write {}", output.display()))
}
