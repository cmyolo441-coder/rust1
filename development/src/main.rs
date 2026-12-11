mod app;
mod config;
mod provider;
mod sessions;
mod subagents;
mod tools;
mod ui;
#[cfg(target_os = "windows")]
mod windows_sandbox;

use anyhow::Context;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tokio::sync::mpsc;

#[derive(Debug, Subcommand)]
enum Command {
    /// Send a single prompt without opening the interactive terminal UI.
    Exec {
        /// Prompt to send to the configured model.
        prompt: String,
    },
    /// List workspace files without loading the model configuration.
    Files {
        /// Workspace-relative file or directory.
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Search workspace text files without loading the model configuration.
    Search {
        /// Literal text to find.
        query: String,
        /// Workspace-relative file or directory to search.
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// List Git worktrees through the available command sandbox.
    Worktrees,
    /// List saved terminal conversations without loading the model configuration.
    Sessions,
}

#[derive(Debug, Parser)]
#[command(version, about = "A Rust terminal coding assistant")]
struct Args {
    /// Path to the TOML configuration file.
    #[arg(long, default_value = "config.toml", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<Command>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    if let Some(Command::Files { path }) = &args.command {
        let path = path.to_str().context("Workspace path is not valid UTF-8")?;
        println!("{}", tools::list_files(&std::env::current_dir()?, path)?);
        return Ok(());
    }
    if let Some(Command::Search { query, path }) = &args.command {
        let path = path.to_str().context("Workspace path is not valid UTF-8")?;
        println!(
            "{}",
            tools::search_files(&std::env::current_dir()?, path, query)?
        );
        return Ok(());
    }
    if matches!(&args.command, Some(Command::Worktrees)) {
        println!(
            "{}",
            tools::run_workspace_command(
                &std::env::current_dir()?,
                "git",
                &[
                    "worktree".to_owned(),
                    "list".to_owned(),
                    "--porcelain".to_owned(),
                ],
            )?
        );
        return Ok(());
    }
    if matches!(&args.command, Some(Command::Sessions)) {
        let sessions = sessions::list(&std::env::current_dir()?)?;
        if sessions.is_empty() {
            println!("No saved conversation sessions.");
        } else {
            println!("{}", sessions.join("\n"));
        }
        return Ok(());
    }
    let config = config::AppConfig::load(&args.config)?;
    match args.command {
        Some(Command::Exec { prompt }) => {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .build()?;
            let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();
            let task = tokio::spawn(async move {
                provider::stream(
                    &client,
                    &config,
                    &[provider::ChatMessage::new("user", prompt)],
                    delta_tx,
                    false,
                )
                .await
            });
            while let Some(delta) = delta_rx.recv().await {
                print!("{delta}");
                use std::io::Write;
                std::io::stdout().flush()?;
            }
            task.await??;
            println!();
            Ok(())
        }
        Some(
            Command::Files { .. } | Command::Search { .. } | Command::Worktrees | Command::Sessions,
        ) => {
            unreachable!("local workspace commands exit before loading configuration")
        }
        None => app::run(config).await,
    }
}
