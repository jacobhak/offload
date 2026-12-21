//! The whole flow against tests/fake-kubectl, tests/fake-modal and tests/fake-ssh, and the snapshot and apply steps
//! against temporary repositories.

use offload::git;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Env {
    dir: PathBuf,
}

impl Env {
    fn new() -> Env {
        let dir = std::env::temp_dir().join(format!("offload-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        std::fs::create_dir_all(dir.join("cfg/offload")).unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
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

    fn write(&self, path: &str, text: &str) {
        std::fs::write(self.repo().join(path), text).unwrap();
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.repo().join(path)).unwrap()
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").current_dir(dir).args(args).output().unwrap();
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

    fn command_with(&self, sub: &str, flags: &[&str], envs: &[(&str, &str)], args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_offload"));
        cmd.current_dir(self.repo())
            .env("XDG_CONFIG_HOME", self.dir.join("cfg"))
            .env("KUBECTL", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-kubectl"))
            .env("FAKE_KUBECTL_DIR", self.state())
            .env("OFFLOAD_MODAL", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-modal"))
            .env("FAKE_MODAL_DIR", self.modal_dir())
            .env("OFFLOAD_SSH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-ssh"))
            .env("FAKE_SSH_DIR", self.ssh_dir())
            .arg(sub)
            .args(flags)
            .arg("--")
            .args(args);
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
    let script = "mkdir -p out/sub && echo bin > out/sub/tool && echo more > out/more && echo i > ignored.txt";
    let out = env.run_with(&["--fetch", "ignored.txt", "--fetch", "./out/"], &["sh", "-c", script]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(env.read("ignored.txt"), "i\n");
    assert_eq!(env.read("out/sub/tool"), "bin\n");
    assert_eq!(env.read("out/more"), "more\n");
    assert_eq!(env.refs(), Vec::<String>::new());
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
}

#[test]
fn a_missing_fetch_path_fails_the_run() {
    let env = Env::new();
    let out = env.run_with(&["--fetch", "nope"], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("offload: could not fetch nope:"), "{}", stderr(&out));
}

#[test]
fn fetch_paths_outside_the_worktree_are_refused_before_a_job_starts() {
    let env = Env::new();
    for bad in ["../x", "/etc/passwd", "a/../../x", ".", ""] {
        let out = env.run_with(&["--fetch", bad], &["true"]);
        assert_eq!(out.status.code(), Some(1), "{bad}");
        assert!(stderr(&out).contains("--fetch"), "{bad}: {}", stderr(&out));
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
fn killed_for_memory_is_reported() {
    let env = Env::new();
    let out = env.run(&[("FAKE_OOM", "1")], &["sh", "-c", "exit 137"]);
    assert_eq!(out.status.code(), Some(137));
    assert!(stderr(&out).contains("offload: killed: out of memory (limit 6Gi)"), "{}", stderr(&out));
}

#[test]
fn a_dropped_stream_is_reported_without_a_retry() {
    let env = Env::new();
    let out = env.run(&[("FAKE_DROP", "1")], &["true"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("offload: connection to the job lost; run the command again"), "{}", stderr(&out));
    assert_eq!(env.calls("create"), 1);
    assert_eq!(env.refs(), Vec::<String>::new());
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
}

#[test]
fn cancelling_deletes_the_job_and_the_snapshot() {
    let env = Env::new();
    let child = env.command("run", &[], &["sleep", "5"]).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let started = Instant::now();
    while !env.state().join("running").exists() {
        assert!(started.elapsed() < Duration::from_secs(20), "the command never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap().success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    let deleted = std::fs::read_to_string(env.state().join("deleted")).unwrap();
    assert!(deleted.starts_with("job offload-widget-"), "{deleted}");
    assert_eq!(env.refs(), Vec::<String>::new());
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
fn a_failing_warm_publishes_nothing() {
    let env = Env::modal();
    let out = env.warm(&[], &["sh", "-c", "exit 2"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(!env.modal_dir().join("bases").exists());
    let images = std::fs::read_dir(env.modal_dir().join("images")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(images, 0);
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
