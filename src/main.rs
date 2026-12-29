mod cli;
mod crypto;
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
    if matches!(cli.command, Command::Keygen) {
        let kp = crypto::generate_pqc_keypair();
        println!("EVERYD_PQC_PUBLIC_KEY={}", kp.public_key_b64);
        println!("EVERYD_PQC_SECRET_KEY={}", kp.secret_seed_b64);
        return Ok(());
    }

    let actor = cli
        .actor
        .or_else(|| std::env::var("GITHUB_ACTOR").ok())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "unknown".to_string());

    let engine = Engine::new(RuntimeConfig {
        database_url_override: cli.database_url,
        kms_key_override: cli.kms_key,
        pqc_public_key_override: cli.pqc_public_key,
        pqc_secret_key: cli.pqc_secret_key,
        actor,
    });

    match &cli.command {
        Command::Bootstrap(args) => engine.bootstrap(args).await,
        Command::Sync(args) => engine.sync(args).await,
        Command::Diff(args) => engine.diff(args).await,
        Command::Approve(args) => engine.approve(args).await,
        Command::Reject(args) => engine.reject(args).await,
        Command::Accept(args) => engine.accept(args).await,
        Command::Get(args) => engine.get(args).await,
        Command::Destroy(args) => engine.destroy(args).await,
        Command::Keygen => unreachable!(),
    }
}
