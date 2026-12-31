use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "everyctl",
    version,
    about = "Everyd v1 CLI and one-shot reconciliation engine backed by PostgreSQL"
)]
pub struct Cli {
    /// Override PostgreSQL connection URL (optional; otherwise derived from stateStore manifest).
    #[arg(long, env = "EVERYD_DATABASE_URL", global = true)]
    pub database_url: Option<String>,

    /// Actor recorded in Change audit columns.
    #[arg(long, env = "EVERYD_ACTOR", global = true)]
    pub actor: Option<String>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Bootstrap a PostgreSQL state store (from manifests, or zero-file via `--gcp --gcp-project`).
    Bootstrap(BootstrapArgs),
    /// One-shot reconcile: observe live state, upsert Changes, and optionally apply approved Changes.
    Sync(SyncArgs),
    /// Preview manifest diffs against approved spec and live observed state without writing to PostgreSQL.
    Diff(DirArgs),
    /// Approve a pending Change (or an entire batch) by exact hash.
    Approve(DecisionArgs),
    /// Reject a pending `apply` Change without modifying target `spec`.
    Reject(DecisionArgs),
    /// Accept a pending `drift` Change, syncing observed live state into target `spec`.
    Accept(DecisionArgs),
    /// Inspect stored resources, Changes, or namespaces.
    Get(GetArgs),
    /// Propose destructive `delete` Changes for all resources owned by a folder (respecting `onDelete: retain`).
    Destroy(DirArgs),
    /// Validate `everyd.yaml`, resource manifests, scoping, references, dependency DAG, and `stateStore` config.
    Validate(DirArgs),
}

#[derive(Debug, Args)]
pub struct DirArgs {
    /// Directory containing `everyd.yaml` and resource manifests.
    #[arg(default_value = ".")]
    pub dir: PathBuf,
}

#[derive(Debug, Args)]
pub struct BootstrapArgs {
    /// Directory containing `everyd.yaml` and a `metadata.stateStore: true` manifest
    /// (or destination directory when `--gcp --write` is used).
    #[arg(default_value = ".")]
    pub dir: PathBuf,

    /// Bootstrap a GCP Cloud SQL PostgreSQL state store directly without existing manifest files.
    #[arg(long)]
    pub gcp: bool,

    /// GCP project ID for `--gcp` bootstrap.
    #[arg(long, env = "GOOGLE_CLOUD_PROJECT", requires = "gcp")]
    pub gcp_project: Option<String>,

    /// GCP region for `--gcp` bootstrap.
    #[arg(long, default_value = "us-central1", requires = "gcp")]
    pub gcp_region: String,

    /// Cloud SQL instance name for `--gcp` bootstrap.
    #[arg(long, default_value = "everyd-state", requires = "gcp")]
    pub instance: String,

    /// Cloud SQL machine tier for `--gcp` bootstrap.
    #[arg(long, default_value = "db-custom-2-7680", requires = "gcp")]
    pub tier: String,

    /// Logical folder/namespace name for `--gcp` bootstrap.
    #[arg(long, default_value = "everyd", requires = "gcp")]
    pub name: String,

    /// Disable regional high availability (use a zonal instance) for `--gcp` bootstrap.
    #[arg(long, requires = "gcp")]
    pub no_ha: bool,

    /// Write generated `everyd.yaml` and `resources.yaml` into `<dir>` after `--gcp` bootstrap.
    #[arg(long, requires = "gcp")]
    pub write: bool,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// Directory containing `everyd.yaml` and resource manifests.
    #[arg(default_value = ".")]
    pub dir: PathBuf,

    /// Observe live state and upsert pending Changes without executing mutations (default if --apply is not set).
    #[arg(long, conflicts_with = "apply")]
    pub propose: bool,

    /// Observe live state, auto-approve non-destructive auto Changes, and execute approved Changes in DAG order.
    #[arg(long)]
    pub apply: bool,

    /// Emit markdown-formatted summary suitable for pull request comments.
    #[arg(long)]
    pub comment: bool,
}

#[derive(Debug, Args)]
pub struct DecisionArgs {
    /// Directory containing `everyd.yaml` (used to locate the canonical `stateStore` if `--database-url` is unset).
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,

    /// Change name (e.g. `Change/orders-0001` or `orders-0001`).
    pub target: Option<String>,

    /// Namespace of the Change (defaults to `everyd.yaml` namespace).
    #[arg(short = 'n', long)]
    pub namespace: Option<String>,

    /// Expected Change hash (`sha384:...`) to guard against approving a stale diff.
    #[arg(long)]
    pub hash: Option<String>,

    /// Apply the decision atomically to all pending Changes in a batch UUID.
    #[arg(long)]
    pub batch: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum GetKind {
    Resources,
    Changes,
    Namespaces,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum OutputFormat {
    Table,
    Json,
    Yaml,
}

#[derive(Debug, Args)]
pub struct GetArgs {
    /// Kind to list: `resources`, `changes`, or `namespaces`.
    pub kind: GetKind,

    /// Directory containing `everyd.yaml` (used to locate the canonical `stateStore` if `--database-url` is unset).
    #[arg(long, default_value = ".")]
    pub dir: PathBuf,

    /// Filter by namespace.
    #[arg(short = 'n', long)]
    pub namespace: Option<String>,

    /// For `changes`, show only pending Changes.
    #[arg(long)]
    pub pending: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}
