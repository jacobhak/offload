use clap::{Parser, Subcommand};
use offload::artifacts;
use offload::config::Os;
use offload::doctor;
use offload::port::PortSpec;
use offload::run::{self, Ctx, Fetch};
use offload::state::{self, Kind, Report, Tracker};
use offload::warm;
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Runs build and test commands on remote workers")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run a command on a build node with the current worktree, then bring its file changes back
    Run {
        /// Write live run events as JSON Lines to stdout
        #[arg(long)]
        json: bool,
        /// Only run on this architecture (amd64 or arm64), which offload.toml must list
        #[arg(long, value_name = "ARCH")]
        arch: Option<String>,
        /// Require an OS (legacy configuration defaults to Linux)
        #[arg(long, value_enum)]
        os: Option<Os>,
        /// Select a named destination from the user configuration
        #[arg(long, value_name = "NAME")]
        destination: Option<String>,
        /// After the command succeeds, copy this file or directory of the worktree back, ignored files included
        #[arg(long, value_name = "PATH")]
        fetch: Vec<String>,
        /// After the command exits, copy this file or directory back even if the command failed
        #[arg(long, value_name = "PATH")]
        fetch_always: Vec<String>,
        /// Forward a remote port to 127.0.0.1 while the command runs (REMOTE or [LOCAL]:REMOTE; 0 picks an ephemeral port)
        #[arg(long, value_name = "[LOCAL:]REMOTE")]
        port: Vec<PortSpec>,
        /// Do not reuse or update incremental build caches for this run
        #[arg(long)]
        no_cache: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Build a commit of main and keep the result as a base for later jobs (Modal)
    Warm {
        /// Select a named Modal destination from the user configuration
        #[arg(long, value_name = "NAME")]
        destination: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Check configuration and prerequisites without starting a job (JSON)
    Doctor {
        /// Select a named destination without consulting routing policy
        #[arg(long, value_name = "NAME")]
        destination: Option<String>,
        /// Require an OS (legacy configuration defaults to Linux)
        #[arg(long, value_enum)]
        os: Option<Os>,
        /// Require an architecture (amd64 or arm64)
        #[arg(long, value_name = "ARCH")]
        arch: Option<String>,
        /// Also run a read-only connectivity probe against the selected backend
        #[arg(long)]
        connect: bool,
    },
    /// List active local runs and their phases (JSON)
    Ps,
    /// List completed local runs and their phase timings (JSON)
    History,
    /// Summarize local activity by destination (JSON)
    Fleet,
    /// Summarize local run counts and durations by destination and kind (JSON)
    Usage,
    /// List or retrieve retained local artifacts
    Artifacts {
        #[command(subcommand)]
        command: ArtifactCmd,
    },
    /// Show which destination was used and any policy observations for a local run (JSON)
    Explain { id: String },
    /// Release a retained slot only after independently verifying all remote work stopped
    Recover {
        /// The unconfirmed run_id shown by offload fleet
        run_id: String,
        /// Attest that the original remote job is stopped and no in-flight request can create it
        #[arg(long, required = true)]
        confirm_stopped: bool,
    },
}

#[derive(Subcommand)]
enum ArtifactCmd {
    /// List runs with retained artifacts and their fetched paths (JSON)
    List { run_id: Option<String> },
    /// Copy a retained path (or a file inside it) to a new file or directory
    Get {
        run_id: String,
        path: PathBuf,
        /// Write to this destination instead of the path's basename in the current directory
        #[arg(long, value_name = "DESTINATION")]
        output: Option<PathBuf>,
    },
}

async fn execute(cmd: Cmd) -> anyhow::Result<i32> {
    let (kind, command, json) = match &cmd {
        Cmd::Run { command, json, .. } => (Kind::Run, command, *json),
        Cmd::Warm { command, .. } => (Kind::Warm, command, false),
        Cmd::Doctor { destination, os, arch, connect } => {
            return doctor::check(destination.as_deref(), *os, arch.as_deref(), *connect).await;
        }
        Cmd::Ps => return Report::Ps.print().map(|()| 0),
        Cmd::History => return Report::History.print().map(|()| 0),
        Cmd::Fleet => return Report::Fleet.print().map(|()| 0),
        Cmd::Usage => return Report::Usage.print().map(|()| 0),
        Cmd::Artifacts { command } => {
            let result = match command {
                ArtifactCmd::List { run_id } => artifacts::list(run_id.as_deref()),
                ArtifactCmd::Get { run_id, path, output } => artifacts::get(run_id, path, output.as_deref()),
            };
            return result.map(|()| 0);
        }
        Cmd::Explain { id } => return Report::Explain(id.clone()).print().map(|()| 0),
        Cmd::Recover { run_id, .. } => return state::recover_confirmed_stopped(run_id).map(|()| 0),
    };
    let track = Tracker::start(kind, &command[0], json);
    let result = async {
        let cwd = std::env::current_dir()?;
        match cmd {
            Cmd::Run { destination, os, arch, fetch, fetch_always, port, no_cache, command, .. } => {
                let fetch = Fetch { on_success: fetch, always: fetch_always };
                run::run(&cwd, destination.as_deref(), os, arch.as_deref(), command, fetch, port, no_cache, &track)
                    .await
            }
            Cmd::Warm { destination, command } => {
                let ctx = Ctx::load(&cwd, destination.as_deref(), None, None, true, &track).await?;
                warm::warm(&ctx, command, &track).await
            }
            _ => unreachable!("reports do not start a run"),
        }
    }
    .await;
    track.finish(&result);
    result.map(|completion| completion.code)
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    match execute(Cli::parse().command).await {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("offload: {e:#}");
            std::process::exit(1);
        }
    }
}
