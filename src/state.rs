use crate::config::User;
use crate::events::{ArtifactStatus, Event, Events};
use crate::policy::{RouteAction, Sample};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
// A writer can hold the database lock across a slow disk sync.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
const SCHEMA: &str = "
    CREATE TABLE runs (
        id TEXT PRIMARY KEY,
        kind TEXT NOT NULL,
        executable TEXT,
        repo TEXT,
        worktree TEXT,
        destination TEXT,
        started_at_ms INTEGER NOT NULL,
        finished_at_ms INTEGER,
        duration_ms INTEGER,
        outcome TEXT,
        exit_code INTEGER
    ) STRICT;
    CREATE INDEX runs_finished ON runs(finished_at_ms);
    CREATE TABLE phases (
        run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
        sequence INTEGER NOT NULL,
        phase TEXT NOT NULL,
        started_at_ms INTEGER NOT NULL,
        duration_ms INTEGER,
        PRIMARY KEY (run_id, sequence)
    ) STRICT;
    PRAGMA user_version = 1;
";
const RESERVATIONS: &str = "
    CREATE TABLE reservations (
        run_id TEXT PRIMARY KEY,
        destination TEXT NOT NULL,
        occupied INTEGER NOT NULL DEFAULT 0 CHECK (occupied IN (0, 1)),
        job TEXT CHECK (job IS NULL OR occupied = 1)
    ) STRICT;
    CREATE INDEX reservations_destination ON reservations(destination, occupied);
    PRAGMA user_version = 2;
";
const OBSERVATIONS: &str = "
    CREATE TABLE observations (
        sequence INTEGER PRIMARY KEY,
        run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
        observed_at_ms INTEGER NOT NULL,
        elapsed_wait_ms INTEGER NOT NULL,
        stage TEXT NOT NULL,
        result TEXT NOT NULL
    ) STRICT;
    CREATE INDEX observations_run ON observations(run_id, sequence);
    PRAGMA user_version = 3;
";
const CACHE_NODES: &str = "
    CREATE TABLE IF NOT EXISTS cache_nodes (
        destination TEXT NOT NULL,
        worktree TEXT NOT NULL,
        node TEXT NOT NULL,
        updated_at_ms INTEGER NOT NULL,
        PRIMARY KEY (destination, worktree)
    ) STRICT;
    PRAGMA user_version = 4;
";
const RUN_TRACES: &str = "
    ALTER TABLE runs ADD COLUMN first_output_ms INTEGER;
    CREATE TABLE attempts (
        run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
        sequence INTEGER NOT NULL,
        destination TEXT NOT NULL,
        backend TEXT NOT NULL,
        job TEXT NOT NULL,
        target TEXT,
        worker TEXT,
        warm_base TEXT,
        requested TEXT NOT NULL,
        observed TEXT,
        execution_ms INTEGER,
        checkout_ms INTEGER,
        cache_restore_ms INTEGER,
        PRIMARY KEY (run_id, sequence)
    ) STRICT;
    PRAGMA user_version = 5;
";

pub enum Kind {
    Run,
    Warm,
}

#[derive(Clone, Copy)]
pub enum Phase {
    Prepare,
    PolicyWait,
    Queued,
    KubernetesQueue,
    Snapshot,
    BaseLookup,
    Start,
    Upload,
    Checkout,
    CacheRestore,
    Toolchain,
    Command,
    Results,
    Publish,
    RetryCleanup,
    RouteCleanup,
    Cleanup,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Prepare => "prepare",
            Self::PolicyWait => "policy_wait",
            Self::Queued => "queued",
            Self::KubernetesQueue => "kubernetes_queue",
            Self::Snapshot => "snapshot",
            Self::BaseLookup => "base_lookup",
            Self::Start => "start",
            Self::Upload => "upload",
            Self::Checkout => "checkout",
            Self::CacheRestore => "cache_restore",
            Self::Toolchain => "toolchain",
            Self::Command => "command",
            Self::Results => "results",
            Self::Publish => "publish",
            Self::RetryCleanup => "retry_cleanup",
            Self::RouteCleanup => "route_cleanup",
            Self::Cleanup => "cleanup",
        }
    }
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Succeeded,
    CommandFailed,
    ConnectionLost,
    OutOfMemory,
    Cancelled,
    TimedOut,
    Error,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::CommandFailed => "command_failed",
            Self::ConnectionLost => "connection_lost",
            Self::OutOfMemory => "out_of_memory",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Completion {
    pub outcome: Outcome,
    pub code: i32,
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn now_ms() -> i64 {
    millis(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
}

pub(crate) fn state_dir() -> Result<PathBuf> {
    let xdg = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    let base = xdg.or_else(|| {
        std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute()).map(|p| p.join(".local/state"))
    });
    Ok(base.context("no absolute XDG_STATE_HOME or HOME")?.join("offload"))
}

pub(crate) fn private_directory(dir: &Path) -> Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        bail!("state directory must be private and not a symlink");
    }
    Ok(())
}

struct Store {
    dir: PathBuf,
    db: Connection,
    retention_days: Option<u32>,
}

impl Store {
    fn open() -> Result<Self> {
        let dir = state_dir()?;
        Self::open_at(&dir).with_context(|| format!("state in {}", dir.display()))
    }

    fn open_at(dir: &Path) -> Result<Self> {
        private_directory(dir)?;
        let path = dir.join("runs.sqlite3");
        match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() || meta.permissions().mode() & 0o077 != 0 {
            bail!("state database must be a private regular file");
        }
        let mut db =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA secure_delete = ON;")?;
        let version = |db: &Connection| db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0));
        if version(&db)? < 5 {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if version(&tx)? == 0 {
                tx.execute_batch(SCHEMA)?;
            }
            if version(&tx)? == 1 {
                tx.execute_batch(RESERVATIONS)?;
            }
            if version(&tx)? == 2 {
                tx.execute_batch(OBSERVATIONS)?;
            }
            if version(&tx)? == 3 {
                tx.execute_batch(CACHE_NODES)?;
            }
            if version(&tx)? == 4 {
                tx.execute_batch(RUN_TRACES)?;
            }
            tx.commit()?;
        }
        if version(&db)? != 5 {
            bail!("unsupported state schema version");
        }
        let store = Self { dir: dir.to_path_buf(), db, retention_days: User::retention_days()? };
        store.maintain()?;
        match store.retention_days {
            None => {}
            Some(0) => {
                store.db.execute("DELETE FROM runs WHERE finished_at_ms IS NOT NULL", [])?;
                store.db.execute("DELETE FROM cache_nodes", [])?;
            }
            Some(days) => {
                let cutoff = now_ms() - i64::from(days) * DAY_MS;
                store.db.execute("DELETE FROM runs WHERE finished_at_ms < ?1", [cutoff])?;
                store.db.execute("DELETE FROM cache_nodes WHERE updated_at_ms < ?1", [cutoff])?;
            }
        }
        Ok(store)
    }

    fn try_observation<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.db.busy_timeout(Duration::ZERO)?;
        let result = f(&self.db);
        self.db.busy_timeout(BUSY_TIMEOUT)?;
        result
    }

    fn lock_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.lock"))
    }

    fn maintain(&self) -> Result<()> {
        let now = now_ms();
        let active = {
            let mut query = self.db.prepare("SELECT id FROM runs WHERE finished_at_ms IS NULL")?;
            query.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for id in active {
            let path = self.lock_path(&id);
            let abandoned = match File::open(&path) {
                Ok(file) => match file.try_lock_shared() {
                    Ok(()) => true,
                    Err(TryLockError::WouldBlock) => false,
                    Err(TryLockError::Error(e)) => return Err(e.into()),
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => true,
                Err(e) => return Err(e.into()),
            };
            // A live writer commits its terminal outcome before removing or releasing this lock.
            if abandoned
                && self.db.execute(
                    "UPDATE runs SET outcome = 'interrupted', finished_at_ms = ?2 WHERE id = ?1 AND finished_at_ms IS NULL",
                    params![id, now],
                )? != 0
            {
                let _ = fs::remove_file(path);
            }
        }
        // A dead client without a recorded creation attempt cannot have a live job.
        self.db.execute(
            "DELETE FROM reservations WHERE job IS NULL AND NOT EXISTS (
                SELECT 1 FROM runs WHERE id = run_id AND finished_at_ms IS NULL
            )",
            [],
        )?;
        Ok(())
    }
}

struct Recording {
    store: Store,
    id: String,
    _lock: File,
    started: Instant,
    phase_started: Instant,
    sequence: i64,
}

impl Recording {
    fn begin(kind: Kind, executable: &str, id: String, started: Instant, now: i64) -> Result<Self> {
        let mut store = Store::open()?;
        let path = store.lock_path(&id);
        let lock = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        let kind = match kind {
            Kind::Run => "run",
            Kind::Warm => "warm",
        };
        let executable = Path::new(executable).file_name().and_then(|n| n.to_str());
        let begin = (|| -> Result<()> {
            lock.lock()?;
            let tx = store.db.transaction()?;
            tx.execute(
                "INSERT INTO runs (id, kind, executable, started_at_ms) VALUES (?1, ?2, ?3, ?4)",
                params![id, kind, executable, now],
            )?;
            tx.execute("INSERT INTO phases VALUES (?1, 0, ?2, ?3, NULL)", params![id, Phase::Prepare.name(), now])?;
            tx.commit()?;
            Ok(())
        })();
        if let Err(e) = begin {
            let _ = fs::remove_file(path);
            return Err(e);
        }
        Ok(Self { store, id, _lock: lock, started, phase_started: started, sequence: 0 })
    }

    fn phase(&mut self, phase: Phase) -> Result<()> {
        let start = Instant::now();
        let now = now_ms();
        let tx = self.store.db.transaction()?;
        tx.execute(
            "UPDATE phases SET duration_ms = ?3 WHERE run_id = ?1 AND sequence = ?2",
            params![self.id, self.sequence, millis(start - self.phase_started)],
        )?;
        tx.execute(
            "INSERT INTO phases VALUES (?1, ?2, ?3, ?4, NULL)",
            params![self.id, self.sequence + 1, phase.name(), now],
        )?;
        tx.commit()?;
        self.sequence += 1;
        self.phase_started = start;
        Ok(())
    }

    fn finish(mut self, completion: Completion) -> Result<()> {
        let end = Instant::now();
        let tx = self.store.db.transaction()?;
        tx.execute(
            "UPDATE phases SET duration_ms = ?3 WHERE run_id = ?1 AND sequence = ?2",
            params![self.id, self.sequence, millis(end - self.phase_started)],
        )?;
        tx.execute(
            "UPDATE runs SET finished_at_ms = ?2, duration_ms = ?3, outcome = ?4, exit_code = ?5 WHERE id = ?1",
            params![self.id, now_ms(), millis(end - self.started), completion.outcome.name(), completion.code],
        )?;
        if self.store.retention_days == Some(0) {
            tx.execute("DELETE FROM runs WHERE id = ?1", [&self.id])?;
        }
        tx.execute("DELETE FROM reservations WHERE run_id = ?1 AND job IS NULL", [&self.id])?;
        tx.commit()?;
        let _ = fs::remove_file(self.store.lock_path(&self.id));
        Ok(())
    }
}

pub(crate) struct SlotSnapshot {
    occupied: u32,
    ahead: u32,
}

impl SlotSnapshot {
    pub(crate) fn available(&self, max_concurrent: u32) -> bool {
        self.occupied < max_concurrent && self.ahead == 0
    }
}

/// Run metadata is best effort; admission and remote job markers require durable state.
pub struct Tracker {
    id: String,
    events: Option<Events>,
    recording: RefCell<Option<Recording>>,
    warned: Cell<bool>,
    attempt: Cell<i64>,
    has_output: Cell<bool>,
}

impl Tracker {
    pub fn start(kind: Kind, executable: &str, json: bool) -> Self {
        let started = Instant::now();
        let now = now_ms();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let events = json.then(Events::default);
        let mut track = Self {
            id,
            events,
            recording: RefCell::new(None),
            warned: Cell::new(false),
            attempt: Cell::new(0),
            has_output: Cell::new(false),
        };
        track.emit(Event::Started);
        track.emit(Event::Phase { phase: Phase::Prepare.name() });
        match Recording::begin(kind, executable, track.id.clone(), started, now) {
            Ok(recording) => *track.recording.get_mut() = Some(recording),
            Err(e) => track.warn(Err(e)),
        }
        track
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn json(&self) -> bool {
        self.events.is_some()
    }

    fn emit(&self, event: Event<'_>) {
        if let Some(events) = &self.events {
            events.emit(&self.id, event);
        }
    }

    pub(crate) fn output(&self, stream: Option<&'static str>, bytes: &[u8]) {
        if let Some(events) = &self.events {
            events.output(&self.id, stream, bytes);
        }
    }

    pub(crate) fn attempt(&self, destination: &str, backend: &str, job: &str, requested: &serde_json::Value) {
        self.update(|r| {
            let sequence = self.attempt.get() + 1;
            r.store.db.execute(
                "INSERT INTO attempts (run_id, sequence, destination, backend, job, requested)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![r.id, sequence, destination, backend, job, requested.to_string()],
            )?;
            self.attempt.set(sequence);
            Ok(())
        });
    }

    pub(crate) fn tracing_attempt(&self) -> bool {
        self.attempt.get() != 0
    }

    pub(crate) fn worker(&self, target: &str, worker: Option<&str>, warm_base: Option<&str>) {
        self.update(|r| {
            r.store.db.execute(
                "UPDATE attempts SET target = ?3, worker = ?4, warm_base = ?5 WHERE run_id = ?1 AND sequence = ?2",
                params![r.id, self.attempt.get(), target, worker, warm_base],
            )?;
            Ok(())
        });
    }

    pub(crate) fn first_output(&self) {
        let now = Instant::now();
        if !self.has_output.replace(true) {
            self.update(|r| {
                r.store.db.execute(
                    "UPDATE runs SET first_output_ms = ?2 WHERE id = ?1",
                    params![r.id, millis(now - r.started)],
                )?;
                Ok(())
            });
        }
    }

    pub(crate) fn checkout(&self, duration: Duration) {
        self.update(|r| {
            r.store.db.execute(
                "UPDATE attempts SET checkout_ms = ?3 WHERE run_id = ?1 AND sequence = ?2",
                params![r.id, self.attempt.get(), millis(duration)],
            )?;
            Ok(())
        });
    }

    pub(crate) fn cache_restore(&self, duration: Duration) {
        self.update(|r| {
            r.store.db.execute(
                "UPDATE attempts SET cache_restore_ms = ?3 WHERE run_id = ?1 AND sequence = ?2",
                params![r.id, self.attempt.get(), millis(duration)],
            )?;
            Ok(())
        });
    }

    pub(crate) fn execution(&self, duration: Duration, observed: Option<&CommandUsage>) {
        self.update(|r| {
            r.store.db.execute(
                "UPDATE attempts SET execution_ms = ?3, observed = ?4 WHERE run_id = ?1 AND sequence = ?2",
                params![r.id, self.attempt.get(), millis(duration), observed.map(serde_json::to_string).transpose()?],
            )?;
            Ok(())
        });
    }

    pub(crate) fn artifact(&self, path: &str, status: ArtifactStatus, error: Option<&anyhow::Error>) {
        if let Some(events) = &self.events {
            let error = error.map(|e| format!("{e:#}"));
            events.emit(&self.id, Event::Artifact { path, status, error: error.as_deref() });
        }
    }

    pub(crate) fn port(&self, local_port: u16, remote_port: u16) {
        self.emit(Event::Port { local_host: "127.0.0.1", local_port, remote_port });
    }

    fn warn(&self, result: Result<()>) {
        if let Err(e) = result
            && !self.warned.replace(true)
        {
            eprintln!("offload: cannot record run state: {e:#}");
        }
    }

    fn update(&self, update: impl FnOnce(&mut Recording) -> Result<()>) {
        if let Some(record) = self.recording.borrow_mut().as_mut() {
            self.warn(update(record));
        }
    }

    pub fn destination(&self, name: &str) {
        self.emit(Event::Destination { destination: name });
        self.update(|r| {
            r.store.db.execute("UPDATE runs SET destination = ?2 WHERE id = ?1", params![r.id, name])?;
            Ok(())
        });
    }

    pub fn repository(&self, root: &Path, origin: Option<&str>) {
        let name = origin.and_then(|origin| {
            let url = origin.split(['?', '#']).next()?;
            let path = match url.split_once("://") {
                Some((_, rest)) => rest.split_once('/')?.1,
                None => url,
            };
            crate::config::repo_name(path)
        });
        self.update(|r| {
            r.store.db.execute(
                "UPDATE runs SET repo = ?2, worktree = ?3 WHERE id = ?1",
                params![r.id, name, root.to_string_lossy()],
            )?;
            Ok(())
        });
    }

    pub fn phase(&self, phase: Phase) {
        self.emit(Event::Phase { phase: phase.name() });
        self.update(|r| r.phase(phase));
    }

    pub fn last_node(&self, destination: &str, worktree: &Path) -> Option<String> {
        let record = self.recording.borrow();
        let record = record.as_ref()?;
        let key = worktree.canonicalize().unwrap_or_else(|_| worktree.to_path_buf());
        record
            .store
            .db
            .query_row(
                "SELECT node FROM cache_nodes WHERE destination = ?1 AND worktree = ?2",
                params![destination, key.to_string_lossy()],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn record_node(&self, destination: &str, worktree: &Path, node: &str) {
        let key = worktree.canonicalize().unwrap_or_else(|_| worktree.to_path_buf());
        self.update(|r| {
            r.store.db.execute(
                "INSERT OR REPLACE INTO cache_nodes (destination, worktree, node, updated_at_ms) VALUES (?1, ?2, ?3, ?4)",
                params![destination, key.to_string_lossy(), node, now_ms()],
            )?;
            Ok(())
        });
    }

    fn require<T>(&self, f: impl FnOnce(&Recording) -> Result<T>) -> Result<T> {
        f(self.recording.borrow().as_ref().context("destination limits require a working local ledger")?)
            .context("cannot enforce destination limits")
    }

    pub async fn admit(&self, destination: &str, max_concurrent: u32, on_wait: impl FnOnce()) -> Result<()> {
        let mut on_wait = Some(on_wait);
        self.require(|r| {
            r.store.db.execute(
                "INSERT INTO reservations (run_id, destination) VALUES (?1, ?2)",
                params![r.id, destination],
            )?;
            Ok(())
        })?;
        loop {
            let acquired = self.require(|r| {
                // The count, ordering check and promotion are one write transaction across clients.
                let promoted = r.store.db.execute(
                    "UPDATE reservations AS candidate SET occupied = 1
                     WHERE run_id = ?1 AND occupied = 0
                       AND (SELECT COUNT(*) FROM reservations WHERE destination = ?2 AND occupied = 1) < ?3
                       AND NOT EXISTS (SELECT 1 FROM reservations
                           WHERE destination = ?2 AND occupied = 0 AND rowid < candidate.rowid)",
                    params![r.id, destination, max_concurrent],
                )?;
                Ok(promoted == 1)
            })?;
            if acquired {
                return Ok(());
            }
            if let Some(on_wait) = on_wait.take() {
                self.phase(Phase::Queued);
                eprintln!("offload: waiting for a local slot at destination {destination:?}");
                on_wait();
            }
            self.require(|r| r.store.maintain())?;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    pub(crate) fn policy_slots(&self) -> Result<BTreeMap<String, SlotSnapshot>> {
        let record = self.recording.borrow();
        let r = record.as_ref().context("no local ledger")?;
        // An existing job owns its slot; a queued job cannot jump ahead of older reservations.
        r.store.try_observation(|db| {
            let mut query = db.prepare(
                "WITH own AS (SELECT rowid, destination, occupied FROM reservations WHERE run_id = ?1)
                 SELECT a.destination, COUNT(*) FILTER (WHERE a.occupied = 1),
                        COUNT(*) FILTER (WHERE a.occupied = 0 AND
                             (own.rowid IS NULL OR (own.occupied = 0 AND a.rowid < own.rowid)))
                 FROM reservations a LEFT JOIN own ON a.destination = own.destination
                 WHERE a.run_id != ?1 GROUP BY a.destination",
            )?;
            let rows = query
                .query_map([&r.id], |r| Ok((r.get(0)?, SlotSnapshot { occupied: r.get(1)?, ahead: r.get(2)? })))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub(crate) fn is_recording(&self) -> bool {
        self.recording.borrow().is_some()
    }

    pub(crate) fn recommendation(&self, sample: &Sample, route: Option<(RouteAction, Option<&str>)>) -> bool {
        let record = self.recording.borrow();
        let Some(r) = record.as_ref() else { return false };
        r.store.try_observation(|db| record_observation(db, &r.id, sample, route)).is_ok()
    }

    pub(crate) fn route(&self, sample: &Sample, action: RouteAction, from: Option<&str>) -> Result<()> {
        let record = self.recording.borrow();
        let r = record.as_ref().context("automatic routing requires a working local ledger")?;
        record_observation(&r.store.db, &r.id, sample, Some((action, from)))
            .context("cannot record routing decision")?;
        if matches!(action, RouteAction::Selected | RouteAction::Switched)
            && let Some(destination) = &sample.result.destination
        {
            self.emit(Event::Destination { destination });
        }
        Ok(())
    }

    pub(crate) fn release(&self) -> Result<()> {
        self.require(|r| {
            if r.store.db.execute("DELETE FROM reservations WHERE run_id = ?1 AND job IS NULL", [&r.id])? != 1 {
                bail!("cannot release the current reservation");
            }
            Ok(())
        })
    }

    pub fn set_job(&self, job: &str) -> Result<()> {
        self.require(|r| {
            if r.store.db.execute(
                "UPDATE reservations SET job = ?2 WHERE run_id = ?1 AND occupied = 1 AND job IS NULL",
                params![r.id, job],
            )? != 1
            {
                bail!("no vacant reservation for {job}");
            }
            Ok(())
        })
    }

    pub fn clear_job(&self, job: &str) -> Result<()> {
        self.require(|r| {
            if r.store
                .db
                .execute("UPDATE reservations SET job = NULL WHERE run_id = ?1 AND job = ?2", params![r.id, job])?
                != 1
            {
                bail!("no reservation for {job}");
            }
            Ok(())
        })
    }

    pub fn finish(&self, result: &Result<Completion>) {
        let completion = result.as_ref().copied().unwrap_or(Completion { outcome: Outcome::Error, code: 1 });
        if let Some(r) = self.recording.borrow_mut().take() {
            self.warn(r.finish(completion));
        }
        if let Some(events) = &self.events {
            let error = result.as_ref().err().map(|e| format!("{e:#}"));
            events.emit(
                &self.id,
                Event::Finished {
                    outcome: completion.outcome.name(),
                    exit_code: completion.code,
                    error: error.as_deref(),
                },
            );
        }
    }
}

fn record_observation(
    db: &Connection,
    id: &str,
    sample: &Sample,
    route: Option<(RouteAction, Option<&str>)>,
) -> Result<()> {
    let stage = serde_json::to_value(sample.stage)?;
    let at = millis(sample.at.duration_since(UNIX_EPOCH).unwrap_or_default());
    let mut result = serde_json::to_value(&sample.result)?;
    let tx = db.unchecked_transaction()?;
    if let Some((action, from)) = route {
        result["action"] = serde_json::to_value(action)?;
        result["from_destination"] = serde_json::to_value(from)?;
        if matches!(action, RouteAction::Selected | RouteAction::Switched) {
            tx.execute("UPDATE runs SET destination = ?2 WHERE id = ?1", params![id, sample.result.destination])?;
        }
    }
    tx.execute(
        "INSERT INTO observations (run_id, observed_at_ms, elapsed_wait_ms, stage, result)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, at, millis(sample.elapsed), stage.as_str(), result.to_string()],
    )?;
    // Keep the initial decision and the latest 63 changes for each run.
    tx.execute(
        "DELETE FROM observations WHERE run_id = ?1
           AND sequence != (SELECT MIN(sequence) FROM observations WHERE run_id = ?1)
           AND sequence < (SELECT sequence FROM observations WHERE run_id = ?1 ORDER BY sequence DESC LIMIT 1 OFFSET 62)",
        [id],
    )?;
    tx.commit()?;
    Ok(())
}

#[derive(Serialize)]
struct Run {
    id: String,
    kind: String,
    executable: Option<String>,
    repo: Option<String>,
    worktree: Option<String>,
    destination: Option<String>,
    started_at_ms: i64,
    finished_at_ms: Option<i64>,
    duration_ms: Option<i64>,
    outcome: Option<String>,
    exit_code: Option<i32>,
    reservation: Option<&'static str>,
    phases: Vec<PhaseRow>,
    first_output_ms: Option<i64>,
    attempts: Vec<AttemptRow>,
}

#[derive(Serialize)]
struct AttemptRow {
    sequence: i64,
    destination: String,
    backend: String,
    job: String,
    target: Option<String>,
    worker: Option<String>,
    warm_base: Option<String>,
    requested: serde_json::Value,
    observed: Option<serde_json::Value>,
    execution_ms: Option<i64>,
    checkout_ms: Option<i64>,
    cache_restore_ms: Option<i64>,
}

#[derive(Serialize)]
pub(crate) struct CommandUsage {
    pub cpu_user_ms: u64,
    pub cpu_system_ms: u64,
    pub peak_rss_bytes: u64,
}

#[derive(Serialize)]
struct PhaseRow {
    phase: String,
    started_at_ms: i64,
    duration_ms: Option<i64>,
}

#[derive(Serialize)]
struct FleetRow {
    destination: Option<String>,
    active: i64,
    completed: i64,
    queued: i64,
    occupied: i64,
    unconfirmed: Vec<Unconfirmed>,
}

#[derive(Serialize)]
struct Unconfirmed {
    run_id: String,
    job: String,
}

pub fn recover_confirmed_stopped(run_id: &str) -> Result<()> {
    let store = Store::open()?;
    if store.db.execute(
        "DELETE FROM reservations WHERE run_id = ?1 AND job IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM runs WHERE id = ?1 AND finished_at_ms IS NULL
        )",
        [run_id],
    )? != 1
    {
        bail!("run {run_id:?} has no unconfirmed reservation from a stopped local client");
    }
    Ok(())
}

#[derive(Serialize)]
struct UsageRow {
    destination: Option<String>,
    kind: String,
    completed: i64,
    timed: i64,
    duration_ms: i64,
}

#[derive(Serialize)]
struct Explanation {
    id: String,
    kind: String,
    destination: Option<String>,
    finished_at_ms: Option<i64>,
    policy_mode: Option<&'static str>,
    observations: Vec<Observation>,
}

#[derive(Serialize)]
struct Observation {
    observed_at_ms: i64,
    elapsed_wait_ms: i64,
    stage: String,
    #[serde(flatten)]
    result: serde_json::Value,
}

pub enum Report {
    Ps,
    History,
    Fleet,
    Usage,
    Explain(String),
}

impl Report {
    pub fn print(self) -> Result<()> {
        let store = Store::open()?;
        let mut out = io::stdout().lock();
        match self {
            Self::Ps | Self::History => serde_json::to_writer_pretty(&mut out, &store.runs(matches!(self, Self::Ps))?)?,
            Self::Fleet => serde_json::to_writer_pretty(&mut out, &store.fleet()?)?,
            Self::Usage => serde_json::to_writer_pretty(&mut out, &store.usage()?)?,
            Self::Explain(id) => serde_json::to_writer_pretty(&mut out, &store.explain(&id)?)?,
        }
        writeln!(out)?;
        Ok(())
    }
}

impl Store {
    fn explain(&self, id: &str) -> Result<Explanation> {
        let (kind, destination, finished_at_ms) = self
            .db
            .query_row("SELECT kind, destination, finished_at_ms FROM runs WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?
            .with_context(|| format!("unknown run {id:?}"))?;
        let mut query = self.db.prepare(
            "SELECT observed_at_ms, elapsed_wait_ms, stage, result FROM observations WHERE run_id = ?1 ORDER BY sequence",
        )?;
        let mut rows = query.query([id])?;
        let mut observations = Vec::new();
        while let Some(row) = rows.next()? {
            observations.push(Observation {
                observed_at_ms: row.get(0)?,
                elapsed_wait_ms: row.get(1)?,
                stage: row.get(2)?,
                result: serde_json::from_str(row.get_ref(3)?.as_str()?)?,
            });
        }
        let policy_mode =
            observations.first().map(|o| if o.result.get("action").is_some() { "automatic" } else { "observe" });
        Ok(Explanation { id: id.into(), kind, destination, finished_at_ms, policy_mode, observations })
    }

    fn runs(&self, active: bool) -> Result<Vec<Run>> {
        let mut query = self.db.prepare(
            "SELECT run_id, sequence, a.destination, backend, job, target, worker, warm_base, requested,
                    observed, execution_ms, checkout_ms, cache_restore_ms
             FROM attempts a JOIN runs r ON r.id = a.run_id
             WHERE (r.finished_at_ms IS NULL) = ?1 ORDER BY run_id, sequence",
        )?;
        let mut rows = query.query([active])?;
        let mut attempts = BTreeMap::<String, Vec<AttemptRow>>::new();
        while let Some(row) = rows.next()? {
            attempts.entry(row.get(0)?).or_default().push(AttemptRow {
                sequence: row.get(1)?,
                destination: row.get(2)?,
                backend: row.get(3)?,
                job: row.get(4)?,
                target: row.get(5)?,
                worker: row.get(6)?,
                warm_base: row.get(7)?,
                requested: serde_json::from_str(row.get_ref(8)?.as_str()?)?,
                observed: row.get::<_, Option<String>>(9)?.map(|s| serde_json::from_str(&s)).transpose()?,
                execution_ms: row.get(10)?,
                checkout_ms: row.get(11)?,
                cache_restore_ms: row.get(12)?,
            });
        }
        let mut query = self.db.prepare(
            "SELECT r.id, kind, executable, repo, worktree, COALESCE(a.destination, r.destination), r.started_at_ms,
                    finished_at_ms, r.duration_ms, outcome, exit_code, phase, p.started_at_ms, p.duration_ms, a.occupied,
                    r.first_output_ms
             FROM runs r JOIN phases p ON p.run_id = r.id LEFT JOIN reservations a ON a.run_id = r.id
             WHERE (finished_at_ms IS NULL) = ?1
             ORDER BY r.started_at_ms DESC, r.id DESC, p.sequence",
        )?;
        let mut rows = query.query([active])?;
        let mut runs: Vec<Run> = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            if !runs.last().is_some_and(|r| r.id == id) {
                runs.push(Run {
                    attempts: attempts.remove(&id).unwrap_or_default(),
                    id,
                    kind: row.get(1)?,
                    executable: row.get(2)?,
                    repo: row.get(3)?,
                    worktree: row.get(4)?,
                    destination: row.get(5)?,
                    started_at_ms: row.get(6)?,
                    finished_at_ms: row.get(7)?,
                    duration_ms: row.get(8)?,
                    outcome: row.get(9)?,
                    exit_code: row.get(10)?,
                    reservation: row
                        .get::<_, Option<bool>>(14)?
                        .map(|occupied| if occupied { "occupied" } else { "queued" }),
                    phases: Vec::new(),
                    first_output_ms: row.get(15)?,
                });
            }
            runs.last_mut().unwrap().phases.push(PhaseRow {
                phase: row.get(11)?,
                started_at_ms: row.get(12)?,
                duration_ms: row.get(13)?,
            });
        }
        Ok(runs)
    }

    fn fleet(&self) -> Result<Vec<FleetRow>> {
        let mut fleet = std::collections::BTreeMap::new();
        let row = |destination| FleetRow {
            destination,
            active: 0,
            completed: 0,
            queued: 0,
            occupied: 0,
            unconfirmed: Vec::new(),
        };
        for name in User::configured_destinations()? {
            fleet.insert(Some(name.clone()), row(Some(name)));
        }
        let mut query = self.db.prepare(
            "SELECT destination, COUNT(*) - COUNT(finished_at_ms), COUNT(finished_at_ms) FROM runs GROUP BY destination",
        )?;
        let mut rows = query.query([])?;
        while let Some(r) = rows.next()? {
            let destination: Option<String> = r.get(0)?;
            let entry = fleet.entry(destination.clone()).or_insert_with(|| row(destination));
            entry.active = r.get(1)?;
            entry.completed = r.get(2)?;
        }
        let mut query = self.db.prepare(
            "SELECT a.destination, a.occupied, a.job, a.run_id, r.finished_at_ms IS NULL AND r.id IS NOT NULL
             FROM reservations a LEFT JOIN runs r ON r.id = a.run_id ORDER BY a.rowid",
        )?;
        let mut rows = query.query([])?;
        while let Some(r) = rows.next()? {
            let destination: Option<String> = r.get(0)?;
            let entry = fleet.entry(destination.clone()).or_insert_with(|| row(destination));
            if r.get::<_, bool>(1)? {
                entry.occupied += 1;
                if !r.get::<_, bool>(4)?
                    && let Some(job) = r.get(2)?
                {
                    entry.unconfirmed.push(Unconfirmed { run_id: r.get(3)?, job });
                }
            } else {
                entry.queued += 1;
            }
        }
        Ok(fleet.into_values().collect())
    }

    fn usage(&self) -> Result<Vec<UsageRow>> {
        let mut query = self.db.prepare(
            "SELECT destination, kind, COUNT(*), COUNT(duration_ms), COALESCE(SUM(duration_ms), 0)
             FROM runs WHERE finished_at_ms IS NOT NULL GROUP BY destination, kind ORDER BY destination, kind",
        )?;
        let rows = query.query_map([], |r| {
            Ok(UsageRow {
                destination: r.get(0)?,
                kind: r.get(1)?,
                completed: r.get(2)?,
                timed: r.get(3)?,
                duration_ms: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
