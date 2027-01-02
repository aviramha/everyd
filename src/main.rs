mod cli;
mod config;
mod diff;
mod engine;
mod gcp;
mod manifest;
mod model;
mod operator;
mod store;

use anyhow::Result;
use clap::Parser as _;
use cli::{Cli, Command};
use engine::{Engine, RuntimeConfig};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    let actor = cli
        .actor
        .or_else(|| std::env::var("GITHUB_ACTOR").ok())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "unknown".to_string());

    let engine = Engine::new(RuntimeConfig {
        database_url_override: cli.database_url,
        actor,
    });

    match &cli.command {
        Command::Bootstrap(cmd) => engine.bootstrap(&cmd.target).await,
        Command::Sync(args) => engine.sync(args).await,
        Command::Diff(args) => engine.diff(args).await,
        Command::Approve(args) => engine.approve(args).await,
        Command::Reject(args) => engine.reject(args).await,
        Command::Accept(args) => engine.accept(args).await,
        Command::Get(args) => engine.get(args).await,
        Command::Destroy(args) => engine.destroy(args).await,
        Command::Validate(args) => Engine::validate(args),
    }
}
