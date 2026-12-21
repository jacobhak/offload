use clap::{Parser, Subcommand};
use offload::config::Os;
use offload::run::{self, Ctx};
use offload::warm;

#[derive(Parser)]
#[command(version, about = "Runs build and test commands in short-lived jobs on Kubernetes or Modal")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run a command on a build node with the current worktree, then bring its file changes back
    Run {
        /// Only run on nodes of this architecture (amd64 or arm64), which offload.toml must list
        #[arg(long, value_name = "ARCH")]
        arch: Option<String>,
        /// Where the job runs: a Linux build node (the configured backend) or the macOS host in `[ssh.macos]`
        #[arg(long, value_enum, default_value = "linux")]
        os: Os,
        /// After the command succeeds, copy this file or directory of the worktree back, ignored files included
        #[arg(long, value_name = "PATH")]
        fetch: Vec<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
    /// Build a commit of main and keep the result as a base for later jobs (Modal)
    Warm {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true, value_name = "COMMAND")]
        command: Vec<String>,
    },
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cmd = Cli::parse().command;
    let result = async {
        let cwd = std::env::current_dir()?;
        let os = match &cmd {
            Cmd::Run { os, arch, .. } => {
                if *os == Os::Macos && arch.is_some() {
                    anyhow::bail!("--arch applies to Linux jobs");
                }
                *os
            }
            Cmd::Warm { .. } => Os::Linux,
        };
        let mut ctx = Ctx::load(&cwd, os).await?;
        match cmd {
            Cmd::Run { arch, fetch, command, .. } => {
                if let Some(arch) = arch {
                    ctx.repo.select_arch(&arch)?;
                }
                run::run(&ctx, command, fetch).await
            }
            Cmd::Warm { command } => warm::warm(&ctx, command).await,
        }
    }
    .await;
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("offload: {e:#}");
            std::process::exit(1);
        }
    }
}
