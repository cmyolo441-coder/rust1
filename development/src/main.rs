mod app;
mod config;
mod provider;
mod tools;
mod ui;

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
        None => app::run(config).await,
    }
}
