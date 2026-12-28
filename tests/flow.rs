//! The whole flow against tests/fake-kubectl, tests/fake-modal and tests/fake-ssh, and the snapshot and apply steps
//! against temporary repositories.

use offload::git;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

struct Env {
    dir: PathBuf,
}

impl Env {
    fn new() -> Env {
        let dir = std::env::temp_dir().join(format!("offload-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        std::fs::create_dir_all(dir.join("cfg/offload")).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        std::fs::create_dir_all(dir.join("tmp")).unwrap();
        let env = Env { dir };
        env.write_config("registry = \"reg.example\"\n");
        let repo = env.repo();
        env.git(&repo, &["init", "-q", "-b", "main"]);
        env.git(&repo, &["config", "user.name", "t"]);
        env.git(&repo, &["config", "user.email", "t@t"]);
        env.git(&repo, &["remote", "add", "origin", "https://example.com/acme/widget.git"]);
        env.write("offload.toml", "image = \"base/widget:main\"\n");
        env.write(".gitignore", "ignored.txt\n");
        env.write("a.txt", "one\n");
        env.write("b.txt", "two\n");
        env.git(&repo, &["add", "-A"]);
        env.git(&repo, &["commit", "-q", "-m", "init"]);
        env
    }

    fn repo(&self) -> PathBuf {
        self.dir.join("repo")
    }

    fn state(&self) -> PathBuf {
        self.dir.join("state")
    }

    fn write_config(&self, text: &str) {
        std::fs::write(self.dir.join("cfg/offload/config.toml"), text).unwrap();
    }

    fn allow(&self, name: &str) -> String {
        format!("[destinations.{name}]\nallow_repos = [{:?}]\n", self.repo().join(".git"))
    }

    fn limited_config(&self, backend: &str) -> String {
        let backend_settings = match backend {
            "kubernetes" => "registry = 'fleet.example'\n",
            "ssh" => "host = 'worker'\nos = 'linux'\narch = 'amd64'\n",
            "modal" => "",
            _ => panic!("unknown test backend {backend}"),
        };
        let storage = if backend == "kubernetes" { "max_ephemeral_storage_mib = 10240\n" } else { "" };
        format!(
            "{}[destinations.build.{backend}]\n{backend_settings}\n[destinations.build.limits]\n\
             max_concurrent = 1\nmax_cpu = 4\nmax_memory_mib = 6144\nmax_cargo_jobs = 4\nmax_timeout_secs = 3600\n{storage}",
            self.allow("build")
        )
    }

    fn limited(&self, sub: &str, envs: &[(&str, &str)], args: &[&str]) -> Command {
        self.command_with(sub, &["--destination", "build"], envs, args)
    }

    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.repo().join(path), text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.repo().join(path)).unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out =
            Command::new("git").env("GIT_CONFIG_GLOBAL", "/dev/null").current_dir(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn refs(&self) -> Vec<String> {
        self.git(&self.repo(), &["for-each-ref", "--format=%(refname)", "refs/offload"])
            .lines()
            .map(String::from)
            .collect()
    }

    fn modal() -> Env {
        let env = Env::new();
        env.write_config("backend = \"modal\"\n");
        let toml = env.read("offload.toml");
        env.write("offload.toml", &format!("{toml}[modal]\nimage = \"widget-toolchain\"\n"));
        let ignore = env.read(".gitignore");
        env.write(".gitignore", &format!("{ignore}target/\n"));
        env.git(&env.repo(), &["add", "-A"]);
        env.git(&env.repo(), &["commit", "-q", "-m", "modal"]);
        env
    }

    fn modal_dir(&self) -> PathBuf {
        self.dir.join("modal")
    }

    fn modal_log(&self, file: &str) -> String {
        std::fs::read_to_string(self.modal_dir().join(file)).unwrap_or_default()
    }

    fn macos() -> Env {
        let env = Env::new();
        env.write_config("registry = \"reg.example\"\n[ssh.macos]\nhost = \"mac-test\"\nenv = { K = \"it's v\" }\n");
        env
    }

    fn ssh_dir(&self) -> PathBuf {
        self.dir.join("ssh")
    }

    /// The job directories on the fake Mac.
    fn ssh_jobs(&self) -> Vec<String> {
        let mut jobs: Vec<String> = std::fs::read_dir(self.ssh_dir().join("home/offload"))
            .map(|d| d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        jobs.sort();
        jobs
    }

    fn ssh_calls(&self) -> usize {
        std::fs::read_to_string(self.ssh_dir().join("calls")).map(|c| c.lines().count()).unwrap_or(0)
    }

    fn run_macos(&self, flags: &[&str], envs: &[(&str, &str)], args: &[&str]) -> Output {
        let mut flags = flags.to_vec();
        flags.extend(["--os", "macos"]);
        self.command_with("run", &flags, envs, args).output().unwrap()
    }

    fn command(&self, sub: &str, envs: &[(&str, &str)], args: &[&str]) -> Command {
        self.command_with(sub, &[], envs, args)
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_offload"));
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("XDG_CONFIG_HOME", self.dir.join("cfg"))
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("XDG_STATE_HOME", self.dir.join("xdg-state"))
            .env("TMPDIR", self.dir.join("tmp"))
            // Set when these tests themselves run inside an offload job; the fakes' remotes must not inherit them.
            .env_remove("OFFLOAD_CACHE_DIR")
            .env_remove("OFFLOAD_INPLACE")
            .env_remove("OFFLOAD_WORKDIR");
        cmd
    }

    fn fake_cli(&self) -> Command {
        let mut cmd = self.cli();
        cmd.current_dir(self.repo())
            .env("KUBECTL", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-kubectl"))
            .env("FAKE_KUBECTL_DIR", self.state())
            .env("OFFLOAD_MODAL", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-modal"))
            .env("FAKE_MODAL_DIR", self.modal_dir())
            .env("OFFLOAD_SSH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-ssh"))
            .env("FAKE_SSH_DIR", self.ssh_dir());
        cmd
    }

    fn command_with(&self, sub: &str, flags: &[&str], envs: &[(&str, &str)], args: &[&str]) -> Command {
        let mut cmd = self.fake_cli();
        cmd.arg(sub).args(flags).arg("--").args(args);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        cmd
    }

    fn run(&self, envs: &[(&str, &str)], args: &[&str]) -> Output {
        self.command("run", envs, args).output().unwrap()
    }

    fn run_with(&self, flags: &[&str], args: &[&str]) -> Output {
        self.command_with("run", flags, &[], args).output().unwrap()
    }

    fn warm(&self, envs: &[(&str, &str)], args: &[&str]) -> Output {
        self.command("warm", envs, args).output().unwrap()
    }

    fn report(&self, sub: &str) -> Value {
        self.report_with_config(sub, "no-config")
    }

    fn report_with_config(&self, sub: &str, config: &str) -> Value {
        let out =
            self.cli().current_dir(&self.dir).env("XDG_CONFIG_HOME", self.dir.join(config)).arg(sub).output().unwrap();
        assert!(out.status.success(), "{sub}: {}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn artifacts(&self, args: &[&str]) -> Output {
        self.cli().current_dir(&self.dir).arg("artifacts").args(args).output().unwrap()
    }

    fn artifact_list(&self) -> Value {
        let out = self.artifacts(&["list"]);
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn explain(&self, id: &Value) -> Value {
        let out = self
            .cli()
            .current_dir(&self.dir)
            .env("XDG_CONFIG_HOME", self.dir.join("no-config"))
            .args(["explain", id.as_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn policy_program(&self, script: &str) -> PathBuf {
        let path = self.dir.join("policy with spaces");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn policy_fallback(&self) -> String {
        format!("{}[destinations.backup.ssh]\nhost = 'backup'\nos = 'linux'\narch = 'amd64'\n", self.allow("backup"))
    }

    fn automatic_order(&self, backend: &str, wait: u32) -> String {
        format!(
            "{}{}[policy]\nautomatic = true\norder = [{{ destination = 'build', max_wait_secs = {wait} }}, \
             {{ destination = 'backup' }}]\n",
            self.limited_config(backend),
            self.policy_fallback(),
        )
    }

    fn database(&self) -> PathBuf {
        self.dir.join("xdg-state/offload/runs.sqlite3")
    }

    fn blocked_run(&self) -> (Child, File) {
        self.blocked_run_with(&[], &[])
    }

    fn fifo(&self, name: &str) -> PathBuf {
        let path = self.dir.join(name);
        assert!(Command::new("mkfifo").arg(&path).status().unwrap().success());
        path
    }

    fn blocked_run_with(&self, flags: &[&str], envs: &[(&str, &str)]) -> (Child, File) {
        let path = self.fifo("gate");
        let mut child = self
            .command_with(
                "run",
                flags,
                envs,
                &["sh", "-c", "echo ready; read -r line < \"$1\" || :", "sh", path.to_str().unwrap()],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut ready).unwrap();
        assert_eq!(ready, "ready\n");
        let gate = OpenOptions::new().write(true).open(path).unwrap();
        (child, gate)
    }

    fn calls(&self, verb: &str) -> usize {
        let calls = std::fs::read_to_string(self.state().join("calls")).unwrap_or_default();
        calls.lines().filter(|l| l.split(' ').next() == Some(verb)).count()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn doctor(cmd: &mut Command, ok: bool) -> Value {
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(i32::from(!ok)), "{}{}", stdout(&out), stderr(&out));
    assert!(out.stderr.is_empty(), "{}", stderr(&out));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["version"], 1);
    assert_eq!(report["ok"], ok);
    report
}

fn doctor_check<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["checks"].as_array().unwrap().iter().find(|c| c["id"] == id).unwrap_or_else(|| panic!("{id}: {report}"))
}

#[test]
fn doctor_checks_the_linked_worktree_without_invoking_policy_or_backends() {
    let env = Env::new();
    let linked = env.dir.join("linked");
    env.git(&env.repo(), &["worktree", "add", "--detach", linked.to_str().unwrap()]);
    let marker = env.dir.join("policy-ran");
    let program = env.policy_program(&format!("touch '{}'", marker.display()));
    env.write_config(&format!("{}[policy]\nautomatic = true\nprogram = {program:?}\n", env.limited_config("ssh")));
    let report = doctor(
        env.fake_cli().current_dir(linked).args([
            "doctor",
            "--destination",
            "build",
            "--os",
            "linux",
            "--arch",
            "x86_64",
        ]),
        true,
    );
    assert_eq!(report["destination"], json!({"name":"build", "backend":"ssh", "os":"linux", "arch":["amd64"]}));
    for id in ["user_config", "policy", "repo_config", "repo_grant", "backend_tool", "state_permissions"] {
        assert_eq!(doctor_check(&report, id)["status"], "ok");
    }
    assert_eq!(doctor_check(&report, "connectivity")["code"], "not_requested");
    assert!(!marker.exists());
    assert!(!env.ssh_dir().exists());
    assert!(!env.dir.join("xdg-state").exists());
    assert!(!env.dir.join("cache").exists());
    assert!(env.refs().is_empty());
}

#[test]
fn doctor_reports_missing_and_invalid_configuration_without_values() {
    let env = Env::new();
    let report = doctor(env.fake_cli().env("XDG_CONFIG_HOME", env.dir.join("missing")).arg("doctor"), false);
    assert_eq!(doctor_check(&report, "user_config")["code"], "missing_user_config");
    assert_eq!(doctor_check(&report, "repo_config")["status"], "ok");
    env.write_config("backend = 'private-user-config-value'\n");
    env.write("offload.toml", "image = 'private-repo-config-value'\narch = ['private-repo-arch']\n");
    let report = doctor(env.fake_cli().args(["doctor", "--connect"]), false);
    assert_eq!(doctor_check(&report, "user_config")["code"], "invalid_user_config");
    assert_eq!(doctor_check(&report, "repo_config")["code"], "invalid_repo_config");
    assert_eq!(doctor_check(&report, "connectivity")["code"], "local_checks_failed");
    assert!(!report.to_string().contains("private-"));
    assert!(!env.state().join("calls").exists());
}

#[test]
fn doctor_requires_git_origin_and_checks_for_backend_tools() {
    let env = Env::new();
    env.git(&env.repo(), &["remote", "remove", "origin"]);
    let report = doctor(env.fake_cli().env("KUBECTL", env.dir.join("no-kubectl")).arg("doctor"), false);
    assert_eq!(doctor_check(&report, "origin")["code"], "origin_required");
    assert_eq!(doctor_check(&report, "backend_tool")["code"], "missing_kubectl");
    assert_eq!(doctor_check(&report, "kubeconfig")["code"], "kubeconfig_unreadable");
    let report = doctor(env.fake_cli().current_dir(&env.dir).arg("doctor"), false);
    assert_eq!(doctor_check(&report, "repository")["code"], "git_worktree_required");
}

#[test]
fn doctor_never_routes_or_connects_without_an_eligible_destination() {
    let env = Env::new();
    env.write_config("[destinations.build.ssh]\nhost = 'worker'\nos = 'linux'\narch = 'arm64'\n");
    let report = doctor(env.fake_cli().args(["doctor", "--connect"]), false);
    assert_eq!(doctor_check(&report, "destination")["code"], "destination_required");
    let report = doctor(env.fake_cli().args(["doctor", "--destination", "build", "--connect"]), false);
    assert_eq!(doctor_check(&report, "repo_grant")["code"], "repo_not_allowed");
    assert_eq!(doctor_check(&report, "request")["code"], "platform_mismatch");
    assert_eq!(doctor_check(&report, "connectivity")["code"], "local_checks_failed");
    assert!(!env.ssh_dir().exists());
    env.write_config(&env.limited_config("ssh"));
    let report = doctor(env.fake_cli().args(["doctor", "--destination", "build", "--os", "macos"]), false);
    assert_eq!(doctor_check(&report, "destination")["code"], "os_mismatch");
}

#[test]
fn doctor_checks_limits_and_private_state_permissions_without_touching_the_database() {
    let env = Env::new();
    env.write_config(&env.limited_config("ssh"));
    env.write("offload.toml", "[resources]\ncpu = 5.0\n");
    let database = env.database();
    let dir = database.parent().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(&database, "not a database").unwrap();
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o644)).unwrap();
    let report = doctor(env.fake_cli().args(["doctor", "--destination", "build", "--connect"]), false);
    assert_eq!(doctor_check(&report, "request")["code"], "resource_limits");
    assert_eq!(doctor_check(&report, "state_permissions")["code"], "state_unavailable");
    assert_eq!(std::fs::read_to_string(database).unwrap(), "not a database");
    assert!(!env.ssh_dir().exists());
}

#[test]
fn doctor_kubernetes_probes_only_the_selected_namespace_and_redacts_failures() {
    let env = Env::new();
    env.write_config("registry = 'example.com'\ncontext = 'test-context'\nnamespace = 'test-ns'\n");
    std::fs::write(env.dir.join("cfg/offload/kubeconfig"), "stand-in only").unwrap();
    let report = doctor(env.fake_cli().args(["doctor", "--connect"]), true);
    assert_eq!(doctor_check(&report, "connectivity")["status"], "ok");
    let report = doctor(
        env.fake_cli()
            .args(["doctor", "--connect"])
            .env("FAKE_KUBE_PROBE_RC", "1")
            .env("FAKE_KUBE_PROBE_STDOUT", "private-probe-stdout")
            .env("FAKE_KUBE_PROBE_STDERR", "private-probe-stderr"),
        false,
    );
    assert_eq!(doctor_check(&report, "connectivity")["code"], "probe_failed");
    assert!(!report.to_string().contains("private-probe-"));
    let report = doctor(
        env.fake_cli().args(["doctor", "--connect"]).env("FAKE_KUBE_AUTH_PLUGIN", "private-credential-plugin"),
        false,
    );
    assert_eq!(doctor_check(&report, "connectivity")["code"], "kubeconfig_uses_auth_plugin");
    assert!(!report.to_string().contains("private-credential-plugin"));
    let calls = std::fs::read_to_string(env.state().join("calls")).unwrap();
    assert_eq!(calls.lines().count(), 5);
    assert_eq!(env.calls("config"), 3);
    assert_eq!(calls.lines().filter(|l| *l == "get --raw /api/v1/namespaces/test-ns/pods?limit=1").count(), 2);
    let options = std::fs::read_to_string(env.state().join("options")).unwrap();
    assert!(options.lines().all(|l| l.ends_with("--context test-context -n test-ns")));
    assert!(!env.database().exists());
}

#[test]
fn doctor_connectivity_is_bounded_even_when_the_client_stalls() {
    let env = Env::new();
    std::fs::write(env.dir.join("cfg/offload/kubeconfig"), "stand-in only").unwrap();
    let gate = env.fifo("probe-gate");
    let report = doctor(env.fake_cli().args(["doctor", "--connect"]).env("FAKE_KUBE_PROBE_GATE", gate), false);
    assert_eq!(doctor_check(&report, "connectivity")["code"], "probe_timed_out");
    assert_eq!(env.calls("get"), 1);
}

#[test]
fn doctor_modal_uses_app_lookup_without_creating_a_sandbox_or_cache() {
    let env = Env::modal();
    env.write_config("backend = 'modal'\n[modal]\napp = 'build-app'\nenvironment = 'test-env'\n");
    let report = doctor(env.fake_cli().arg("doctor"), true);
    assert_eq!(doctor_check(&report, "connectivity")["status"], "skipped");
    assert!(!env.modal_dir().exists());
    let report = doctor(env.fake_cli().args(["doctor", "--connect"]), true);
    assert_eq!(doctor_check(&report, "connectivity")["status"], "ok");
    let report = doctor(env.fake_cli().args(["doctor", "--connect"]).env("FAKE_MODAL_PROBE_RC", "1"), false);
    assert_eq!(doctor_check(&report, "connectivity")["code"], "probe_failed");
    assert_eq!(env.modal_log("calls").lines().collect::<Vec<_>>(), ["doctor "; 2]);
    assert_eq!(env.modal_log("options").lines().collect::<Vec<_>>(), ["--app build-app --env test-env"; 2]);
    assert!(!env.dir.join("cache").exists());
}

#[test]
fn doctor_ssh_checks_platform_without_job_directories_or_wrapper() {
    let env = Env::new();
    env.write_config(&format!(
        "{}[destinations.build.ssh]\nhost = 'worker'\nos = 'linux'\narch = 'amd64'\nwrapper = ['not-a-command']\n",
        env.allow("build")
    ));
    let cmd = &mut env.fake_cli();
    cmd.args(["doctor", "--destination", "build", "--connect"]);
    let report = doctor(cmd.env("FAKE_SSH_PLATFORM", "Linux x86_64"), true);
    assert_eq!(doctor_check(&report, "connectivity")["status"], "ok");
    let report = doctor(cmd.env("FAKE_SSH_PLATFORM", "Linux aarch64"), false);
    assert_eq!(doctor_check(&report, "connectivity")["code"], "remote_platform_mismatch");
    assert_eq!(env.ssh_calls(), 2);
    assert!(env.ssh_jobs().is_empty());
}

fn phases(run: &Value) -> Vec<&str> {
    run["phases"].as_array().unwrap().iter().map(|p| p["phase"].as_str().unwrap()).collect()
}

fn check_run_events(events: &[Value], code: i32) {
    assert_eq!(events[0]["event"], "started");
    let id = events[0]["run_id"].as_str().unwrap();
    assert_eq!(id.len(), 32);
    for event in events {
        assert_eq!(event["version"], 1, "{event}");
        assert_eq!(event["run_id"], id, "{event}");
    }
    let finished = events.last().unwrap();
    assert_eq!(finished["event"], "finished");
    assert_eq!(finished["exit_code"], code);
    assert!(events[1..events.len() - 1].iter().all(|e| e["event"] != "started" && e["event"] != "finished"));
}

fn run_events(out: &Output) -> Vec<Value> {
    assert!(out.stdout.ends_with(b"\n"), "{}", stdout(out));
    let events: Vec<_> = std::str::from_utf8(&out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
        .collect();
    check_run_events(&events, out.status.code().unwrap());
    events
}

fn event_bytes(event: &Value) -> Vec<u8> {
    let data = event["data"].as_str().unwrap();
    match event["encoding"].as_str().unwrap() {
        "utf8" => data.as_bytes().to_vec(),
        "hex" => {
            assert_eq!(data.len() % 2, 0);
            (0..data.len()).step_by(2).map(|i| u8::from_str_radix(&data[i..i + 2], 16).unwrap()).collect()
        }
        encoding => panic!("unknown output encoding {encoding}"),
    }
}

#[test]
fn json_run_streams_both_pipes_before_the_command_can_exit() {
    let env = Env::new();
    let path = env.fifo("json-gate");
    let mut gate = OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let mut child = PendingRun(Some(
        env.command_with(
            "run",
            &["--json"],
            &[],
            &[
                "sh",
                "-c",
                r#"printf 'output-marker"\377'; printf 'mixed-marker\n' >&2; read -r line < "$1""#,
                "sh",
                path.to_str().unwrap(),
            ],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap(),
    ));
    let stdout = child.0.as_mut().unwrap().stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if tx.send(serde_json::from_str::<Value>(&line.unwrap()).unwrap()).is_err() {
                break;
            }
        }
    });
    let mut events = Vec::new();
    let (mut output, mut mixed) = (Vec::new(), Vec::new());
    let until = Instant::now() + Duration::from_secs(8);
    while output.len() < b"output-marker\"\xff".len() || mixed.len() < b"mixed-marker\n".len() {
        let event = rx.recv_timeout(until.saturating_duration_since(Instant::now())).unwrap();
        assert_ne!(event["event"], "finished");
        if event["event"] == "output" {
            if event["stream"] == "stdout" {
                output.extend(event_bytes(&event));
            } else {
                assert!(event.get("stream").is_none());
                mixed.extend(event_bytes(&event));
            }
        }
        events.push(event);
    }
    assert_eq!(output, b"output-marker\"\xff");
    assert_eq!(mixed, b"mixed-marker\n");
    assert!(child.0.as_mut().unwrap().try_wait().unwrap().is_none());
    assert_eq!(events[2]["destination"], "kubernetes");
    assert_eq!(
        events.iter().filter_map(|e| e["phase"].as_str()).collect::<Vec<_>>(),
        ["prepare", "snapshot", "base_lookup", "start", "upload", "checkout", "command"]
    );
    gate.write_all(b"continue\n").unwrap();
    let out = child.finish();
    reader.join().unwrap();
    events.extend(rx);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(out.stderr.is_empty(), "{}", stderr(&out));
    check_run_events(&events, 0);
    assert_eq!(events.last().unwrap()["outcome"], "succeeded");
    assert_eq!(events[events.len() - 2]["phase"], "cleanup");
    assert_eq!(events[0]["run_id"], env.report("history")[0]["id"]);
    assert!(env.report("history")[0]["first_output_ms"].as_u64().is_some());
    let ledger = std::fs::read(env.database()).unwrap();
    for marker in [b"output-marker".as_slice(), b"mixed-marker"] {
        assert!(!ledger.windows(marker.len()).any(|window| window == marker));
    }
}

#[test]
fn first_output_is_recorded_for_raw_stderr_but_not_for_status_or_silence() {
    let env = Env::new();
    let out = env.run(&[("LC_ALL", "POSIX")], &["sh", "-c", "printf '\\000\\377' >&2; test \"$LC_ALL\" = POSIX"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(out.stderr, b"\x00\xff");
    assert!(out.stdout.is_empty());
    let history = env.report("history");
    assert!(history[0]["first_output_ms"].as_u64().is_some());
    assert!(history[0]["attempts"][0]["execution_ms"].as_u64().is_some());

    let out = env.run(&[], &["sh", "-c", "exit 7"]);
    assert_eq!(out.status.code(), Some(7));
    assert!(stderr(&out).contains("command terminated with exit code 7"));
    let history = env.report("history");
    assert!(history[0]["first_output_ms"].is_null());
    assert!(history[0]["attempts"][0]["execution_ms"].as_u64().is_some());

    let out = env.run(&[], &["sh", "-c", "kill -TERM $$"]);
    assert_eq!(out.status.code(), Some(143), "{}", stderr(&out));

    let out = env.run(&[("FAKE_DROP", "1")], &["true"]);
    assert!(stderr(&out).contains("lost connection to pod"));
    let history = env.report("history");
    assert!(history[0]["first_output_ms"].is_null());
    assert!(history[0]["attempts"][0]["execution_ms"].is_null());
    assert!(history[0]["attempts"][0]["observed"].is_null());
}

#[test]
fn json_run_reports_validation_and_worker_setup_failures() {
    let env = Env::new();
    let out = env.run_with(&["--json", "--fetch", "../outside"], &["true"]);
    let events = run_events(&out);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(events.len(), 3);
    assert_eq!(events[1]["phase"], "prepare");
    assert_eq!(events[2]["outcome"], "error");
    assert!(events[2]["error"].as_str().unwrap().contains("../outside"));
    assert_eq!(env.calls("create"), 0);

    let out = env.command_with("run", &["--json"], &[("FAKE_CREATE_LOST", "1")], &["true"]).output().unwrap();
    let events = run_events(&out);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(events[2]["destination"], "kubernetes");
    assert_eq!(events[events.len() - 2]["phase"], "cleanup");
    let finished = events.last().unwrap();
    assert_eq!(finished["outcome"], "error");
    assert!(finished["error"].as_str().unwrap().contains("lost create response"));
    assert!(!events.iter().any(|e| e["phase"] == "command"));
}

#[test]
fn reports_work_with_empty_state_outside_a_repository_and_without_configuration() {
    let env = Env::new();
    for sub in ["ps", "history", "fleet", "usage"] {
        assert_eq!(env.report(sub), json!([]));
    }
    let fallback = env.dir.join("home");
    let out = env
        .cli()
        .current_dir(&env.dir)
        .env_remove("XDG_STATE_HOME")
        .env("HOME", &fallback)
        .arg("history")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(fallback.join(".local/state/offload/runs.sqlite3").is_file());
}

#[test]
fn the_ledger_keeps_only_private_metadata_and_timings() {
    let env = Env::new();
    env.git(
        &env.repo(),
        &["remote", "set-url", "origin", "https://url-marker@example.com/acme/widget.git?query-marker"],
    );
    let out = env.run(
        &[("LEDGER_TEST_VALUE", "environment-marker")],
        &[
            "/bin/sh",
            "-c",
            "echo stdout-marker; echo stderr-marker >&2; echo \"$LEDGER_TEST_VALUE\"",
            "argument-marker",
        ],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "stdout-marker\nenvironment-marker\n");
    assert!(stderr(&out).contains("stderr-marker"));

    let history = env.report("history");
    let run = &history[0];
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(run["executable"], "sh");
    assert_eq!(run["kind"], "run");
    assert_eq!(run["repo"], "widget");
    assert_eq!(run["worktree"], env.repo().canonicalize().unwrap().to_str().unwrap());
    assert_eq!(run["destination"], "kubernetes");
    assert_eq!(run["outcome"], "succeeded");
    assert_eq!(run["exit_code"], 0);
    assert_eq!(
        phases(run),
        ["prepare", "snapshot", "base_lookup", "start", "upload", "checkout", "command", "results", "cleanup"]
    );
    assert!(run["finished_at_ms"].as_i64().unwrap() >= run["started_at_ms"].as_i64().unwrap());
    let phase_ms: i64 = run["phases"].as_array().unwrap().iter().map(|p| p["duration_ms"].as_i64().unwrap()).sum();
    assert!(phase_ms <= run["duration_ms"].as_i64().unwrap());
    assert!(run["first_output_ms"].as_i64().unwrap() <= run["duration_ms"].as_i64().unwrap());
    let attempt = &run["attempts"][0];
    assert_eq!(attempt["backend"], "kubernetes");
    assert_eq!(attempt["worker"], "worker");
    assert_eq!(attempt["target"], format!("{}-pod", attempt["job"].as_str().unwrap()));
    assert_eq!(attempt["requested"]["memory_mib"], 6144);
    assert!(attempt["requested"]["cpu_limit"].is_null());
    if let Ok(version) = Command::new("/usr/bin/time").arg("--version").output()
        && version.status.success()
        && stdout(&version).to_ascii_lowercase().contains("gnu")
    {
        let usage = &attempt["observed"];
        assert!(usage["cpu_user_ms"].as_u64().is_some());
        assert!(usage["cpu_system_ms"].as_u64().is_some());
        assert!(usage["peak_rss_bytes"].as_u64().is_some());
    }

    let db = env.database();
    assert_eq!(db.parent().unwrap().metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(db.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let bytes = std::fs::read(&db).unwrap();
    for not_recorded in [
        "/bin/sh",
        "argument-marker",
        "environment-marker",
        "stdout-marker",
        "stderr-marker",
        "url-marker",
        "query-marker",
    ] {
        assert!(
            !bytes.windows(not_recorded.len()).any(|window| window == not_recorded.as_bytes()),
            "logged {not_recorded}"
        );
    }
    assert_eq!(
        env.report("usage"),
        json!([{
            "destination": "kubernetes", "kind": "run", "completed": 1, "timed": 1, "duration_ms": run["duration_ms"]
        }])
    );
}

#[test]
fn an_insecure_state_directory_is_not_used_and_does_not_block_jobs() {
    let env = Env::new();
    let db = env.database();
    let dir = db.parent().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let run = env.run_with(&["--json"], &["true"]);
    assert!(run.status.success(), "{}", stderr(&run));
    assert_eq!(run_events(&run).last().unwrap()["outcome"], "succeeded");
    assert!(stderr(&run).contains("cannot record run state"));
    let history = env.cli().current_dir(&env.dir).arg("history").output().unwrap();
    assert_eq!(history.status.code(), Some(1));
    assert!(stderr(&history).contains("state directory must be private"));
    assert!(!db.exists());
}

#[test]
fn retention_removes_old_completed_runs_but_not_old_live_runs() {
    let env = Env::new();
    assert!(env.run(&[], &["true"]).status.success());
    assert_eq!(env.run(&[], &["false"]).status.code(), Some(1));
    let (child, gate) = env.blocked_run();
    let db = rusqlite::Connection::open(env.database()).unwrap();
    db.execute(
        "UPDATE runs SET finished_at_ms = finished_at_ms - ?1 WHERE executable = 'true'",
        [31_i64 * 24 * 60 * 60 * 1000],
    )
    .unwrap();
    db.execute("UPDATE runs SET started_at_ms = 0 WHERE finished_at_ms IS NULL", []).unwrap();

    let history = env.report("history");
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(history[0]["executable"], "false");
    assert_eq!(env.report("ps")[0]["executable"], "sh");
    assert_eq!(
        env.report("fleet"),
        json!([{"destination": "kubernetes", "active": 1, "completed": 1,
        "queued": 0, "occupied": 0, "unconfirmed": []}])
    );
    let rows: i64 = db.query_row("SELECT COUNT(*) FROM runs WHERE executable = 'true'", [], |r| r.get(0)).unwrap();
    assert_eq!(rows, 0, "old rows must be deleted, not just hidden");

    drop(gate);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(env.report("ps"), json!([]));
    assert_eq!(env.report("usage")[0]["completed"], 2);
}

#[test]
fn user_retention_applies_to_existing_history_and_rejects_invalid_values_without_pruning() {
    let env = Env::new();
    assert!(env.run(&[], &["true"]).status.success());
    let db = rusqlite::Connection::open(env.database()).unwrap();
    db.execute("UPDATE runs SET finished_at_ms = 0", []).unwrap();
    for invalid in ["-1", "'always'", "1.5"] {
        env.write_config(&format!("retention_days = {invalid}\n"));
        let out = env.cli().arg("history").output().unwrap();
        assert!(!out.status.success());
        assert!(stderr(&out).contains("retention_days"));
    }
    env.write_config("retention_days = 'forever'\nregistry = 'reg.example'\n");
    assert!(env.run(&[], &["true"]).status.success());
    assert_eq!(env.report_with_config("history", "cfg").as_array().unwrap().len(), 2);
    db.execute("UPDATE runs SET finished_at_ms = finished_at_ms - ?1", [8_i64 * 86_400_000]).unwrap();
    env.write_config("retention_days = 7\nregistry = 'reg.example'\n");
    assert_eq!(env.report_with_config("history", "cfg"), json!([]));
}

#[test]
fn zero_retention_tracks_live_runs_but_discards_them_at_completion() {
    let env = Env::new();
    assert!(env.run(&[], &["true"]).status.success());
    env.write_config("retention_days = 0\nregistry = 'reg.example'\n");
    let (child, gate) = env.blocked_run();
    assert_eq!(env.report_with_config("ps", "cfg")[0]["executable"], "sh");
    assert_eq!(env.report_with_config("history", "cfg"), json!([]));
    drop(gate);
    assert!(child.wait_with_output().unwrap().status.success());
    env.write_config("retention_days = 'forever'\nregistry = 'reg.example'\n");
    assert_eq!(env.report_with_config("history", "cfg"), json!([]));
    assert_eq!(env.report_with_config("usage", "cfg"), json!([]));
}

#[test]
fn a_killed_client_is_no_longer_active_and_does_not_invent_a_duration_or_exit_code() {
    let env = Env::new();
    let (mut child, gate) = env.blocked_run();
    let before = env.report("ps");
    assert_eq!(before.as_array().unwrap().len(), 1);
    child.kill().unwrap();
    let status = child.wait().unwrap();
    drop(gate);
    assert!(!status.success());

    assert_eq!(env.report("ps"), json!([]));
    let history = env.report("history");
    assert_eq!(history[0]["id"], before[0]["id"]);
    assert_eq!(history[0]["outcome"], "interrupted");
    assert!(history[0]["exit_code"].is_null());
    assert!(history[0]["duration_ms"].is_null());
    assert_eq!(
        env.report("usage"),
        json!([{"destination": "kubernetes", "kind": "run", "completed": 1, "timed": 0, "duration_ms": 0}])
    );
}

#[test]
fn a_passing_command_streams_its_output_and_cleans_up() {
    let env = Env::new();
    let out = env.run(&[], &["sh", "-c", "echo hello; echo oops >&2"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "hello\n");
    assert!(stderr(&out).contains("oops"));
    let deleted = std::fs::read_to_string(env.state().join("deleted")).unwrap();
    assert!(deleted.starts_with("job offload-widget-"), "{deleted}");
    assert_eq!(env.refs(), Vec::<String>::new());
    let spec = std::fs::read_to_string(env.state().join("job.json")).unwrap();
    assert!(spec.contains("reg.example/base/widget:main"), "{spec}");
    assert!(spec.contains("/home/runner/_work/widget/widget"), "{spec}");
    assert!(spec.contains("\"kubernetes.io/arch\""), "{spec}");
}

#[test]
fn a_failing_command_gives_its_exit_status() {
    let env = Env::new();
    let out = env.run(&[], &["sh", "-c", "echo before; exit 3"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(stdout(&out), "before\n");
    assert_eq!(env.refs(), Vec::<String>::new());
    let history = env.report("history");
    assert_eq!(history[0]["outcome"], "command_failed");
    assert_eq!(history[0]["exit_code"], 3);
}

#[test]
fn the_worktree_goes_in_with_untracked_files_and_without_ignored_ones() {
    let env = Env::new();
    env.write("untracked.txt", "u\n");
    env.write("ignored.txt", "i\n");
    env.write("a.txt", "edited\n");
    let out = env.run(&[], &["sh", "-c", "cat a.txt untracked.txt; ls ignored.txt 2>&1; true"]);
    assert_eq!(stdout(&out).lines().take(2).collect::<Vec<_>>(), ["edited", "u"], "{}", stderr(&out));
    assert!(stdout(&out).contains("No such file"), "{}", stdout(&out));
}

#[test]
fn changes_a_command_makes_are_applied_to_the_worktree() {
    let env = Env::new();
    let out = env.run(&[], &["sh", "-c", "echo formatted > a.txt; echo new > c.txt; rm b.txt"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(env.read("a.txt"), "formatted\n");
    assert_eq!(env.read("c.txt"), "new\n");
    assert!(!env.repo().join("b.txt").exists());
    assert_eq!(env.refs(), Vec::<String>::new());
    assert_eq!(env.git(&env.repo(), &["log", "--format=%s"]), "init", "HEAD must not move");
}

#[test]
fn a_command_that_changes_nothing_applies_nothing() {
    let env = Env::new();
    env.write("a.txt", "dirty\n");
    let out = env.run(&[], &["true"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(env.read("a.txt"), "dirty\n");
    assert_eq!(env.refs(), Vec::<String>::new());
}

#[test]
fn fetched_paths_come_back_even_when_ignored() {
    let env = Env::new();
    env.write(".gitignore", "ignored.txt\nout/\n");
    let script = "mkdir -p out/sub && echo bin > out/sub/tool && echo more > out/more && echo i > ignored.txt";
    let out = env.run_with(&["--fetch", "ignored.txt", "--fetch-always", "./out/"], &["sh", "-c", script]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(env.read("ignored.txt"), "i\n");
    assert_eq!(env.read("out/sub/tool"), "bin\n");
    assert_eq!(env.read("out/more"), "more\n");
    assert_eq!(env.refs(), Vec::<String>::new());
    let history = env.report("history");
    let id = history[0]["id"].as_str().unwrap();
    assert_eq!(env.artifact_list(), json!([{ "run_id": id, "paths": ["ignored.txt", "out"] }]));
    assert!(stderr(&out).contains(&format!("artifacts retained for run {id}")));

    std::fs::remove_dir_all(env.repo()).unwrap();
    let out = env.artifacts(&["get", id, "./out/sub/tool"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(std::fs::read_to_string(env.dir.join("tool")).unwrap(), "bin\n");
    let out = env.artifacts(&["get", id, "out", "--output", "saved"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(std::fs::read_to_string(env.dir.join("saved/more")).unwrap(), "more\n");
    let out = env.artifacts(&["get", id, "ignored.txt"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(std::fs::read_to_string(env.dir.join("ignored.txt")).unwrap(), "i\n");
    for (run_id, path, output) in [
        ("../", "out", "not-created"),
        (id, "../out", "not-created"),
        (id, "/out", "not-created"),
        (id, "out/sub/missing", "not-created"),
        (id, "out/sub/tool", "ignored.txt"),
    ] {
        assert!(!env.artifacts(&["get", run_id, path, "--output", output]).status.success());
    }
    assert!(!env.dir.join("not-created").exists());
    assert_eq!(std::fs::read_to_string(env.dir.join("ignored.txt")).unwrap(), "i\n");
}

#[test]
fn a_fetched_executable_keeps_its_mode_and_replaces_the_old_file() {
    let env = Env::new();
    env.write("ignored.txt", "old\n");
    let out = env
        .run_with(&["--fetch", "ignored.txt"], &["sh", "-c", "echo '#!/bin/sh' > ignored.txt; chmod +x ignored.txt"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(env.read("ignored.txt"), "#!/bin/sh\n");
    let mode = std::fs::metadata(env.repo().join("ignored.txt")).unwrap();
    assert_ne!(std::os::unix::fs::PermissionsExt::mode(&mode.permissions()) & 0o111, 0);
}

#[test]
fn nothing_is_fetched_when_the_command_fails() {
    let env = Env::new();
    let out = env.run_with(&["--fetch", "ignored.txt"], &["sh", "-c", "echo i > ignored.txt; exit 4"]);
    assert_eq!(out.status.code(), Some(4), "{}", stderr(&out));
    assert!(!env.repo().join("ignored.txt").exists());
    assert_eq!(env.artifact_list(), json!([]));
}

#[test]
fn fetch_always_keeps_diagnostics_without_replacing_the_command_exit_code() {
    let env = Env::new();
    env.write(".gitignore", "ignored.txt\nlog/\n");
    let out = env.run_with(
        &["--json", "--fetch", "ignored.txt", "--fetch-always", "missing", "--fetch-always", "log"],
        &["sh", "-c", "mkdir log; echo details > log/test.log; echo i > ignored.txt; exit 42"],
    );
    assert_eq!(out.status.code(), Some(42), "{}", stderr(&out));
    let events = run_events(&out);
    let artifacts: Vec<_> = events.iter().filter(|e| e["event"] == "artifact").collect();
    assert_eq!(artifacts.len(), 3);
    assert_eq!(artifacts[0]["path"], "log");
    assert_eq!(artifacts[0]["status"], "copied");
    assert_eq!(artifacts[1]["path"], "missing");
    assert_eq!(artifacts[1]["status"], "fetch_failed");
    assert!(artifacts[1]["error"].as_str().unwrap().contains("missing"));
    assert_eq!(artifacts[2]["path"], "log");
    assert_eq!(artifacts[2]["status"], "retained");
    assert_eq!(events.last().unwrap()["outcome"], "command_failed");
    assert!(stderr(&out).contains("could not fetch missing:"));
    assert!(!env.repo().join("ignored.txt").exists());
    assert_eq!(env.read("log/test.log"), "details\n");
    let history = env.report("history");
    assert_eq!(history[0]["outcome"], "command_failed");
    let id = events[0]["run_id"].as_str().unwrap();
    assert_eq!(history[0]["id"], id);
    assert_eq!(env.artifact_list(), json!([{ "run_id": id, "paths": ["log"] }]));
    let out = env.artifacts(&["get", id, "log/test.log", "--output", "failure.log"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(std::fs::read_to_string(env.dir.join("failure.log")).unwrap(), "details\n");
}

#[test]
fn artifact_retention_is_private_and_independent_of_history() {
    let env = Env::new();
    env.write_config("retention_days = 0\nregistry = 'reg.example'\n");
    let args = ["sh", "-c", "echo first > ignored.txt"];
    let out = env.run_with(&["--fetch", "ignored.txt"], &args);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(env.report_with_config("history", "cfg"), json!([]));
    let retained = env.artifact_list();
    let id = retained[0]["run_id"].as_str().unwrap();
    let store = env.dir.join("xdg-state/offload/artifacts");
    assert_eq!(store.metadata().unwrap().permissions().mode() & 0o077, 0);
    let dir = File::open(store.join(id)).unwrap();
    dir.set_modified(SystemTime::now() - Duration::from_secs(23 * 3600)).unwrap();
    assert_eq!(env.artifact_list(), retained);
    dir.set_modified(SystemTime::now() - Duration::from_secs(25 * 3600)).unwrap();

    env.write_config("artifact_retention_hours = 'forever'\nregistry = 'reg.example'\n");
    assert_eq!(env.artifact_list(), retained);
    env.write_config("artifact_retention_hours = -1\nregistry = 'reg.example'\n");
    let out = env.artifacts(&["list"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("artifact_retention_hours"));
    assert!(store.join(id).exists());
    env.write_config("registry = 'reg.example'\n");
    assert_eq!(env.artifact_list(), json!([]));
    assert!(!store.join(id).exists());

    let out = env.run_with(&["--fetch", "ignored.txt"], &args);
    assert!(out.status.success(), "{}", stderr(&out));
    let latest = env.artifact_list();
    let latest = latest[0]["run_id"].as_str().unwrap();
    env.write_config("artifact_retention_hours = 0\nregistry = 'reg.example'\n");
    let out = env.run_with(&["--fetch", "ignored.txt"], &["sh", "-c", "echo second > ignored.txt"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(env.read("ignored.txt"), "second\n");
    assert_eq!(env.artifact_list(), json!([]));
    assert!(!store.join(latest).exists());
    assert_eq!(env.report("history").as_array().unwrap().len(), 2);
}

#[test]
fn simultaneous_runs_keep_separate_artifacts() {
    let first = Env::new();
    let second = Env::new();
    let gate = second.fifo("diagnostics-gate");
    let mut run = second
        .command_with(
            "run",
            &["--fetch", "ignored.txt"],
            &[],
            &[
                "sh",
                "-c",
                "echo second > ignored.txt; echo ready; read -r line < \"$1\" || :",
                "sh",
                gate.to_str().unwrap(),
            ],
        )
        .env("XDG_STATE_HOME", first.dir.join("xdg-state"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(run.stdout.take().unwrap()).read_line(&mut ready).unwrap();
    assert_eq!(ready, "ready\n");
    let gate = OpenOptions::new().write(true).open(gate).unwrap();
    let active = first.report("ps");
    let second_id = active[0]["id"].as_str().unwrap();
    assert_eq!(first.artifact_list(), json!([]));
    let out = first.run_with(&["--fetch", "ignored.txt"], &["sh", "-c", "echo first > ignored.txt"]);
    drop(gate);
    let other = run.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(other.status.success(), "{}", stderr(&other));
    let retained = first.artifact_list();
    assert_eq!(retained.as_array().unwrap().len(), 2);
    for artifact in retained.as_array().unwrap() {
        let id = artifact["run_id"].as_str().unwrap();
        let expected = if id == second_id { "second" } else { "first" };
        let out = first.artifacts(&["get", id, "ignored.txt", "--output", expected]);
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(std::fs::read_to_string(first.dir.join(expected)).unwrap().trim(), expected);
    }
}

#[test]
fn archives_cannot_write_outside_the_requested_path_or_install_links() {
    let env = Env::new();
    let outside = env.dir.join("outside");
    let archive_path = env.dir.join("archive.tar");
    env.write(".gitignore", "out/\n");
    for (name, kind) in [
        ("out/../../outside", tar::EntryType::Regular),
        ("/out", tar::EntryType::Regular),
        ("a.txt", tar::EntryType::Regular),
        ("out/link", tar::EntryType::Symlink),
        ("out/link", tar::EntryType::Link),
    ] {
        let mut archive = tar::Builder::new(File::create(&archive_path).unwrap());
        let payload = if kind.is_file() { b"bad".as_slice() } else { b"".as_slice() };
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_link_name("../../outside").unwrap();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_cksum();
        archive.append(&header, payload).unwrap();
        archive.finish().unwrap();
        let out = env
            .command_with(
                "run",
                &["--fetch-always", "out"],
                &[("FAKE_FETCH_ARCHIVE", archive_path.to_str().unwrap())],
                &["true"],
            )
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{name}: {}", stderr(&out));
        assert!(stderr(&out).contains("could not fetch out:"));
        assert!(!outside.exists());
        assert!(!env.repo().join("out").exists());
        assert_eq!(env.read("a.txt"), "one\n");
        assert_eq!(env.artifact_list(), json!([]));
    }
}

#[test]
fn fetched_paths_do_not_follow_local_or_remote_parent_symlinks() {
    let env = Env::new();
    let outside = env.dir.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("log"), "untouched").unwrap();
    env.write(".gitignore", "out\n");
    std::os::unix::fs::symlink(&outside, env.repo().join("out")).unwrap();
    let out = env.run_with(&["--fetch", "out/log"], &["sh", "-c", "mkdir out; echo remote > out/log"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("unsafe or inaccessible directory"));
    assert_eq!(std::fs::read_to_string(outside.join("log")).unwrap(), "untouched");
    let kept = env.artifact_list();
    let id = kept[0]["run_id"].as_str().unwrap();
    assert!(env.artifacts(&["get", id, "out/log"]).status.success());
    assert_eq!(std::fs::read_to_string(env.dir.join("log")).unwrap(), "remote\n");

    let out = env.run_with(
        &["--fetch-always", "out/log"],
        &["sh", "-c", "ln -s \"$1\" out; exit 7", "sh", outside.to_str().unwrap()],
    );
    assert_eq!(out.status.code(), Some(7), "{}", stderr(&out));
    assert!(stderr(&out).contains("symlink in artifact path: out"));
    assert_eq!(env.artifact_list(), kept);
}

#[test]
fn a_missing_fetch_path_fails_the_run() {
    let env = Env::new();
    let out = env.run_with(&["--fetch", "nope"], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("offload: could not fetch nope:"), "{}", stderr(&out));
    assert_eq!(env.report("history")[0]["outcome"], "error");
}

#[test]
fn fetch_paths_outside_the_worktree_are_refused_before_a_job_starts() {
    let env = Env::new();
    for flag in ["--fetch", "--fetch-always"] {
        for bad in ["../x", "/etc/passwd", "a/../../x", ".git/config", ".", ""] {
            let out = env.run_with(&[flag, bad], &["true"]);
            assert_eq!(out.status.code(), Some(1), "{bad}");
            assert!(stderr(&out).contains(flag), "{bad}: {}", stderr(&out));
        }
    }
    assert_eq!(env.calls("create"), 0);
}

#[test]
fn fetch_paths_are_quoted_for_the_shell() {
    let env = Env::new();
    let out = env.run_with(&["--fetch", "it's $HOME.txt"], &["sh", "-c", "echo q > \"it's \\$HOME.txt\""]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(env.read("it's $HOME.txt"), "q\n");
}

#[test]
fn arch_narrows_where_the_job_may_land() {
    let env = Env::new();
    env.write("offload.toml", "image = \"base/widget:main\"\narch = [\"amd64\", \"arm64\"]\n");
    let out = env.run_with(&["--arch", "aarch64"], &["true"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let spec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(env.state().join("job.json")).unwrap()).unwrap();
    let expr = &spec["spec"]["template"]["spec"]["affinity"]["nodeAffinity"]["requiredDuringSchedulingIgnoredDuringExecution"]
        ["nodeSelectorTerms"][0]["matchExpressions"][0];
    assert_eq!(expr["values"], serde_json::json!(["arm64"]));
}

#[test]
fn placement_and_resources_follow_the_configuration() {
    let env = Env::new();
    env.write_config(
        "registry = \"reg.example\"\n[placement]\navoid_node_labels = [\"role/control\"]\npriority_class = \"low\"\n",
    );
    env.write("offload.toml", "image = \"base/widget:main\"\n[placement]\nnode_selector = { pool = \"fast\" }\n[resources]\nmemory = \"2Gi\"\ntimeout = 900\n");
    let out = env.run(&[], &["true"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let spec: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(env.state().join("job.json")).unwrap()).unwrap();
    let pod = &spec["spec"]["template"]["spec"];
    assert_eq!(pod["nodeSelector"], serde_json::json!({"pool": "fast"}));
    assert_eq!(pod["priorityClassName"], "low");
    assert_eq!(
        pod["affinity"]["nodeAffinity"]["preferredDuringSchedulingIgnoredDuringExecution"][0]["preference"]["matchExpressions"]
            [0]["key"],
        "role/control"
    );
    assert_eq!(pod["containers"][0]["resources"]["limits"]["memory"], "2Gi");
    assert_eq!(spec["spec"]["activeDeadlineSeconds"], 900);
}

#[test]
fn an_arch_the_repository_does_not_build_for_is_refused_before_a_job_starts() {
    let env = Env::new();
    let out = env.run_with(&["--arch", "arm64"], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out).trim(), "offload: offload.toml does not build for arm64 (it lists amd64)");
    assert_eq!(env.calls("create"), 0);
    let history = env.report("history");
    assert_eq!(history[0]["outcome"], "error");
    assert_eq!(phases(&history[0]), ["prepare"]);
}

#[test]
fn a_change_that_conflicts_with_an_edit_made_meanwhile_is_kept_as_a_ref() {
    let env = Env::new();
    let real = env.repo().join("a.txt");
    // The job edits a.txt and b.txt; meanwhile the agent edits a.txt in the real worktree.
    let script = format!("echo job > a.txt; echo job > b.txt; echo agent > {}", real.display());
    let out = env.run(&[], &["sh", "-c", &script]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(env.read("a.txt"), "agent\n");
    assert_eq!(env.read("b.txt"), "two\n", "nothing is applied when anything conflicts");
    let refs = env.refs();
    assert_eq!(refs.len(), 2, "{refs:?}");
    let id = refs.iter().find_map(|r| r.strip_prefix("refs/offload/result/")).unwrap();
    assert!(refs.contains(&format!("refs/offload/snapshot/{id}")));
    let expected = git::kept_message(id, &["a.txt".to_string()]);
    assert!(stderr(&out).contains(&expected), "{}\nexpected: {expected}", stderr(&out));
    assert_eq!(
        expected,
        format!(
            "offload: not applied, changed while the job ran: a.txt; the result is refs/offload/result/{id} \
             (git diff refs/offload/snapshot/{id} refs/offload/result/{id})"
        )
    );
    let diff = env.git(
        &env.repo(),
        &["diff", "--name-only", &format!("refs/offload/snapshot/{id}"), &format!("refs/offload/result/{id}")],
    );
    assert_eq!(diff.lines().collect::<Vec<_>>(), ["a.txt", "b.txt"]);
}

#[test]
fn waiting_for_capacity_is_announced_once() {
    let env = Env::new();
    let out = env.run(&[("FAKE_PENDING_POLLS", "2")], &["true"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let notice = "offload: waiting for capacity (0/3 nodes are available: insufficient memory.)";
    assert_eq!(stderr(&out).matches(notice).count(), 1, "{}", stderr(&out));
}

#[test]
fn kubernetes_queue_ends_at_assignment_before_container_startup() {
    let env = Env::new();
    let gate = env.state().join("ready");
    let mut cmd = env.command("run", &[("FAKE_PENDING_GATE", gate.to_str().unwrap())], &["echo", "ready"]);
    let child = PendingRun(Some(cmd.stderr(Stdio::piped()).spawn().unwrap()));
    await_polls(&env, 2);
    assert_eq!(phases(&env.report("ps")[0]).last(), Some(&"kubernetes_queue"));
    File::create(env.state().join("assigned")).unwrap();
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let live = env.report("ps");
        if phases(&live[0]).ends_with(&["start", "kubernetes_queue", "start"]) {
            break;
        }
        assert!(Instant::now() < until, "{live}");
        std::thread::yield_now();
    }
    File::create(gate).unwrap();
    let out = child.finish();
    assert!(out.status.success(), "{}", stderr(&out));
    let history = env.report("history");
    let run = &history[0];
    assert_eq!(phases(run).iter().filter(|&&p| p == "kubernetes_queue").count(), 1);
    let queue = run["phases"].as_array().unwrap().iter().find(|p| p["phase"] == "kubernetes_queue").unwrap();
    let queue_ms = queue["duration_ms"].as_u64().unwrap();
    assert!(queue_ms > 0);
    assert!(run["first_output_ms"].as_u64().unwrap() >= queue_ms);
    assert!(run["attempts"][0]["execution_ms"].as_u64().unwrap() + queue_ms <= run["duration_ms"].as_u64().unwrap());
}

#[test]
fn killed_for_memory_is_reported() {
    let env = Env::new();
    let out = env.run(&[("FAKE_OOM", "1")], &["sh", "-c", "exit 137"]);
    assert_eq!(out.status.code(), Some(137));
    assert!(stderr(&out).contains("offload: killed: out of memory (limit 6Gi)"), "{}", stderr(&out));
    assert_eq!(env.report("history")[0]["outcome"], "out_of_memory");
}

#[test]
fn a_dropped_stream_is_reported_without_a_retry() {
    let env = Env::new();
    let out = env.run(&[("FAKE_DROP", "1")], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("offload: connection to the job lost; run the command again"), "{}", stderr(&out));
    assert_eq!(env.calls("create"), 1);
    assert_eq!(env.refs(), Vec::<String>::new());
    assert_eq!(env.report("history")[0]["outcome"], "connection_lost");
}

#[test]
fn a_preempted_job_runs_again_once() {
    let env = Env::new();
    let out = env.run(&[("FAKE_PREEMPT_ONCE", "1")], &["sh", "-c", "echo ran"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stderr(&out).contains("offload: preempted; running again"), "{}", stderr(&out));
    assert_eq!(stdout(&out), "ran\n");
    assert_eq!(env.calls("create"), 2);
    assert_eq!(env.calls("delete"), 2);
    assert_eq!(env.refs(), Vec::<String>::new());
    let history = env.report("history");
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(history[0]["outcome"], "succeeded");
    let phases = phases(&history[0]);
    assert_eq!(phases.iter().filter(|&&phase| phase == "command").count(), 2);
    assert!(phases.contains(&"retry_cleanup"));
    let attempts = history[0]["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_ne!(attempts[0]["job"], attempts[1]["job"]);
    assert!(attempts[0]["execution_ms"].is_null());
    assert!(attempts[1]["execution_ms"].as_u64().is_some());
    assert!(history[0]["first_output_ms"].as_u64().is_some());
}

/// A repository that pins a toolchain, and a `PATH` on which `rustup` is `script`.
fn pinned_toolchain(env: &Env, script: &str) -> String {
    env.write("rust-toolchain.toml", "[toolchain]\nchannel = \"stable\"\n");
    let bin = env.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("rustup"), format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(bin.join("rustup"), std::fs::Permissions::from_mode(0o700)).unwrap();
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

#[test]
fn toolchain_setup_is_timed_apart_from_the_upload() {
    let env = Env::new();
    let gate = env.fifo("rustup-gate");
    let path = pinned_toolchain(&env, &format!("echo installing; read -r _ < '{}'", gate.display()));
    // Read and write, so opening it never blocks the test.
    let mut release = OpenOptions::new().read(true).write(true).open(&gate).unwrap();
    let child = PendingRun(Some(
        env.command_with("run", &["--json"], &[("PATH", &path)], &["true"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    let until = Instant::now() + Duration::from_secs(8);
    while env.report("ps").get(0).is_none_or(|run| phases(run).last() != Some(&"toolchain")) {
        assert!(Instant::now() < until, "the toolchain phase never showed: {}", env.report("ps"));
        std::thread::yield_now();
    }
    release.write_all(b"continue\n").unwrap();
    let out = child.finish();
    assert!(out.status.success(), "{}", stderr(&out));
    let events = run_events(&out);
    let expected = [
        "prepare",
        "snapshot",
        "base_lookup",
        "start",
        "upload",
        "checkout",
        "toolchain",
        "command",
        "results",
        "cleanup",
    ];
    assert_eq!(events.iter().filter_map(|e| e["phase"].as_str()).collect::<Vec<_>>(), expected);
    assert!(!stdout(&out).contains("offload:phase:"), "{}", stdout(&out));
    assert!(out.stderr.is_empty(), "{}", stderr(&out));
    assert_eq!(phases(&env.report("history")[0]), expected);
}

#[test]
fn a_failed_toolchain_setup_is_reported_before_the_command_runs() {
    let env = Env::new();
    let path = pinned_toolchain(&env, "echo 'no such channel' >&2; exit 1");
    let out = env.run(&[("PATH", &path)], &["echo", "ran"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stdout(&out), "");
    assert_eq!(
        stderr(&out).trim(),
        "offload: cannot copy the worktree into the job: no such channel\ncommand terminated with exit code 1"
    );
    let history = env.report("history");
    assert_eq!(history[0]["outcome"], "error");
    assert!(history[0]["first_output_ms"].is_null());
    assert!(history[0]["attempts"][0]["checkout_ms"].as_u64().is_some());
    assert!(history[0]["attempts"][0]["execution_ms"].is_null());
    assert_eq!(
        phases(&history[0]),
        ["prepare", "snapshot", "base_lookup", "start", "upload", "checkout", "toolchain", "cleanup"]
    );
}

#[test]
fn cancelling_deletes_the_job_and_the_snapshot() {
    let env = Env::new();
    let (mut child, gate) = env.blocked_run();
    let active = env.report("ps");
    assert_eq!(active.as_array().unwrap().len(), 1);
    assert_eq!(phases(&active[0]).last(), Some(&"command"));
    assert_eq!(env.report("history"), json!([]));
    assert_eq!(env.report("usage"), json!([]));
    assert!(Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap().success());
    let status = child.wait().unwrap();
    drop(gate);
    let out = child.wait_with_output().unwrap();
    assert_eq!(status.code(), Some(130), "{}", stderr(&out));
    let deleted = std::fs::read_to_string(env.state().join("deleted")).unwrap();
    assert!(deleted.starts_with("job offload-widget-"), "{deleted}");
    assert_eq!(env.refs(), Vec::<String>::new());

    assert_eq!(env.report("ps"), json!([]));
    let history = env.report("history");
    assert_eq!(history[0]["id"], active[0]["id"]);
    assert_eq!(history[0]["outcome"], "cancelled");
    assert_eq!(history[0]["exit_code"], 130);
    assert_eq!(phases(&history[0]).last(), Some(&"cleanup"));
}

#[test]
fn setup_errors_say_what_is_missing() {
    let env = Env::new();
    env.write_config("");
    let out = env.run(&[], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out).trim(), "offload: ~/.config/offload/config.toml has no registry");

    env.write_config("registry = \"reg.example\"\n");
    std::fs::remove_file(env.repo().join("offload.toml")).unwrap();
    let out = env.run(&[], &["true"]);
    assert_eq!(stderr(&out).trim(), format!("offload: no offload.toml in {}", env.repo().display()));

    env.write("offload.toml", "image = \"base/widget:main\"\n");
    env.git(&env.repo(), &["remote", "remove", "origin"]);
    let out = env.run(&[], &["true"]);
    assert_eq!(stderr(&out).trim(), "offload: the repository has no origin remote, which names the checkout path");

    env.git(&env.repo(), &["remote", "add", "origin", "https://example.com/acme/widget.git"]);
    env.write_config("backend = \"modal\"\n");
    let out = env.run(&[], &["true"]);
    assert_eq!(stderr(&out).trim(), "offload: offload.toml has no [modal] image");
}

#[test]
fn modal_runs_a_command_and_terminates_the_sandbox() {
    let env = Env::modal();
    let out = env.run(&[], &["sh", "-c", "echo hello"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "hello\n");
    assert!(env.modal_log("terminated").starts_with("offload-widget-"), "{}", env.modal_log("terminated"));
    assert_eq!(env.refs(), Vec::<String>::new());
    let creates = env.modal_log("creates");
    assert!(creates.contains("--image widget-toolchain"), "{creates}");
    assert!(creates.contains("--workdir /home/runner/_work/widget/widget"), "{creates}");
    assert!(!creates.contains("--base"), "{creates}");
    assert!(stderr(&out).contains("fake-modal: creating"), "the helper's notices reach the user: {}", stderr(&out));
}

#[test]
fn warm_publishes_a_base_that_later_runs_start_from() {
    let env = Env::modal();
    let warmed = env.git(&env.repo(), &["rev-parse", "HEAD"]);
    let out = env.warm(&[], &["sh", "-c", "mkdir -p target && echo warm > target/marker && echo junk > junk.txt"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(env.modal_dir().join(format!("bases/widget:{warmed}")).exists());
    assert!(stderr(&out).contains("offload: the base of "), "{}", stderr(&out));
    assert_eq!(env.refs(), Vec::<String>::new());

    env.write("c.txt", "three\n");
    env.git(&env.repo(), &["add", "-A"]);
    env.git(&env.repo(), &["commit", "-q", "-m", "next"]);
    let out = env.run(&[], &["sh", "-c", "cat target/marker; ls junk.txt 2>&1; true"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).starts_with("warm\n"), "{}", stdout(&out));
    assert!(stdout(&out).contains("No such file"), "{}", stdout(&out));
    let creates = env.modal_log("creates");
    assert!(creates.lines().last().unwrap().contains("--base im-0"), "{creates}");
    let notice = format!("offload: starting from the base of {}", &warmed[..12]);
    assert!(stderr(&out).contains(&notice), "{}", stderr(&out));
    let history = env.report("history");
    let run = history.as_array().unwrap().iter().find(|row| row["kind"] == "run").unwrap();
    let attempt = &run["attempts"][0];
    assert_eq!(attempt["backend"], "modal");
    assert_eq!(attempt["worker"], "sb-fake");
    assert_eq!(attempt["warm_base"], "im-0");
    assert!(attempt["cache_restore_ms"].is_null());
    let warm = history.as_array().unwrap().iter().find(|row| row["kind"] == "warm").unwrap();
    assert_eq!(warm["destination"], "modal");
    assert_eq!(warm["outcome"], "succeeded");
    assert_eq!(
        phases(warm),
        ["prepare", "snapshot", "base_lookup", "start", "upload", "checkout", "command", "publish", "cleanup"]
    );
    let usage = env.report("usage");
    assert_eq!(usage[0]["kind"], "run");
    assert_eq!(usage[1]["kind"], "warm");
    assert_eq!(usage[1]["duration_ms"], warm["duration_ms"]);
}

#[test]
fn warm_refuses_a_worktree_with_changes() {
    let env = Env::modal();
    env.write("untracked.txt", "u\n");
    let out = env.warm(&[], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out).trim(), "offload: warm builds a commit as it is; the worktree has changes");
    assert_eq!(env.modal_log("calls"), "");
}

#[test]
fn named_kubernetes_uses_trusted_placement_and_fleet_includes_idle_destinations() {
    let env = Env::new();
    let fleet = format!(
        "{}[destinations.build.kubernetes]\nregistry = 'fleet.example'\nkubeconfig = '/etc/example/kubeconfig'\n\
         context = 'build-context'\nnamespace = 'builders'\n\
         [destinations.build.kubernetes.placement]\nnode_selector = {{pool = 'trusted', 'kubernetes.io/arch' = 'arm64'}}\n\
         [destinations.idle.modal]\n",
        env.allow("build")
    );
    env.write_config(&fleet);
    assert_eq!(
        env.report_with_config("fleet", "cfg"),
        json!([
            {"destination": "build", "active": 0, "completed": 0, "queued": 0, "occupied": 0, "unconfirmed": []},
            {"destination": "idle", "active": 0, "completed": 0, "queued": 0, "occupied": 0, "unconfirmed": []},
        ])
    );
    env.write(
        "offload.toml",
        "image = 'base/widget:main'\narch = ['amd64', 'arm64']\n[placement]\nnode_selector = {pool = 'other'}\n",
    );
    let incompatible = env.run_with(&["--destination", "build", "--arch", "amd64"], &["true"]);
    assert!(stderr(&incompatible).contains("requires arm64"), "{}", stderr(&incompatible));
    assert_eq!(env.calls("create"), 0);

    let out = env.run_with(&["--destination", "build", "--arch", "aarch64"], &["sh", "-c", "echo ran"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "ran\n");
    assert_eq!(env.calls("create"), 1);
    let opts = std::fs::read_to_string(env.state().join("options")).unwrap();
    assert!(opts.lines().all(|l| l == "--kubeconfig /etc/example/kubeconfig --context build-context -n builders"));
    let spec: Value = serde_json::from_slice(&std::fs::read(env.state().join("job.json")).unwrap()).unwrap();
    let pod = &spec["spec"]["template"]["spec"];
    assert_eq!(
        pod["nodeSelector"],
        json!({"pool": "trusted", "kubernetes.io/os": "linux", "kubernetes.io/arch": "arm64"})
    );
    assert_eq!(pod["containers"][0]["image"], "fleet.example/base/widget:main");
    assert_eq!(
        env.report_with_config("fleet", "cfg"),
        json!([
            {"destination": "build", "active": 0, "completed": 2, "queued": 0, "occupied": 0, "unconfirmed": []},
            {"destination": "idle", "active": 0, "completed": 0, "queued": 0, "occupied": 0, "unconfirmed": []},
        ])
    );
    env.write_config("[destinations.idle.modal]\n");
    assert_eq!(
        env.report_with_config("fleet", "cfg")[0],
        json!({"destination": "build", "active": 0, "completed": 2,
        "queued": 0, "occupied": 0, "unconfirmed": []})
    );
    assert_eq!(env.modal_log("calls"), "");
    assert_eq!(env.ssh_calls(), 0);
}

#[test]
fn limits_reject_oversized_requests_before_remote_work() {
    let env = Env::new();
    let config = env.limited_config("kubernetes");
    env.write_config(&config);
    for (resource, expected) in [
        ("cpu = 5", "limits.max_cpu"),
        ("memory = '7Gi'", "limits.max_memory_mib"),
        ("ephemeral_storage = '11Gi'", "limits.max_ephemeral_storage_mib"),
        ("cargo_jobs = 5", "limits.max_cargo_jobs"),
        ("timeout = 3601", "limits.max_timeout_secs"),
        ("memory = '18446744073709551615Gi'", "resources.memory"),
    ] {
        env.write("offload.toml", &format!("image = 'base/widget:main'\n[resources]\n{resource}\n"));
        let out = env.limited("run", &[], &["true"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains(expected), "{resource}: {}", stderr(&out));
    }
    env.write_config(&config.replace("max_concurrent = 1", "max_concurrent = 0"));
    let out = env.limited("run", &[], &["true"]).output().unwrap();
    assert!(stderr(&out).contains("limits must be finite and positive"), "{}", stderr(&out));
    assert!(!env.state().join("calls").exists());
}

#[test]
fn modal_checks_burst_cpu_for_run_and_warm_and_fails_closed_without_state() {
    let env = Env::modal();
    let config = env.limited_config("modal");
    env.write_config(&config.replace("max_cpu = 4", "max_cpu = 3"));
    for sub in ["run", "warm"] {
        let out = env.limited(sub, &[], &["true"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains("limits.max_cpu: 4 > 3"), "{}", stderr(&out));
    }
    env.write_config(&config);
    std::fs::set_permissions(env.database().parent().unwrap(), std::fs::Permissions::from_mode(0o755)).unwrap();
    for sub in ["run", "warm"] {
        let out = env.limited(sub, &[], &["true"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains("limits require a working local ledger"), "{}", stderr(&out));
    }
    assert_eq!(env.modal_log("calls"), "");
}

fn await_local_queue(mut cmd: Command) -> Child {
    let mut child = cmd.stderr(Stdio::piped()).spawn().unwrap();
    let mut reader = BufReader::new(child.stderr.as_mut().unwrap());
    let mut line = String::new();
    let mut diagnostics = String::new();
    while reader.read_line(&mut line).unwrap() > 0 {
        if line.contains("waiting for a local slot") {
            return child;
        }
        diagnostics.push_str(&line);
        line.clear();
    }
    let status = child.wait().unwrap();
    panic!("client did not queue ({status}): {diagnostics}");
}

#[test]
fn explicit_modal_run_and_warm_share_a_slot_until_termination_is_confirmed() {
    let env = Env::modal();
    env.write_config(&env.limited_config("modal"));
    let termination = env.fifo("termination");
    let (first, gate) =
        env.blocked_run_with(&["--destination", "build"], &[("FAKE_TERMINATE_GATE", termination.to_str().unwrap())]);
    let warm = await_local_queue(env.limited("warm", &[], &["true"]));
    let mut cancelled = await_local_queue(env.limited("run", &[], &["false"]));
    let fleet = env.report("fleet");
    assert_eq!(fleet[0]["occupied"], 1);
    assert_eq!(fleet[0]["queued"], 2);
    let ps = env.report("ps");
    let occupied = ps.as_array().unwrap().iter().find(|row| row["reservation"] == "occupied").unwrap();
    let warm_row = ps.as_array().unwrap().iter().find(|row| row["kind"] == "warm").unwrap();
    assert_eq!(warm_row["reservation"], "queued");
    assert_eq!(phases(warm_row).last(), Some(&"queued"));
    let out = env.cli().args(["recover", "--confirm-stopped", occupied["id"].as_str().unwrap()]).output().unwrap();
    assert!(!out.status.success());

    assert!(Command::new("kill").args(["-TERM", &cancelled.id().to_string()]).status().unwrap().success());
    assert_eq!(cancelled.wait().unwrap().code(), Some(130));
    assert_eq!(env.report("fleet")[0]["queued"], 1);
    drop(gate);

    let waiting_until = Instant::now() + Duration::from_secs(5);
    while !env.modal_dir().join("terminating").exists() {
        assert!(Instant::now() < waiting_until, "{}", env.modal_log("calls"));
        std::thread::yield_now();
    }
    let finish_termination = OpenOptions::new().write(true).open(termination).unwrap();
    let fleet = env.report("fleet");
    assert_eq!(fleet[0]["occupied"], 1);
    assert_eq!(fleet[0]["queued"], 1);
    let calls = env.modal_log("calls");
    assert_eq!(calls.lines().filter(|l| l.starts_with("base-get ")).count(), 1, "{calls}");
    assert_eq!(env.modal_log("creates").lines().count(), 1);

    drop(finish_termination);
    for child in [first, warm] {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
    }
    assert_eq!(env.modal_log("creates").lines().count(), 2);
    assert_eq!(env.modal_log("terminated"), "sb-fake\nsb-fake\n");
    assert_eq!(env.report("fleet")[0]["occupied"], 0);
}

#[test]
fn a_queued_warm_refuses_worktree_changes_before_contacting_modal() {
    let env = Env::modal();
    env.write_config(&env.limited_config("modal"));
    let (first, gate) = env.blocked_run_with(&["--destination", "build"], &[]);
    let warm = await_local_queue(env.limited("warm", &[], &["true"]));
    env.write("a.txt", "changed after warm queued\n");
    drop(gate);
    assert!(first.wait_with_output().unwrap().status.success());
    let out = warm.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("HEAD or the worktree changed"), "{}", stderr(&out));
    assert_eq!(env.modal_log("creates").lines().count(), 1);
    assert_eq!(env.report("fleet")[0]["occupied"], 0);
    assert!(env.refs().is_empty());
}

#[test]
fn modal_termination_failure_is_not_a_release() {
    let env = Env::modal();
    env.write_config(&env.limited_config("modal"));
    let out = env.limited("warm", &[("FAKE_TERMINATE_FAIL", "1")], &["true"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("cannot confirm sandbox termination"), "{}", stderr(&out));
    let fleet = env.report("fleet");
    assert_eq!(fleet[0]["occupied"], 1);
    assert_eq!(fleet[0]["unconfirmed"].as_array().unwrap().len(), 1);
    assert_eq!(env.modal_log("terminated"), "");
}

#[test]
fn an_acknowledged_kube_delete_without_pod_removal_keeps_the_slot() {
    let env = Env::new();
    env.write_config(&env.limited_config("kubernetes"));
    let out = env.limited("run", &[("FAKE_PODS_REMAIN", "1")], &["true"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("cannot confirm removal"), "{}", stderr(&out));
    let deleted = std::fs::read_to_string(env.state().join("deleted")).unwrap();
    assert!(deleted.contains("--cascade=foreground --wait=true"), "{deleted}");
    let fleet = env.report("fleet");
    assert_eq!(fleet[0]["occupied"], 1);
    assert_eq!(fleet[0]["unconfirmed"].as_array().unwrap().len(), 1);
}

#[test]
fn uncertain_creation_survives_history_retention_and_requires_explicit_recovery() {
    let env = Env::new();
    env.write_config(&env.limited_config("kubernetes"));
    let lost = env.limited("run", &[("FAKE_CREATE_LOST", "1")], &["true"]).output().unwrap();
    assert_eq!(lost.status.code(), Some(1));
    assert!(stderr(&lost).contains("remote creation was not acknowledged"), "{}", stderr(&lost));
    assert_eq!(env.calls("delete"), 0);
    let db = rusqlite::Connection::open(env.database()).unwrap();
    db.execute("UPDATE runs SET finished_at_ms = 0", []).unwrap();
    assert_eq!(env.report("history"), json!([]));
    let fleet = env.report("fleet");
    assert_eq!(fleet[0]["occupied"], 1);
    let uncertain = &fleet[0]["unconfirmed"][0];
    let remote_job = std::fs::read_to_string(env.state().join("job")).unwrap();
    assert_eq!(uncertain["job"], remote_job.trim());
    let id = uncertain["run_id"].as_str().unwrap();
    let next = await_local_queue(env.limited("run", &[], &["true"]));
    assert_eq!(env.calls("create"), 1);
    assert!(!env.cli().args(["recover", id]).output().unwrap().status.success());
    std::fs::write(env.state().join("deleted_confirmed"), "").unwrap();
    let recovered = env.cli().args(["recover", "--confirm-stopped", id]).output().unwrap();
    assert!(recovered.status.success(), "{}", stderr(&recovered));
    let out = next.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(env.calls("create"), 2);
    assert_eq!(env.report("fleet")[0]["occupied"], 0);
}

#[test]
fn a_dead_client_does_not_free_a_slot_with_a_remote_job() {
    let env = Env::new();
    env.write_config(&env.limited_config("kubernetes"));
    let (mut child, gate) = env.blocked_run_with(&["--destination", "build"], &[]);
    let ps = env.report("ps");
    child.kill().unwrap();
    assert!(!child.wait().unwrap().success());
    drop(gate);
    assert_eq!(env.report("ps"), json!([]));
    let fleet = env.report("fleet");
    assert_eq!(fleet[0]["active"], 0);
    assert_eq!(fleet[0]["occupied"], 1);
    assert_eq!(fleet[0]["unconfirmed"][0]["run_id"], ps[0]["id"]);
}

#[test]
fn runtime_deadline_includes_pending_kubernetes_and_cleanup_can_release_it() {
    let env = Env::new();
    env.write_config(&env.limited_config("kubernetes"));
    env.write("offload.toml", "image = 'base/widget:main'\n[resources]\ntimeout = 2\n");
    let out = env.limited("run", &[("FAKE_PENDING_POLLS", "100")], &["true"]).output().unwrap();
    assert_eq!(out.status.code(), Some(124), "{}", stderr(&out));
    assert_eq!(env.calls("create"), 1);
    assert_eq!(env.calls("exec"), 0);
    assert_eq!(env.calls("delete"), 1);
    assert_eq!(env.report("history")[0]["outcome"], "timed_out");
    assert_eq!(env.report("fleet")[0]["occupied"], 0);
}

#[test]
fn limited_ssh_confirms_normal_cleanup_but_a_client_deadline_is_not_a_remote_stop() {
    let env = Env::new();
    env.write_config(&env.limited_config("ssh"));
    let platform = [("FAKE_SSH_PLATFORM", "Linux x86_64")];
    let out = env.limited("run", &platform, &["sh", "-c", "exit 7"]).output().unwrap();
    assert_eq!(out.status.code(), Some(7), "{}", stderr(&out));
    assert!(env.ssh_jobs().is_empty());
    assert_eq!(env.report("fleet")[0]["occupied"], 0);

    env.write("offload.toml", "[resources]\ntimeout = 2\n");
    let (child, gate) = env.blocked_run_with(&["--destination", "build"], &platform);
    let out = child.wait_with_output().unwrap();
    drop(gate);
    assert_eq!(out.status.code(), Some(124), "{}", stderr(&out));
    assert!(stderr(&out).contains("cannot confirm SSH job cleanup"), "{}", stderr(&out));
    let fleet = env.report("fleet");
    assert_eq!(fleet[0]["occupied"], 1);
    assert_eq!(env.ssh_jobs(), [fleet[0]["unconfirmed"][0]["job"].as_str().unwrap()]);
}

#[test]
fn a_version_one_ledger_preserves_history_when_limits_are_enabled() {
    let env = Env::new();
    assert!(env.run(&[], &["true"]).status.success());
    let mut original = env.report("history");
    original[0]["attempts"] = json!([]);
    original[0]["first_output_ms"] = Value::Null;
    let db = rusqlite::Connection::open(env.database()).unwrap();
    db.execute_batch(
        "DROP TABLE attempts; ALTER TABLE runs DROP COLUMN first_output_ms;
         DROP TABLE observations; DROP TABLE reservations; PRAGMA user_version = 1;",
    )
    .unwrap();
    env.write_config(&env.limited_config("kubernetes"));
    let out = env.limited("run", &[], &["true"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let history = env.report("history");
    assert_eq!(history[1], original[0]);
    assert_eq!(env.report("fleet")[0]["occupied"], 0);
}

struct PendingRun(Option<Child>);

impl PendingRun {
    fn start(env: &Env, gate: &Path, first_poll_gate: &Path) -> Self {
        let envs = [
            ("FAKE_PENDING_GATE", gate.to_str().unwrap()),
            ("FAKE_FIRST_POLL_GATE", first_poll_gate.to_str().unwrap()),
        ];
        Self(Some(env.limited("run", &envs, &["true"]).stderr(Stdio::piped()).spawn().unwrap()))
    }

    fn finish(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for PendingRun {
    fn drop(&mut self) {
        let Some(child) = self.0.as_mut() else { return };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        // SAFETY: this is the PID of our own unreaped child, not a process group.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::yield_now();
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn await_polls(env: &Env, count: u32) {
    let path = env.state().join("polls");
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        if std::fs::read_to_string(&path).is_ok_and(|s| s.trim().parse::<u32>().is_ok_and(|n| n >= count)) {
            return;
        }
        assert!(Instant::now() < until, "expected {count} fake Kubernetes readiness polls");
        std::thread::yield_now();
    }
}

fn release_gate(gate: &Path) {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        match OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(gate) {
            Ok(_) => return,
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) && Instant::now() < until => std::thread::yield_now(),
            Err(e) => panic!("cannot release the fake backend gate: {e}"),
        }
    }
}

fn await_observation(env: &Env, id: &Value, stage: &str, destination: &str) -> Value {
    await_policy_observation(env, id, |o| o["stage"] == stage && o["destination"] == destination)
}

fn await_policy_observation(env: &Env, id: &Value, matches: impl Fn(&Value) -> bool) -> Value {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let explanation = env.explain(id);
        if explanation["observations"].as_array().unwrap().iter().any(&matches) {
            return explanation;
        }
        assert!(explanation["finished_at_ms"].is_null() && Instant::now() < until, "{explanation}");
    }
}

#[test]
fn ordered_policy_respects_platform_authorization_resources_and_explicit_routing() {
    let env = Env::new();
    env.write("offload.toml", "image = 'base/widget:main'\n[resources]\ncpu = 2\n");
    env.write_config(&format!(
        "{}{}[destinations.private.ssh]\nhost = 'private'\nos = 'linux'\narch = 'amd64'\n\
         {}[destinations.mac.ssh]\nhost = 'mac'\nos = 'macos'\narch = 'amd64'\n\
         {}[destinations.arm.ssh]\nhost = 'arm'\nos = 'linux'\narch = 'arm64'\n\
         {}[destinations.no-image.modal]\n{}\
         [policy]\norder = [{{ destination = 'private' }}, {{ destination = 'mac' }}, {{ destination = 'arm' }},\
          {{ destination = 'no-image' }}, {{ destination = 'small' }}, {{ destination = 'backup' }}, {{ destination = 'build' }}]\n",
        env.limited_config("kubernetes"), env.policy_fallback(), env.allow("mac"), env.allow("arm"), env.allow("no-image"),
        env.limited_config("ssh").replace("destinations.build", "destinations.small").replace("max_cpu = 4", "max_cpu = 1"),
    ));
    let out = env.run(&[], &["true"]);
    assert!(!out.status.success() && stderr(&out).contains("requires --destination"));
    let out = env.limited("run", &[], &["true"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let history = env.report("history");
    let observed = env.explain(&history[0]["id"]);
    assert_eq!(observed["destination"], "build");
    assert_eq!(observed["policy_mode"], "observe");
    let result = &observed["observations"][0];
    assert_eq!(result["stage"], "run");
    assert_eq!(result["decision"], "recommended");
    assert_eq!(result["destination"], "backup");
    assert_eq!(
        result["excluded"],
        json!({
            "private": "repo_not_allowed", "mac": "os_mismatch", "arm": "platform_mismatch",
            "no-image": "backend_requirements", "small": "resource_limits",
        })
    );
    assert_eq!(env.calls("create"), 1);
    assert_eq!(env.ssh_calls(), 0);
    assert_eq!(env.modal_log("calls"), "");

    let config = env.dir.join("cfg/offload/config.toml");
    let config = std::fs::read_to_string(config).unwrap().replace("[policy]", "[policy]\nautomatic = true");
    env.write_config(&config);
    let out = env
        .command_with(
            "run",
            &["--os", "linux", "--arch", "amd64"],
            &[("FAKE_SSH_PLATFORM", "Linux x86_64")],
            &["echo", "routed"],
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "routed\n");
    let routed = env.explain(&env.report("history")[0]["id"]);
    assert_eq!(routed["policy_mode"], "automatic");
    assert_eq!(routed["destination"], "backup");
    assert_eq!(routed["observations"][0]["action"], "selected");
    assert_eq!(routed["observations"][0]["excluded"], result["excluded"]);
    assert_eq!(env.calls("create"), 1);
    assert_eq!(env.modal_log("calls"), "");
}

#[test]
fn explain_shows_a_queued_runs_fallback_without_admitting_it_elsewhere() {
    let env = Env::modal();
    env.write_config(&format!(
        "{}{}[policy]\norder = [{{ destination = 'build' }}, {{ destination = 'backup' }}]\n",
        env.limited_config("modal"),
        env.policy_fallback(),
    ));
    let (holder, gate) = env.blocked_run_with(&["--destination", "build"], &[]);
    let queued = await_local_queue(env.limited("run", &[], &["true"]));
    let ps = env.report("ps");
    let id = &ps.as_array().unwrap().iter().find(|r| r["reservation"] == "queued").unwrap()["id"];
    let live = await_observation(&env, id, "local_queue", "backup");
    assert_eq!(live["destination"], "build");
    assert!(live["finished_at_ms"].is_null());
    assert_eq!(live["observations"][1]["excluded"], json!({"build": "local_slots_unavailable"}));
    assert_eq!(env.modal_log("creates").lines().count(), 1);
    assert_eq!(env.ssh_calls(), 0);
    drop(gate);
    assert!(holder.wait_with_output().unwrap().status.success());
    let out = queued.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let completed = env.explain(id);
    assert!(!completed["finished_at_ms"].is_null());
    assert_eq!(completed["observations"], live["observations"]);
    assert_eq!(env.modal_log("creates").lines().count(), 2);
    assert_eq!(env.ssh_calls(), 0);
}

#[test]
fn a_pending_kubernetes_run_passes_the_ordered_wait_threshold_without_rerouting() {
    let env = Env::new();
    env.write_config(&format!(
        "{}{}[policy]\nautomatic = true\norder = [{{ destination = 'build', max_wait_secs = 1 }}, {{ destination = 'backup' }}]\n",
        env.limited_config("kubernetes"),
        env.policy_fallback(),
    ));
    let gate = env.dir.join("schedule");
    let first_poll_gate = env.fifo("first-poll");
    File::create(env.state().join("assigned")).unwrap();
    let child = PendingRun::start(&env, &gate, &first_poll_gate);
    await_polls(&env, 1);
    let ps = env.report("ps");
    let id = &ps[0]["id"];

    // A real SQLite reader allows policy to read slots but keeps its first observation from committing.
    let mut db = rusqlite::Connection::open(env.database()).unwrap();
    let reader = db.transaction().unwrap();
    let count: u32 = reader.query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 1);
    let writer = rusqlite::Connection::open(env.database()).unwrap();
    writer.busy_timeout(Duration::ZERO).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE; UPDATE runs SET exit_code = 99;").unwrap();
    let error = writer.execute_batch("COMMIT").unwrap_err();
    assert_eq!(error.sqlite_error_code(), Some(rusqlite::ErrorCode::DatabaseBusy));
    writer.execute_batch("ROLLBACK").unwrap();

    release_gate(&first_poll_gate);
    await_polls(&env, 3);
    reader.commit().unwrap();
    let live = await_observation(&env, id, "kubernetes_pending", "backup");
    let obs = live["observations"].as_array().unwrap();
    assert!(
        obs.iter().any(|o| {
            o["stage"] == "kubernetes_pending"
                && o["destination"] == "build"
                && o["elapsed_wait_ms"].as_i64().is_some_and(|ms| ms < 1000)
        }),
        "{live}"
    );
    assert_eq!(obs[0]["destination"], "build");
    assert_eq!(obs.last().unwrap()["excluded"], json!({"build": "wait_threshold_reached"}));
    assert!(obs.last().unwrap()["elapsed_wait_ms"].as_i64().unwrap() >= 1000);
    assert_eq!(env.calls("create"), 1);
    assert_eq!(env.calls("delete"), 0);
    assert_eq!(env.ssh_calls(), 0);
    File::create(gate).unwrap();
    let out = child.finish();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(env.calls("create"), 1);
    assert_eq!(env.calls("delete"), 1);
    assert_eq!(env.ssh_calls(), 0);
}

#[test]
fn a_report_waits_out_a_slow_commit_by_another_client() {
    let env = Env::new();
    env.report("ps");
    let mut db = rusqlite::Connection::open(env.database()).unwrap();
    let commit = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive).unwrap();
    let report = env.cli().arg("ps").stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let (done, finished) = mpsc::channel();
    let waiter = std::thread::spawn(move || done.send(report.wait_with_output().unwrap()).unwrap());
    let early = finished.recv_timeout(Duration::from_secs(4));
    assert!(early.is_err(), "gave up during the commit: {}", stderr(&early.unwrap()));
    commit.commit().unwrap();
    let out = finished.recv().unwrap();
    waiter.join().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn automatic_routing_waits_on_a_full_local_slot_before_falling_back() {
    let env = Env::modal();
    env.write_config(&env.automatic_order("modal", 1));
    let (holder, gate) = env.blocked_run_with(&["--destination", "build"], &[]);
    let holder_id = env.report("ps")[0]["id"].clone();
    let mut cmd = env.command("run", &[("FAKE_SSH_PLATFORM", "Linux x86_64")], &["cat", "a.txt"]);
    cmd.stdout(Stdio::piped());
    let queued = PendingRun(Some(await_local_queue(cmd)));
    env.write("a.txt", "edited while queued\n");
    let active = env.report("ps");
    let id = &active.as_array().unwrap().iter().find(|r| r["id"] != holder_id).unwrap()["id"];
    await_observation(&env, id, "local_queue", "backup");
    let out = queued.finish();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "one\n");
    let explanation = env.explain(id);
    let observations = explanation["observations"].as_array().unwrap();
    assert_eq!(explanation["destination"], "backup");
    assert_eq!(observations[0]["destination"], "build");
    let switch = observations.last().unwrap();
    assert_eq!(switch["action"], "switched");
    assert_eq!(switch["from_destination"], "build");
    assert_eq!(switch["excluded"], json!({"build": "wait_threshold_reached"}));
    assert!(switch["elapsed_wait_ms"].as_u64().unwrap() >= 1000);
    assert!(env.report("fleet").as_array().unwrap().iter().all(|row| row["queued"] == 0));
    assert_eq!(env.modal_log("creates").lines().count(), 1);
    drop(gate);
    assert!(holder.wait_with_output().unwrap().status.success());
}

#[test]
fn automatic_routing_takes_the_slot_if_it_frees_before_the_deadline() {
    let env = Env::modal();
    env.write_config(&env.automatic_order("modal", 30));
    let (holder, gate) = env.blocked_run_with(&["--destination", "build"], &[]);
    let queued = await_local_queue(env.command("run", &[], &["true"]));
    let ps = env.report("ps");
    let id = &ps.as_array().unwrap().iter().find(|r| r["reservation"] == "queued").unwrap()["id"];
    let explanation = await_observation(&env, id, "local_queue", "build");
    assert_eq!(explanation["observations"][1]["action"], "keep_waiting");
    assert_eq!(env.modal_log("creates").lines().count(), 1);
    drop(gate);
    assert!(holder.wait_with_output().unwrap().status.success());
    let out = queued.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(env.explain(id)["destination"], "build");
    assert_eq!(env.modal_log("creates").lines().count(), 2);
    assert_eq!(env.ssh_calls(), 0);
}

#[test]
fn automatic_routing_confirms_unlimited_kubernetes_withdrawal_before_using_modal() {
    let env = Env::modal();
    let head = env.git(&env.repo(), &["rev-parse", "HEAD"]);
    env.write_config(&format!(
        "{}[destinations.build.kubernetes]\nregistry = 'fleet.example'\n{}[destinations.cloud.modal]\n\
         [policy]\nautomatic = true\norder = [{{destination = 'build', max_wait_secs = 0}}, {{destination = 'cloud'}}]\n",
        env.allow("build"), env.allow("cloud"),
    ));
    let poll = env.fifo("first-poll");
    let delete = env.fifo("confirm-delete");
    let child = PendingRun(Some(
        env.command_with(
            "run",
            &["--json"],
            &[
                ("FAKE_PENDING_POLLS", "100"),
                ("FAKE_FIRST_POLL_GATE", poll.to_str().unwrap()),
                ("FAKE_DELETE_GATE", delete.to_str().unwrap()),
            ],
            &["cat", "a.txt"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap(),
    ));
    await_polls(&env, 1);
    let id = &env.report("ps")[0]["id"];
    env.write("a.txt", "edited during Kubernetes wait\n");
    env.git(&env.repo(), &["add", "a.txt"]);
    env.git(&env.repo(), &["commit", "-qm", "new head"]);
    release_gate(&poll);
    let explanation = await_observation(&env, id, "kubernetes_pending", "cloud");
    assert_eq!(explanation["observations"].as_array().unwrap().last().unwrap()["action"], "switch_requested");
    assert_eq!(explanation["destination"], "build");
    assert_eq!(env.modal_log("calls"), "");
    release_gate(&delete);
    let out = child.finish();
    assert!(out.status.success(), "{}", stderr(&out));
    let events = run_events(&out);
    assert_eq!(events[0]["run_id"], *id);
    assert_eq!(events.iter().filter_map(|e| e["destination"].as_str()).collect::<Vec<_>>(), ["build", "cloud"]);
    assert_eq!(events.iter().filter(|e| e["stream"] == "stdout").flat_map(event_bytes).collect::<Vec<_>>(), b"one\n");
    assert!(
        env.modal_log("calls")
            .lines()
            .any(|line| line.starts_with("base-get ") && line.split_whitespace().nth(2) == Some(head.as_str()))
    );
    assert_eq!(env.calls("exec"), 0);
    assert_eq!(env.calls("delete"), 1);
    assert!(env.state().join("deleted_confirmed").exists());
    assert_eq!(env.explain(id)["destination"], "cloud");
    assert!(env.refs().is_empty());
}

#[test]
fn automatic_routing_fails_closed_when_kubernetes_withdrawal_cannot_be_confirmed() {
    for limited in [false, true] {
        let env = Env::new();
        let config = env.automatic_order("kubernetes", 0);
        let config = if limited {
            config
        } else {
            let (limits, rest) = config.split_once("[destinations.build.limits]").unwrap();
            format!("{limits}[destinations.backup]{}", rest.split_once("[destinations.backup]").unwrap().1)
        };
        env.write_config(&config);
        let out = env.run(&[("FAKE_PENDING_POLLS", "100"), ("FAKE_PODS_REMAIN", "1")], &["true"]);
        assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
        assert!(
            stderr(&out).contains("not switching destinations") && stderr(&out).contains("cannot confirm removal"),
            "{}",
            stderr(&out)
        );
        assert_eq!(env.calls("delete"), 1);
        assert_eq!(env.calls("exec"), 0);
        assert_eq!(env.ssh_calls(), 0);
        let explanation = env.explain(&env.report("history")[0]["id"]);
        assert_eq!(explanation["destination"], "build");
        assert_eq!(explanation["observations"].as_array().unwrap().last().unwrap()["action"], "withdrawal_unconfirmed");
        assert_eq!(env.report("fleet")[0]["occupied"], i32::from(limited));
    }
}

#[test]
fn automatic_routing_does_not_fall_back_after_an_unacknowledged_create() {
    let env = Env::new();
    env.write_config(&env.automatic_order("kubernetes", 0));
    let out = env.run(&[("FAKE_CREATE_LOST", "1")], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("remote creation was not acknowledged"), "{}", stderr(&out));
    assert_eq!(env.calls("delete"), 0);
    assert_eq!(env.ssh_calls(), 0);
    assert_eq!(env.report("fleet")[0]["unconfirmed"].as_array().unwrap().len(), 1);
    let explanation = env.explain(&env.report("history")[0]["id"]);
    assert_eq!(explanation["destination"], "build");
    assert_eq!(explanation["observations"].as_array().unwrap().len(), 1);
}

#[test]
fn external_routing_reconsiders_pending_but_cannot_cycle() {
    let env = Env::new();
    let program = env.policy_program(
        r#"
        IFS= read -r req || exit 4
        case "$req" in
          *'"stage":"run","elapsed_wait_ms":0,"destination":null'*) choice=build ;;
          *'"destination":"build","candidates"'*)
            if [ ! -f "$0.switch" ]; then
              printf '%s' '{"action":"wait"}'
              exit 0
            fi
            choice=backup ;;
          *'"destination":"backup","candidates"'*) choice=build ;;
          *) exit 5 ;;
        esac
        printf '{"destination":"%s"}\n' "$choice"
    "#,
    );
    env.write_config(&format!(
        "{}{}[destinations.backup.kubernetes]\nregistry = 'backup.example'\n[policy]\nautomatic = true\nprogram = {program:?}\n",
        env.limited_config("kubernetes"), env.allow("backup"),
    ));
    let gate = env.dir.join("ready");
    let child = PendingRun(Some(
        env.command("run", &[("FAKE_PENDING_GATE", gate.to_str().unwrap())], &["echo", "ran"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    await_polls(&env, 1);
    let id = &env.report("ps")[0]["id"];
    let waiting = await_policy_observation(&env, id, |o| {
        o["stage"] == "kubernetes_pending" && o["action"] == "keep_waiting" && o["decision"] == "wait_requested"
    });
    assert_eq!(waiting["destination"], "build");
    assert_eq!(env.calls("create"), 1);
    assert_eq!(env.calls("delete"), 0);
    File::create(program.with_extension("switch")).unwrap();
    await_policy_observation(&env, id, |o| {
        o["action"] == "keep_waiting"
            && o["decision"] == "ineligible_recommendation"
            && o["from_destination"] == "backup"
            && o["excluded"]["build"] == "already_tried"
    });
    assert_eq!(env.calls("create"), 2);
    assert_eq!(env.calls("exec"), 0);
    File::create(gate).unwrap();
    let out = child.finish();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "ran\n");
    assert_eq!(env.calls("create"), 2);
    assert_eq!(env.explain(id)["destination"], "backup");
    assert!(env.report("fleet").as_array().unwrap().iter().all(|row| row["occupied"] == 0));
}

#[test]
fn external_startup_wait_can_select_or_end_without_starting_a_job() {
    for (reply, action, decision) in [
        (r#"{"destination":"build"}"#, "selected", "recommended"),
        (r#"{"destination":null}"#, "no_selection", "abstained"),
        ("not JSON", "no_selection", "invalid_response"),
    ] {
        let env = Env::new();
        let program = env.policy_program(&format!(
            r#"
            IFS= read -r req || exit 4
            case "$req" in
              *'"stage":"run","elapsed_wait_ms":0,"destination":null'*) printf '%s' '{{"action":"wait"}}' ;;
              *'"stage":"run"'*'"destination":null'*) printf '%s' '{reply}' ;;
              *) exit 5 ;;
            esac
            "#,
        ));
        env.write_config(&format!(
            "{}[policy]\nautomatic = true\nprogram = {program:?}\n",
            env.limited_config("kubernetes")
        ));
        let out = env.run(&[], &["true"]);
        let history = env.report("history");
        let explanation = env.explain(&history[0]["id"]);
        let observations = explanation["observations"].as_array().unwrap();
        assert_eq!(observations[0]["decision"], "wait_requested", "{explanation}");
        assert_eq!(observations[0]["action"], "keep_waiting");
        assert!(observations[0]["from_destination"].is_null());
        let end = observations.last().unwrap();
        assert_eq!(end["decision"], decision);
        assert_eq!(end["action"], action);
        assert!(end["elapsed_wait_ms"].as_u64().unwrap() >= 1000);
        assert_eq!(out.status.success(), action == "selected", "{}", stderr(&out));
        assert_eq!(env.calls("create"), usize::from(action == "selected"));
    }
}

#[test]
fn startup_policy_can_wait_with_no_slots_without_reserving_and_can_be_cancelled() {
    for cancel in [false, true] {
        let env = Env::new();
        let fleet = env.limited_config("kubernetes");
        env.write_config(&fleet);
        let (holder, gate) = env.blocked_run_with(&["--destination", "build"], &[]);
        let original_refs = env.refs();
        let program = env.policy_program(
            r#"
            IFS= read -r req || exit 4
            case "$req" in
              *'"candidates":[]'*) printf '%s' '{"action":"wait"}' ;;
              *) printf '%s' '{"destination":"build"}' ;;
            esac
            "#,
        );
        env.write_config(&format!("{fleet}[policy]\nautomatic = true\nprogram = {program:?}\n"));
        let child = PendingRun(Some(
            env.command_with("run", &["--json"], &[], &["true"])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ));
        let until = Instant::now() + Duration::from_secs(8);
        let waiting = loop {
            let ps = env.report("ps");
            if let Some(run) = ps.as_array().unwrap().iter().find(|row| phases(row).last() == Some(&"policy_wait")) {
                break run.clone();
            }
            assert!(Instant::now() < until, "{ps}");
        };
        let id = &waiting["id"];
        assert!(waiting["destination"].is_null());
        assert!(waiting["reservation"].is_null());
        let explanation = env.explain(id);
        assert_eq!(explanation["observations"][0]["decision"], "wait_requested");
        assert_eq!(explanation["observations"][0]["excluded"], json!({"build": "local_slots_unavailable"}));
        assert_eq!(env.calls("create"), 1);
        assert_eq!(env.refs(), original_refs);
        if cancel {
            let pid = child.0.as_ref().unwrap().id().to_string();
            assert!(Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
            let out = child.finish();
            assert_eq!(out.status.code(), Some(130));
            let events = run_events(&out);
            assert_eq!(events[0]["run_id"], *id);
            assert!(events.iter().any(|e| e["phase"] == "policy_wait"));
            assert_eq!(events.last().unwrap()["outcome"], "cancelled");
            assert_eq!(env.report("history")[0]["outcome"], "cancelled");
            assert!(env.explain(id)["destination"].is_null());
            assert_eq!(env.calls("create"), 1);
            drop(gate);
            assert!(holder.wait_with_output().unwrap().status.success());
        } else {
            drop(gate);
            assert!(holder.wait_with_output().unwrap().status.success());
            let out = child.finish();
            assert!(out.status.success(), "{}", stderr(&out));
            let final_decision = env.explain(id)["observations"].as_array().unwrap().last().unwrap().clone();
            assert_eq!(final_decision["destination"], "build");
            assert_eq!(final_decision["action"], "selected");
            assert!(final_decision["elapsed_wait_ms"].as_u64().unwrap() >= 1000);
            assert_eq!(env.calls("create"), 2);
        }
    }
}

#[test]
fn startup_policy_cannot_wait_without_an_authorized_destination() {
    let env = Env::new();
    let program = env.policy_program("printf hit > \"$0.hit\"; printf '%s' '{\"action\":\"wait\"}'");
    env.write_config(&format!(
        "[destinations.private.kubernetes]\nregistry = 'fleet.example'\n[policy]\nautomatic = true\nprogram = {program:?}\n",
    ));
    let out = env.run(&[], &["true"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let history = env.report("history");
    let explanation = env.explain(&history[0]["id"]);
    assert_eq!(explanation["observations"][0]["decision"], "no_eligible_destination");
    assert_eq!(explanation["observations"][0]["excluded"], json!({"private": "repo_not_allowed"}));
    assert!(!program.with_extension("hit").exists());
    assert_eq!(env.calls("create"), 0);
}

#[test]
fn automatic_external_failure_starts_nothing_and_is_explained() {
    let env = Env::new();
    for (reply, decision) in [
        ("{\"destination\":null}", "abstained"),
        ("{\"destination\":\"private\"}", "ineligible_recommendation"),
        ("not JSON", "invalid_response"),
    ] {
        let program = env.policy_program(&format!("IFS= read -r req || exit 4\nprintf '%s' '{reply}'"));
        env.write_config(&format!(
            "{}[destinations.private.ssh]\nhost = 'private'\nos = 'linux'\narch = 'amd64'\n\
             [policy]\nautomatic = true\nprogram = {program:?}\n",
            env.limited_config("kubernetes"),
        ));
        let out = env.run(&[], &["true"]);
        assert!(!out.status.success(), "{}", stderr(&out));
        let explanation = env.explain(&env.report("history")[0]["id"]);
        assert!(explanation["destination"].is_null());
        assert_eq!(explanation["policy_mode"], "automatic");
        assert_eq!(explanation["observations"][0]["action"], "no_selection");
        assert_eq!(explanation["observations"][0]["decision"], decision);
    }
    assert_eq!(env.calls("create"), 0);
    assert_eq!(env.ssh_calls(), 0);
    assert!(env.refs().is_empty());
}

#[test]
fn preemption_retries_the_original_snapshot_on_the_same_destination() {
    let env = Env::new();
    env.write_config(&env.automatic_order("kubernetes", 0));
    let preempt = env.fifo("preempt");
    let retry = env.dir.join("retry-ready");
    let child = PendingRun(Some(
        env.command(
            "run",
            &[
                ("FAKE_PREEMPT_ONCE", "1"),
                ("FAKE_PREEMPT_GATE", preempt.to_str().unwrap()),
                ("FAKE_RETRY_PENDING_GATE", retry.to_str().unwrap()),
            ],
            &["cat", "a.txt"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap(),
    ));
    let until = Instant::now() + Duration::from_secs(8);
    while !env.state().join("preempt_done").exists() {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    env.write("a.txt", "edited after command started\n");
    release_gate(&preempt);
    await_polls(&env, 3);
    assert_eq!(env.calls("create"), 2);
    File::create(retry).unwrap();
    let out = child.finish();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "one\n");
    assert_eq!(env.ssh_calls(), 0);
    let history = env.report("history");
    assert_eq!(history[0]["destination"], "build");
    assert_eq!(phases(&history[0]).iter().filter(|&&phase| phase == "snapshot").count(), 1);
    assert_eq!(env.explain(&history[0]["id"])["observations"].as_array().unwrap().len(), 1);
    assert!(env.refs().is_empty());
}

#[test]
fn a_panicking_pending_test_cancels_and_reaps_its_child() {
    let env = Env::new();
    env.write_config(&env.limited_config("kubernetes"));
    let child = PendingRun::start(&env, &env.dir.join("schedule"), &env.fifo("first-poll"));
    await_polls(&env, 1);
    let pid = child.0.as_ref().unwrap().id() as i32;
    let panic = std::panic::catch_unwind(move || {
        let _guard = child;
        panic!("force unwind while the Kubernetes run is pending");
    });
    assert!(panic.is_err());
    // SAFETY: waitpid is scoped to the test's own child and does not dereference a status pointer.
    assert_eq!(unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
    assert_eq!(env.calls("delete"), 1);
    assert_eq!(env.report("history")[0]["outcome"], "cancelled");
}

#[test]
fn external_policy_gets_only_sanitized_run_and_wait_facts() {
    let env = Env::new();
    let program = env.policy_program(
        r#"
        [ "$#" = 0 ] && [ "$(pwd)" = / ] || exit 4
        [ -z "${HOME+x}${KUBECONFIG+x}${SSH_AUTH_SOCK+x}${POLICY_SECRET+x}${XDG_CONFIG_HOME+x}" ] || exit 5
        IFS= read -r req || exit 6
        case "$req" in
          *'"stage":"run"'*) printf '%s\n' "$req" > "$0.run" ;;
          *'"stage":"kubernetes_pending"'*) printf '%s\n' "$req" > "$0.wait" ;;
          *) exit 7 ;;
        esac
        printf '%s\n' '{"destination":"backup"}'
    "#,
    );
    env.write_config(&format!(
        "{}{}[destinations.private.ssh]\nhost = 'private-host-marker'\nos = 'linux'\narch = 'amd64'\n\
         [policy]\nprogram = {program:?}\n",
        env.limited_config("kubernetes"),
        env.policy_fallback(),
    ));
    env.git(&env.repo(), &["remote", "set-url", "origin", "https://credential-marker@example.com/acme/widget.git"]);
    let out = env
        .limited(
            "run",
            &[
                ("FAKE_PENDING_POLLS", "1"),
                ("POLICY_SECRET", "environment-marker"),
                ("KUBECONFIG", "config-marker"),
                ("SSH_AUTH_SOCK", "socket-marker"),
            ],
            &["sh", "-c", "true", "argument-marker"],
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    for (ext, stage) in [("run", "run"), ("wait", "kubernetes_pending")] {
        let text = std::fs::read_to_string(program.with_extension(ext)).unwrap();
        let query: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            query,
            json!({
                "version": 1, "stage": stage, "elapsed_wait_ms": query["elapsed_wait_ms"], "destination": "build",
                "candidates": [
                    {"destination": "backup", "backend": "ssh", "os": "linux", "arch": ["amd64"]},
                    {"destination": "build", "backend": "kubernetes", "os": "linux", "arch": ["amd64"]},
                ],
            })
        );
        assert!(!text.contains("marker") && !text.contains("insufficient memory"));
    }
    let result = env.explain(&env.report("history")[0]["id"]);
    assert_eq!(result["observations"][0]["destination"], "backup");
    assert_eq!(result["observations"][1]["stage"], "kubernetes_pending");
    assert_eq!(result["observations"][1]["destination"], "backup");
    assert_eq!(env.calls("create"), 1);
    assert_eq!(env.ssh_calls(), 0);
}

#[test]
fn external_policy_results_are_bounded_and_do_not_override_the_explicit_run() {
    let env = Env::new();
    let gate = env.fifo("policy-gate");
    for (body, decision) in [
        ("printf '%s' 'unparseable-marker'", "invalid_response"),
        (r#"printf '%s' '{"destination":"build","reason":"free-text-marker"}'"#, "invalid_response"),
        (r#"printf '%s' '{"destination":"unknown-marker"}'"#, "ineligible_recommendation"),
        (r#"printf '%s' '{"destination":"private"}'"#, "ineligible_recommendation"),
        (r#"printf '%s' '{"destination":null}'"#, "abstained"),
        (r#"printf '%s' '{"action":"wait"}'"#, "wait_requested"),
        (r#"printf '%s' '{"action":"wait","destination":"build"}'"#, "invalid_response"),
        ("echo log-marker >&2; exit 9", "program_failed"),
        ("printf '%17000s' ''", "output_too_large"),
        ("/bin/sh -c 'IFS= read -r line < \"$1\"' sh \"${0%/*}/policy-gate\"", "program_timed_out"),
    ] {
        let program = env.policy_program(&format!("IFS= read -r req || exit 8\n{body}"));
        env.write_config(&format!(
            "{}[destinations.private.ssh]\nhost = 'private'\nos = 'linux'\narch = 'amd64'\n\
             [policy]\nprogram = {program:?}\n",
            env.limited_config("kubernetes"),
        ));
        let start = Instant::now();
        let out = env.limited("run", &[], &["true"]).output().unwrap();
        assert!(start.elapsed() < Duration::from_secs(8), "{decision}");
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(!stderr(&out).contains("marker"));
        let explanation = env.explain(&env.report("history")[0]["id"]);
        let result = &explanation["observations"][0];
        assert_eq!(result["decision"], decision, "{explanation}");
        assert!(result["destination"].is_null());
        assert!(!explanation.to_string().contains("marker"));
    }
    assert_eq!(env.calls("create"), 10);
    assert_eq!(env.ssh_calls(), 0);
    assert!(gate.exists());
}

#[test]
fn untrusted_or_unavailable_policy_is_not_run_and_warm_is_never_observed() {
    let env = Env::modal();
    let program = env.policy_program("printf hit > \"$0.hit\"; printf '%s' '{\"destination\":\"build\"}'");
    let fleet = env.limited_config("modal");
    for (policy, decision) in [
        ("program = './policy with spaces'".to_owned(), "invalid_policy"),
        ("order = [{destination = 'unknown'}]".to_owned(), "invalid_policy"),
        (format!("program = {:?}", env.dir.join("missing")), "program_unavailable"),
    ] {
        env.write_config(&format!("{fleet}[policy]\n{policy}\n"));
        let out = env.limited("run", &[], &["true"]).output().unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        let result = env.explain(&env.report("history")[0]["id"]);
        assert_eq!(result["observations"][0]["decision"], decision);
    }
    env.write_config(&format!("{fleet}[policy]\nautomatic = true\nprogram = {program:?}\n"));
    let out = env.warm(&[], &["true"]);
    assert!(!out.status.success() && stderr(&out).contains("requires --destination"));
    let out = env.limited("warm", &[], &["true"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let explanation = env.explain(&env.report("history")[0]["id"]);
    assert_eq!(explanation["kind"], "warm");
    assert!(explanation["policy_mode"].is_null());
    assert_eq!(explanation["observations"], json!([]));
    env.write_config(&fleet);
    let repo = env.read("offload.toml");
    env.write("offload.toml", &format!("{repo}[policy]\nprogram = {program:?}\n"));
    let out = env.limited("run", &[], &["true"]).output().unwrap();
    assert!(!out.status.success() && stderr(&out).contains("unknown field `policy`"));
    assert!(!program.with_extension("hit").exists());
}

#[test]
fn explain_migrates_a_version_two_ledger_and_rejects_unknown_ids() {
    let env = Env::new();
    assert!(env.run(&[], &["true"]).status.success());
    let mut original = env.report("history");
    original[0]["attempts"] = json!([]);
    original[0]["first_output_ms"] = Value::Null;
    let db = rusqlite::Connection::open(env.database()).unwrap();
    db.execute_batch(
        "DROP TABLE attempts; ALTER TABLE runs DROP COLUMN first_output_ms;
         DROP TABLE observations; PRAGMA user_version = 2;",
    )
    .unwrap();
    let explanation = env.explain(&original[0]["id"]);
    assert_eq!(explanation["destination"], "kubernetes");
    assert_eq!(explanation["observations"], json!([]));
    assert_eq!(env.report("history"), original);
    let out = env.cli().current_dir(&env.dir).args(["explain", "does-not-exist"]).output().unwrap();
    assert!(!out.status.success() && stderr(&out).contains("unknown run"));
}

#[test]
fn a_named_destination_allows_linked_worktrees_but_not_other_clones() {
    let env = Env::new();
    let alias = env.dir.join("git-alias");
    std::os::unix::fs::symlink(env.repo().join(".git"), &alias).unwrap();
    env.write_config(&format!(
        "[destinations.build]\nallow_repos = [{alias:?}]\n[destinations.build.kubernetes]\nregistry = 'fleet.example'\n\
         [destinations.private.kubernetes]\nregistry = 'fleet.example'\n"
    ));
    let linked = env.dir.join("linked worktree");
    env.git(&env.repo(), &["worktree", "add", "--detach", linked.to_str().unwrap()]);
    let out = env
        .command_with("run", &["--destination", "build"], &[], &["cat", "a.txt"])
        .current_dir(&linked)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "one\n");

    let clone = env.dir.join("another-clone");
    env.git(&env.dir, &["clone", "-q", env.repo().to_str().unwrap(), clone.to_str().unwrap()]);
    let origin = env.git(&env.repo(), &["remote", "get-url", "origin"]);
    env.git(&clone, &["remote", "set-url", "origin", &origin]);
    std::fs::write(
        clone.join("offload.toml"),
        format!("image = 'base/widget:main'\n[destinations.build]\nallow_repos = [{:?}]\n", clone.join(".git")),
    )
    .unwrap();
    let out =
        env.command_with("run", &["--destination", "build"], &[], &["true"]).current_dir(&clone).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("is not allowed for destination \"build\""), "{}", stderr(&out));
    let out = env.run_with(&["--destination", "private"], &["true"]);
    assert!(stderr(&out).contains("is not allowed for destination \"private\""), "{}", stderr(&out));

    env.write("offload.toml", "image = 'base/widget:main'\n[destinations.build]\nallow_repos = []\n");
    let out = env.run_with(&["--destination", "build"], &["true"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("unknown field `destinations`"), "{}", stderr(&out));
    assert_eq!(env.calls("create"), 1);
    assert!(env.refs().is_empty());
}

#[test]
fn run_requires_an_explicit_known_destination_in_fleet_mode() {
    let env = Env::new();
    let settings = format!("{}[destinations.build.kubernetes]\nregistry = 'fleet.example'\n", env.allow("build"));
    env.write_config(&settings);
    for (flags, message) in [
        (&[][..], "requires --destination"),
        (&["--destination", "kubernetes"][..], "unknown destination"),
        (&["--destination", "build", "--os", "macos"][..], "--os does not match"),
    ] {
        let out = env.run_with(flags, &["true"]);
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains(message), "{}", stderr(&out));
    }
    env.write_config(&format!("registry = 'legacy.example'\n{settings}"));
    let out = env.run(&[], &["true"]);
    assert!(stderr(&out).contains("cannot be combined with legacy backend settings"), "{}", stderr(&out));
    assert_eq!(env.calls("create"), 0);
}

#[test]
fn named_ssh_selects_the_host_and_checks_os_and_arch_before_upload() {
    let env = Env::new();
    env.write("offload.toml", "arch = ['amd64', 'arm64']\n");
    env.write_config(&format!(
        "{}[destinations.linux-build.ssh]\nhost = 'ssh-linux'\nos = 'linux'\narch = 'amd64'\nenv = {{TARGET = 'linux'}}\n\
         {}[destinations.mac-build.ssh]\nhost = 'ssh-mac'\nos = 'macos'\narch = 'arm64'\nenv = {{TARGET = 'macos'}}\n",
        env.allow("linux-build"), env.allow("mac-build")
    ));
    let out = env.run_with(&["--destination", "mac-build", "--arch", "amd64"], &["true"]);
    assert!(stderr(&out).contains("requires arm64"), "{}", stderr(&out));
    assert_eq!(env.ssh_calls(), 0);
    for platform in ["Linux aarch64", "Darwin x86_64"] {
        let out = env
            .command_with("run", &["--destination", "mac-build"], &[("FAKE_SSH_PLATFORM", platform)], &["true"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains("expected Darwin arm64"), "{}", stderr(&out));
        assert!(!env.ssh_dir().join("home/offload").exists());
        assert!(!env.ssh_dir().join("running").exists());
    }
    for (name, platform, target) in [("linux-build", "Linux x86_64", "linux"), ("mac-build", "Darwin arm64", "macos")] {
        let out = env
            .command_with(
                "run",
                &["--destination", name, "--fetch", "ignored.txt"],
                &[("FAKE_SSH_PLATFORM", platform)],
                &["sh", "-c", "echo \"$TARGET\" > ignored.txt"],
            )
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(env.read("ignored.txt").trim(), target);
        assert!(env.ssh_jobs().is_empty());
        let history = env.report("history");
        let attempt = &history[0]["attempts"][0];
        assert_eq!(attempt["backend"], "ssh");
        assert_eq!(attempt["worker"], format!("ssh-{}", if target == "linux" { "linux" } else { "mac" }));
        assert!(attempt["requested"]["cpu"].is_null());
        assert!(attempt["requested"]["memory_mib"].is_null());
    }
    let hosts = std::fs::read_to_string(env.ssh_dir().join("calls")).unwrap();
    assert_eq!(hosts.lines().collect::<std::collections::BTreeSet<_>>(), ["ssh-linux", "ssh-mac"].into());
    assert_eq!(env.calls("create"), 0);
    assert_eq!(env.modal_log("calls"), "");
}

#[test]
fn named_modal_warm_requires_an_authorized_target_and_keeps_its_base_separate() {
    let env = Env::modal();
    env.write_config(&format!(
        "{}[destinations.cloud.modal]\napp = 'builds'\nenvironment = 'test-builds'\n\
         {}[destinations.other.modal]\napp = 'builds'\nenvironment = 'test-builds'\n\
         [destinations.unapproved.modal]\n\
         {}[destinations.cluster.kubernetes]\nregistry = 'fleet.example'\n",
        env.allow("cloud"),
        env.allow("other"),
        env.allow("cluster")
    ));
    for (flags, message) in [
        (&[][..], "requires --destination"),
        (&["--destination", "cluster"][..], "warm needs the modal backend"),
        (&["--destination", "unapproved"][..], "is not allowed"),
    ] {
        let out = env.command_with("warm", flags, &[], &["true"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains(message), "{}", stderr(&out));
    }
    assert_eq!(env.modal_log("calls"), "");
    assert_eq!(env.calls("create"), 0);
    let out = env
        .command_with(
            "warm",
            &["--destination", "cloud"],
            &[],
            &["sh", "-c", "mkdir -p target && echo warm > target/marker"],
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let opts = env.modal_log("options");
    assert!(opts.lines().all(|l| l == "--app builds --env test-builds"));
    assert!(
        env.report("history")
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["kind"] == "warm" && r["destination"] == "cloud" && r["outcome"] == "succeeded")
    );
    let out = env.run_with(&["--destination", "other"], &["test", "!", "-e", "target/marker"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = env.run_with(&["--destination", "cloud"], &["cat", "target/marker"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "warm\n");
}

#[test]
fn a_named_modal_sandbox_is_not_given_source_if_its_platform_is_wrong() {
    let env = Env::modal();
    env.write_config(&format!("{}[destinations.cloud.modal]\n", env.allow("cloud")));
    let out = env
        .command_with("run", &["--destination", "cloud"], &[("FAKE_MODAL_PLATFORM", "Linux aarch64")], &["true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("expected Linux amd64"), "{}", stderr(&out));
    assert!(!env.modal_dir().join("work").exists());
    assert!(!env.modal_dir().join("running").exists());
    assert!(!env.modal_log("terminated").is_empty());
    assert!(env.refs().is_empty());
}

#[test]
fn a_failing_warm_publishes_nothing() {
    let env = Env::modal();
    let out = env.warm(&[], &["sh", "-c", "exit 2"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(!env.modal_dir().join("bases").exists());
    let images = std::fs::read_dir(env.modal_dir().join("images")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(images, 0);
    let history = env.report("history");
    assert_eq!(history[0]["kind"], "warm");
    assert_eq!(history[0]["outcome"], "command_failed");
    assert_eq!(history[0]["exit_code"], 2);
    assert!(!phases(&history[0]).contains(&"publish"));
}

#[test]
fn warm_needs_the_modal_backend() {
    let env = Env::new();
    let out = env.warm(&[], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out).trim(), "offload: warm needs the modal backend");
}

#[test]
fn macos_can_check_out_a_snapshot_with_an_empty_repo_config() {
    let env = Env::new();
    env.write_config("registry = \"registry.example.com\"\n[ssh.macos]\nhost = \"mac-build\"\n");
    env.write("offload.toml", "");
    let out = env.run_macos(&[], &[], &["git", "status", "--short", "--branch"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out).lines().count(), 1);
    assert!(stdout(&out).starts_with("## HEAD"), "{}", stdout(&out));
}

#[test]
fn a_macos_command_streams_its_output_and_leaves_no_job_directory() {
    let env = Env::macos();
    let out = env.run_macos(&[], &[], &["sh", "-c", "echo hello $CARGO_BUILD_JOBS \"$K\"; echo oops >&2"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "hello 4 it's v\n");
    assert!(stderr(&out).contains("oops"), "{}", stderr(&out));
    assert_eq!(env.ssh_jobs(), Vec::<String>::new());
    assert_eq!(env.refs(), Vec::<String>::new());
    assert_eq!(env.calls("create"), 0, "no Kubernetes call");
    assert_eq!(env.report("history")[0]["destination"], "ssh.macos");
}

#[test]
fn a_macos_wrapper_runs_the_command_and_only_the_command() {
    let env = Env::new();
    env.write_config(
        "registry = \"reg.example\"\n[ssh.macos]\nhost = \"mac-test\"\n\
         wrapper = [\"sh\", \"-c\", 'echo \"wrapped $*\" >> \"$HOME/wrapped\"; exec \"$@\"', \"wrapper\"]\n",
    );
    let out =
        env.run_macos(&["--fetch", "ignored.txt"], &[], &["sh", "-c", "echo \"it's $0\" > ignored.txt; exit 0", "a b"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(env.read("ignored.txt"), "it's a b\n");
    let log = std::fs::read_to_string(env.ssh_dir().join("home/wrapped")).unwrap();
    assert_eq!(log, "wrapped sh -c echo \"it's $0\" > ignored.txt; exit 0 a b\n");
}

#[test]
fn a_failing_macos_command_gives_its_exit_status() {
    let env = Env::macos();
    let out = env.run_macos(&[], &[], &["sh", "-c", "echo before; exit 3"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert_eq!(stdout(&out), "before\n");
    assert_eq!(env.ssh_jobs(), Vec::<String>::new());
}

#[test]
fn macos_fetches_ignored_files_back() {
    let env = Env::macos();
    let out = env.run_macos(&["--fetch", "ignored.txt"], &[], &["sh", "-c", "echo i > ignored.txt"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(env.read("ignored.txt"), "i\n");
}

#[test]
fn macos_changes_are_applied_to_the_worktree() {
    let env = Env::macos();
    env.write("untracked.txt", "u\n");
    let out =
        env.run_macos(&[], &[], &["sh", "-c", "cat untracked.txt; echo formatted > a.txt; echo new > c.txt; rm b.txt"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "u\n");
    assert_eq!(env.read("a.txt"), "formatted\n");
    assert_eq!(env.read("c.txt"), "new\n");
    assert!(!env.repo().join("b.txt").exists());
    assert_eq!(env.refs(), Vec::<String>::new());
    assert_eq!(env.git(&env.repo(), &["log", "--format=%s"]), "init", "HEAD must not move");
}

#[test]
fn macos_refusals_come_before_any_ssh_call() {
    let env = Env::macos();
    let out = env.run_macos(&["--arch", "amd64"], &[], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out).trim(), "offload: --arch applies to Linux jobs");

    env.write_config("registry = \"reg.example\"\n");
    let out = env.run_macos(&[], &[], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(stderr(&out).trim(), "offload: ~/.config/offload/config.toml has no [ssh.macos]");
    assert_eq!(env.ssh_calls(), 0);
}

#[test]
fn an_unreachable_mac_is_named() {
    let env = Env::macos();
    let out = env.run_macos(&[], &[("FAKE_SSH_DOWN", "1")], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out)
            .contains("offload: cannot reach mac-test: ssh: connect to host mac-test port 22: Connection refused"),
        "{}",
        stderr(&out)
    );
    assert_eq!(env.refs(), Vec::<String>::new());
}

#[test]
fn a_lost_ssh_connection_is_reported_without_a_retry() {
    let env = Env::macos();
    let out = env.run_macos(&[], &[("FAKE_SSH_LOST", "1")], &["true"]);
    assert_eq!(out.status.code(), Some(255), "{}", stderr(&out));
    assert!(stderr(&out).contains("offload: connection to the job lost; run the command again"), "{}", stderr(&out));
    assert_eq!(env.ssh_jobs(), Vec::<String>::new());
    assert_eq!(env.refs(), Vec::<String>::new());
}

#[test]
fn cancelling_a_macos_job_kills_its_process_group_and_removes_the_job_directory() {
    let env = Env::macos();
    let script = "sleep 30 & echo $! > started; wait";
    let child = env
        .command_with("run", &["--os", "macos"], &[], &["sh", "-c", script])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let sleeper = loop {
        let pid = env.ssh_jobs().first().and_then(|job| {
            let started = env.ssh_dir().join("home/offload").join(job).join("work/started");
            std::fs::read_to_string(started).ok().filter(|t| t.ends_with('\n'))
        });
        if let Some(pid) = pid {
            break pid.trim().to_string();
        }
        assert!(Instant::now() < deadline, "the command never started");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap().success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    assert_eq!(env.ssh_jobs(), Vec::<String>::new());
    assert_eq!(env.refs(), Vec::<String>::new());
    // A killed process may linger as a zombie until its parent is reaped.
    let alive = || {
        let ps = Command::new("ps").args(["-o", "stat=", "-p", &sleeper]).output().unwrap();
        let stat = String::from_utf8_lossy(&ps.stdout);
        !stat.trim().is_empty() && !stat.trim().starts_with('Z')
    };
    while alive() {
        assert!(Instant::now() < deadline, "the command's process survived the cancel");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test]
async fn a_snapshot_is_a_commit_on_head_that_leaves_the_repository_alone() {
    let env = Env::new();
    env.write("untracked.txt", "u\n");
    env.write("ignored.txt", "i\n");
    env.write("a.txt", "edited\n");
    env.git(&env.repo(), &["add", "b.txt"]);
    let status_before = env.git(&env.repo(), &["status", "--porcelain"]);
    let head = env.git(&env.repo(), &["rev-parse", "HEAD"]);

    let snap = git::snapshot(&env.repo()).await.unwrap();
    let files = env.git(&env.repo(), &["ls-tree", "-r", "--name-only", &snap.commit]);
    assert_eq!(files.lines().collect::<Vec<_>>(), [".gitignore", "a.txt", "b.txt", "offload.toml", "untracked.txt"]);
    assert_eq!(env.git(&env.repo(), &["rev-parse", &format!("{}^", snap.commit)]), head);
    assert_eq!(env.git(&env.repo(), &["show", &format!("{}:a.txt", snap.commit)]), "edited");
    assert_eq!(env.git(&env.repo(), &["status", "--porcelain"]), status_before, "the real index is untouched");
    assert_eq!(env.git(&env.repo(), &["rev-parse", "HEAD"]), head);
    assert!(snap.bundle.metadata().unwrap().len() > 0);
    let bundle = snap.bundle.to_string_lossy().into_owned();
    env.git(&env.repo(), &["bundle", "verify", "-q", &bundle]);
}

#[tokio::test]
async fn a_repository_without_commits_snapshots_as_a_root_commit() {
    let env = Env::new();
    let fresh = env.dir.join("fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    env.git(&fresh, &["init", "-q", "-b", "main"]);
    std::fs::write(fresh.join("f.txt"), "f\n").unwrap();
    let snap = git::snapshot(&fresh).await.unwrap();
    assert_eq!(env.git(&fresh, &["ls-tree", "-r", "--name-only", &snap.commit]), "f.txt");
    assert_eq!(env.git(&fresh, &["rev-list", "--count", &snap.commit]), "1");
}

#[test]
fn kube_port_forwarding_binds_fixed_and_ephemeral_ports_and_emits_json_events() {
    let env = Env::new();
    let out = env.run_with(&["--json", "--port", "3000", "--port", "0:4000"], &["true"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let events: Vec<Value> = stdout(&out).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let ports: Vec<&Value> = events.iter().filter(|e| e["event"] == "port").collect();
    assert_eq!(ports.len(), 2, "{events:?}");
    assert_eq!(ports[0]["local_host"], "127.0.0.1");
    assert_eq!(ports[0]["local_port"], 3000);
    assert_eq!(ports[0]["remote_port"], 3000);
    assert_eq!(ports[1]["local_host"], "127.0.0.1");
    assert_eq!(ports[1]["local_port"], 41001);
    assert_eq!(ports[1]["remote_port"], 4000);
    assert!(stderr(&out).contains("offload: forwarding 127.0.0.1:3000 -> 3000"), "{}", stderr(&out));
    assert!(stderr(&out).contains("offload: forwarding 127.0.0.1:41001 -> 4000"), "{}", stderr(&out));
    let forwards = std::fs::read_to_string(env.state().join("port_forwards")).unwrap_or_default();
    assert!(forwards.contains("--address 127.0.0.1 pod/"), "{forwards}");
    assert!(forwards.contains("3000:3000 0:4000"), "{forwards}");
}

#[test]
fn ssh_port_forwarding_passes_local_tunnels_and_emits_events() {
    let env = Env::macos();
    let out = env.run_macos(&["--json", "--port", "8080:3000", "--port", "0:4000"], &[], &["true"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let events: Vec<Value> = stdout(&out).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let ports: Vec<&Value> = events.iter().filter(|e| e["event"] == "port").collect();
    assert_eq!(ports.len(), 2, "{events:?}");
    assert_eq!(ports[0]["local_port"], 8080);
    assert_eq!(ports[0]["remote_port"], 3000);
    let ephemeral = ports[1]["local_port"].as_u64().unwrap();
    assert!(ephemeral > 0 && ephemeral != 8080, "expected distinct ephemeral port: {ephemeral}");
    assert_eq!(ports[1]["remote_port"], 4000);
    let forwards = std::fs::read_to_string(env.ssh_dir().join("forwards")).unwrap_or_default();
    assert!(forwards.contains("127.0.0.1:8080:127.0.0.1:3000"), "{forwards}");
    assert!(forwards.contains(&format!("127.0.0.1:{ephemeral}:127.0.0.1:4000")), "{forwards}");
}

#[test]
fn modal_port_forwarding_exposes_encrypted_ports_and_bridges_locally() {
    let env = Env::modal();
    let out = env.run_with(&["--json", "--port", "8080:3000", "--port", ":4000"], &["true"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let creates = env.modal_log("creates");
    assert!(creates.contains("--port 3000 --port 4000"), "{creates}");
    let forwards = env.modal_log("forwards");
    assert!(forwards.contains("sb-fake 8080:3000 0:4000"), "{forwards}");
    let events: Vec<Value> = stdout(&out).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let ports: Vec<&Value> = events.iter().filter(|e| e["event"] == "port").collect();
    assert_eq!(ports.len(), 2, "{events:?}");
    assert_eq!(ports[0]["local_port"], 8080);
    assert_eq!(ports[0]["remote_port"], 3000);
    assert_eq!(ports[1]["local_port"], 42001);
    assert_eq!(ports[1]["remote_port"], 4000);
}

#[test]
fn port_forwarding_rejects_duplicates_and_surfaces_backend_failure() {
    let env = Env::new();
    let dup_remote = env.run_with(&["--port", "8080:3000", "--port", "8081:3000"], &["true"]);
    assert!(!dup_remote.status.success());
    assert!(stderr(&dup_remote).contains("duplicate remote port 3000"), "{}", stderr(&dup_remote));

    let dup_local = env.run_with(&["--port", "8080:3000", "--port", "8080:4000"], &["true"]);
    assert!(!dup_local.status.success());
    assert!(stderr(&dup_local).contains("duplicate local port 8080"), "{}", stderr(&dup_local));

    let failed =
        env.command_with("run", &["--port", "3000"], &[("FAKE_FORWARD_FAIL", "1")], &["true"]).output().unwrap();
    assert!(!failed.status.success());
    assert!(stderr(&failed).contains("cannot forward ports to pod"), "{}", stderr(&failed));
    assert!(stderr(&failed).contains("forbidden"), "{}", stderr(&failed));

    let gate = env.dir.join("forward-drop-gate");
    let mkfifo = Command::new("mkfifo").arg(&gate).status().unwrap();
    assert!(mkfifo.success());
    let mut dropped_child = env
        .command_with(
            "run",
            &["--port", "3000"],
            &[("FAKE_FORWARD_EXIT_AFTER_READY", "1")],
            &["sh", "-c", &format!("read -r _ < {}", gate.display())],
        )
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err_lines = BufReader::new(dropped_child.stderr.take().unwrap()).lines();
    let mut seen = String::new();
    for line in err_lines.by_ref() {
        let line = line.unwrap();
        seen.push_str(&line);
        seen.push('\n');
        if line.contains("offload: port forwarding stopped unexpectedly") {
            std::fs::write(&gate, "go\n").unwrap();
            break;
        }
    }
    for line in err_lines {
        seen.push_str(&line.unwrap());
        seen.push('\n');
    }
    let status = dropped_child.wait().unwrap();
    assert!(status.success(), "{seen}");
    assert!(seen.contains("offload: port forwarding stopped unexpectedly"), "{seen}");
    assert!(seen.contains("lost connection to pod"), "{seen}");

    let ssh_env = Env::macos();
    let ssh_fail = ssh_env.run_macos(&["--port", "3000"], &[("FAKE_FORWARD_FAIL", "1")], &["true"]);
    assert!(!ssh_fail.status.success());
    assert!(stderr(&ssh_fail).contains("cannot forward ports over ssh"), "{}", stderr(&ssh_fail));
    assert!(stderr(&ssh_fail).contains("cannot listen to port"), "{}", stderr(&ssh_fail));

    let modal_env = Env::modal();
    let modal_fail =
        modal_env.command_with("run", &["--port", "3000"], &[("FAKE_FORWARD_FAIL", "1")], &["true"]).output().unwrap();
    assert!(!modal_fail.status.success());
    assert!(stderr(&modal_fail).contains("cannot forward ports to sandbox"), "{}", stderr(&modal_fail));
    assert!(stderr(&modal_fail).contains("sandbox has no tunnel for port"), "{}", stderr(&modal_fail));
}

#[test]
fn ssh_incremental_reuses_worktree_preserves_mtimes_and_cleans_untracked() {
    let env = Env::macos();
    env.write("offload.toml", "image = \"base/widget:main\"\ncache_paths = [\"target\"]\n");

    // Run 1: create cached output + ignored remote-only file, and stamp a known old mtime on a.txt.
    let r1 = env.run_macos(
        &[],
        &[],
        &[
            "sh",
            "-c",
            "mkdir -p target && echo v1 > target/out.o && echo junk > ignored.txt && touch -t 202001010000 a.txt && printf '%s' \"$OFFLOAD_INPLACE\"",
        ],
    );
    assert!(r1.status.success(), "{}", stderr(&r1));
    assert_eq!(String::from_utf8_lossy(&r1.stdout), "1");
    // Cached path must not be bundled back into the local worktree even though target/ is not in .gitignore.
    assert!(!env.repo().join("target").exists());

    // Edit b.txt locally; leave a.txt untouched.
    env.write("b.txt", "two-updated\n");

    // Run 2: cached target/out.o survives, ignored.txt is cleaned, a.txt mtime is preserved, b.txt is updated.
    let r2 = env.run_macos(
        &[],
        &[],
        &[
            "sh",
            "-c",
            "test -f target/out.o && ! test -e ignored.txt && printf '%s|%s|%s' \"$(cat target/out.o)\" \"$(date -r a.txt +%Y)\" \"$(cat b.txt)\"",
        ],
    );
    assert!(r2.status.success(), "{}", stderr(&r2));
    assert_eq!(String::from_utf8_lossy(&r2.stdout), "v1|2020|two-updated");

    // Run 3 with --no-cache: runs in a fresh directory without target/out.o.
    let r3 = env.run_macos(
        &["--no-cache"],
        &[],
        &["sh", "-c", "! test -e target/out.o && printf '%s' \"${OFFLOAD_INPLACE:-0}\""],
    );
    assert!(r3.status.success(), "{}", stderr(&r3));
    assert_eq!(String::from_utf8_lossy(&r3.stdout), "0");
}

#[test]
fn ssh_incremental_concurrent_falls_back_to_cow_clone() {
    let env = Env::macos();
    env.write("offload.toml", "image = \"base/widget:main\"\ncache_paths = [\"target\"]\n");

    // Seed the persistent worktree cache.
    let seed = env.run_macos(&[], &[], &["sh", "-c", "mkdir -p target && echo seeded > target/cache.o"]);
    assert!(seed.status.success(), "{}", stderr(&seed));

    let gate = env.dir.join("ssh-lock-gate");
    assert!(Command::new("mkfifo").arg(&gate).status().unwrap().success());
    let ready = env.dir.join("ssh-lock-ready");

    // Start Run A holding the worktree lock in place.
    let run_a = env
        .command_with(
            "run",
            &["--os", "macos"],
            &[],
            &[
                "sh",
                "-c",
                &format!(
                    "touch {} && read -r _ < {} && printf '%s' \"$OFFLOAD_INPLACE\"",
                    ready.display(),
                    gate.display()
                ),
            ],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "Run A never acquired worktree lock");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Run B arrives concurrently: must fall back to a cloned one-shot dir with seeded cache.
    let run_b = env.run_macos(
        &[],
        &[],
        &[
            "sh",
            "-c",
            "printf '%s|%s' \"${OFFLOAD_INPLACE:-0}\" \"$(cat target/cache.o)\" && echo from-b > target/cache.o",
        ],
    );
    assert!(run_b.status.success(), "{}", stderr(&run_b));
    assert_eq!(String::from_utf8_lossy(&run_b.stdout), "0|seeded");

    // Release Run A and confirm it ran in place and released the lock.
    std::fs::write(&gate, "go\n").unwrap();
    let out_a = run_a.wait_with_output().unwrap();
    assert!(out_a.status.success(), "{}", stderr(&out_a));
    assert_eq!(String::from_utf8_lossy(&out_a.stdout), "1");

    // Run C after Run A completes re-acquires in-place mode with the original worktree cache intact.
    let run_c =
        env.run_macos(&[], &[], &["sh", "-c", "printf '%s|%s' \"${OFFLOAD_INPLACE:-0}\" \"$(cat target/cache.o)\""]);
    assert!(run_c.status.success(), "{}", stderr(&run_c));
    assert_eq!(String::from_utf8_lossy(&run_c.stdout), "1|seeded");
}

#[test]
fn kube_host_path_cache_and_soft_node_affinity() {
    let env = Env::new();
    let cache_root = env.dir.join("node-cache");
    env.write_config(&format!("registry = \"reg.example\"\ncache_host_path = {:?}\n", cache_root));
    env.write("offload.toml", "image = \"base/widget:main\"\ncache_paths = [\"target\"]\n");

    // Run 1 on node-a: no preferred hostname affinity yet; creates target/built.rlib.
    let r1 = env
        .command_with(
            "run",
            &[],
            &[("FAKE_NODE_NAME", "node-a")],
            &["sh", "-c", "mkdir -p target && echo build-1 > target/built.rlib"],
        )
        .output()
        .unwrap();
    assert!(r1.status.success(), "{}", stderr(&r1));
    let job1: Value = serde_json::from_str(&std::fs::read_to_string(env.state().join("job.json")).unwrap()).unwrap();
    let pod1 = &job1["spec"]["template"]["spec"];
    let host_path = pod1["volumes"][0]["hostPath"]["path"].as_str().unwrap();
    assert!(host_path.starts_with(&format!("{}/widget-", cache_root.display())), "got {host_path}");
    assert!(pod1["affinity"]["nodeAffinity"].get("preferredDuringSchedulingIgnoredDuringExecution").is_none());
    assert!(!env.repo().join("target").exists());

    // Run 2: sets soft node affinity to node-a, sees build-1, updates to build-2, and exits non-zero (still saved).
    let r2 = env
        .command_with(
            "run",
            &[],
            &[("FAKE_NODE_NAME", "node-a")],
            &["sh", "-c", "cat target/built.rlib && echo build-2 > target/built.rlib && exit 1"],
        )
        .output()
        .unwrap();
    assert_eq!(r2.status.code(), Some(1), "{}", stderr(&r2));
    assert_eq!(String::from_utf8_lossy(&r2.stdout).trim(), "build-1");
    let job2: Value = serde_json::from_str(&std::fs::read_to_string(env.state().join("job.json")).unwrap()).unwrap();
    let prefs =
        job2["spec"]["template"]["spec"]["affinity"]["nodeAffinity"]["preferredDuringSchedulingIgnoredDuringExecution"]
            .as_array()
            .unwrap();
    assert_eq!(
        prefs[0]["preference"]["matchFields"][0],
        json!({"key": "metadata.name", "operator": "In", "values": ["node-a"]})
    );

    // Run 3: sees build-2 saved from the failed command.
    let r3 =
        env.command_with("run", &[], &[("FAKE_NODE_NAME", "node-a")], &["cat", "target/built.rlib"]).output().unwrap();
    assert!(r3.status.success(), "{}", stderr(&r3));
    assert_eq!(String::from_utf8_lossy(&r3.stdout).trim(), "build-2");

    // Run 4 with --no-cache: no hostPath volume mounted and no cached file restored.
    let r4 = env
        .command_with(
            "run",
            &["--no-cache"],
            &[("FAKE_NODE_NAME", "node-a")],
            &["sh", "-c", "! test -e target/built.rlib"],
        )
        .output()
        .unwrap();
    assert!(r4.status.success(), "{}", stderr(&r4));
    let job4: Value = serde_json::from_str(&std::fs::read_to_string(env.state().join("job.json")).unwrap()).unwrap();
    assert!(job4["spec"]["template"]["spec"].get("volumes").is_none());
    let history = env.report("history");
    let uncached = &history[0]["attempts"][0];
    let cached = &history[1]["attempts"][0];
    assert_eq!(cached["worker"], "node-a");
    assert!(cached["checkout_ms"].as_u64().is_some());
    assert!(cached["cache_restore_ms"].as_u64().is_some());
    assert!(phases(&history[1]).contains(&"cache_restore"));
    assert!(uncached["checkout_ms"].as_u64().is_some());
    assert!(uncached["cache_restore_ms"].is_null());
    assert!(!phases(&history[0]).contains(&"cache_restore"));
}
