use crate::cli::{BootstrapArgs, DecisionArgs, DirArgs, GetArgs, GetKind, OutputFormat, SyncArgs};
use crate::diff::{compute_change_hash, compute_field_diff};
use crate::gcp::{GcpAuth, derive_state_store_url};
use crate::manifest::{LoadedFolder, extract_dependencies, load_folder, resolve_spec_refs};
use crate::model::{
    ApprovalMode, CORE_API_VERSION, ChangeAction, ChangeDecision, ChangePhase, ChangeReason,
    FolderConfig, KindSchema, Metadata, OnDelete, ResourceManifest, StoredChange, StoredResource,
};
use crate::operator::{
    Operator, OperatorError, OperatorRegistry,
    gcp::{CloudSqlOperator, parse_iam_users_for_grants},
};
use crate::store::{Store, UpsertChangeInput};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;
use tracing::{info, warn};
use uuid::Uuid;

const DEFAULT_LEASE_SECONDS: i64 = 120;
const MAX_READINESS_POLLS: usize = 60;

pub struct RuntimeConfig {
    pub database_url_override: Option<String>,
    pub actor: String,
}

pub struct Engine {
    cfg: RuntimeConfig,
    gcp: GcpAuth,
    registry: OperatorRegistry,
}

impl Engine {
    #[must_use]
    pub fn new(cfg: RuntimeConfig) -> Self {
        let gcp = GcpAuth::new();
        let registry = OperatorRegistry::with_builtins(gcp.clone());
        Self { cfg, gcp, registry }
    }

    fn load_optional_folder(&self, dir: &Path) -> Result<Option<LoadedFolder>> {
        if self.cfg.database_url_override.is_some() {
            Ok(load_folder(dir).ok())
        } else {
            load_folder(dir).map(Some)
        }
    }

    async fn open_store(&self, folder: Option<&LoadedFolder>) -> Result<Store> {
        let raw_url = if let Some(url) = &self.cfg.database_url_override {
            url.clone()
        } else {
            let folder = folder.context(
                "no --database-url / EVERYD_DATABASE_URL set and no manifest folder loaded",
            )?;
            let state_store = folder
                .resources
                .iter()
                .find(|r| r.metadata.state_store)
                .context(
                    "no --database-url / EVERYD_DATABASE_URL set and no manifest marked `metadata.stateStore: true`",
                )?;
            derive_state_store_url(state_store)?
        };

        let resolved = self.gcp.resolve_cloudsql_url(&raw_url).await?;
        info!(database = %resolved.display_name, "connected to state store");
        let store = Store::connect(&resolved).await?;
        store.migrate().await?;

        Ok(store)
    }

    /// Bootstraps the PostgreSQL marked `metadata.stateStore: true` (or synthesizes one via
    /// `--gcp --gcp-project`), runs migrations, and adopts it via `Find(key)`.
    pub async fn bootstrap(&self, args: &BootstrapArgs) -> Result<()> {
        let folder = if args.gcp {
            if args.write {
                ensure_no_existing_manifests(&args.dir)?;
            }
            build_gcp_bootstrap_folder(args)?
        } else {
            load_folder(&args.dir)?
        };
        let state_manifest = folder
            .resources
            .iter()
            .find(|r| r.metadata.state_store)
            .context("bootstrap requires a resource marked `metadata.stateStore: true`")?;

        let op = self
            .registry
            .get(&state_manifest.api_version, &state_manifest.kind)
            .with_context(|| {
                format!(
                    "no operator registered for {}/{}",
                    state_manifest.api_version, state_manifest.kind
                )
            })?;

        let key = state_manifest.crash_safety_key();
        let ext_id = match op
            .find(&key, &state_manifest.metadata.name, &state_manifest.spec)
            .await
        {
            Ok(existing) => {
                println!(
                    "Found existing stateStore {} ({existing}), adopting...",
                    state_manifest.short_ref()
                );
                existing
            }
            Err(OperatorError::NotFound) => {
                println!(
                    "+ {}   onDelete: {:?}",
                    state_manifest.short_ref(),
                    state_manifest.metadata.on_delete
                );
                op.create(&key, &state_manifest.metadata.name, &state_manifest.spec)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?
            }
            Err(e) => return Err(anyhow::anyhow!("{e}")),
        };

        wait_until_ready(op.as_ref(), &ext_id, &state_manifest.spec).await?;

        let is_cloudsql = state_manifest.api_version == "gcp.everyd.dev/v1"
            && state_manifest.kind == "CloudSqlInstance";
        let using_cloudsql_auth = self
            .cfg
            .database_url_override
            .as_deref()
            .is_none_or(|u| u.starts_with("cloudsql://"));
        if is_cloudsql
            && using_cloudsql_auth
            && let Some(project) = state_manifest.spec.get("project").and_then(Value::as_str)
        {
            let token = self.gcp.access_token().await?;
            let iam_user = self.gcp.iam_db_username(&token).await?;
            CloudSqlOperator::ensure_database_and_iam_users(
                project,
                &state_manifest.metadata.name,
                &state_manifest.spec,
                Some(&iam_user),
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        }

        let store = self.open_store(Some(&folder)).await?;
        if is_cloudsql {
            store
                .provision_iam_roles(&parse_iam_users_for_grants(&state_manifest.spec))
                .await?;
        }
        let obs = op
            .observe(&ext_id, &state_manifest.spec)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;

        let stored = store
            .ensure_resource(
                state_manifest,
                &folder.config.name,
                &state_manifest.spec,
                obs.ready,
            )
            .await?;
        store
            .record_observation(
                &stored,
                Some(&ext_id),
                Some(&obs.spec),
                &obs.status,
                obs.ready,
            )
            .await?;

        println!(
            "Initialized schema and adopted {} into PostgreSQL.",
            state_manifest.short_ref()
        );

        let state_url = if let Some(url) = &self.cfg.database_url_override {
            url.clone()
        } else {
            derive_state_store_url(state_manifest)?
        };
        println!("State store URL: {state_url}");

        if args.gcp && args.write {
            write_bootstrap_manifests(&args.dir, &folder)?;
            println!(
                "Wrote {} and {}",
                args.dir.join("everyd.yaml").display(),
                args.dir.join("resources.yaml").display()
            );
        } else if args.gcp {
            println!("Inspect with: EVERYD_DATABASE_URL='{state_url}' everyctl get resources");
        }
        Ok(())
    }

    /// One-shot reconcile (`--propose` or `--apply`): observes live state, upserts Changes, and executes approved Changes.
    pub async fn sync(&self, args: &SyncArgs) -> Result<()> {
        let folder = load_folder(&args.dir)?;
        let store = self.open_store(Some(&folder)).await?;
        let batch_id = Uuid::now_v7();

        // 1. Ensure all declared resources exist in PostgreSQL and build lookup for dependency wiring.
        let mut by_short_ref: BTreeMap<String, StoredResource> = BTreeMap::new();
        for manifest in &folder.resources {
            let initial_spec = if manifest.api_version == CORE_API_VERSION {
                manifest.spec.clone()
            } else {
                json!({})
            };
            let initial_ready = manifest.api_version == CORE_API_VERSION;
            let stored = store
                .ensure_resource(manifest, &folder.config.name, &initial_spec, initial_ready)
                .await?;
            by_short_ref.insert(manifest.short_ref(), stored);
        }

        // 2. Wire static `resource_deps` edges from `${ref(...)}` and `metadata.dependsOn`.
        for manifest in &folder.resources {
            let Some(res) = by_short_ref.get(&manifest.short_ref()) else {
                continue;
            };
            let mut dep_ids = BTreeSet::new();
            for dep_ref in extract_dependencies(manifest) {
                if let Some(dep_res) = by_short_ref.get(&dep_ref) {
                    dep_ids.insert(dep_res.id);
                } else {
                    warn!(resource = %manifest.short_ref(), missing = %dep_ref, "dependency not found in folder");
                }
            }
            store.sync_deps(res.id, &dep_ids).await?;
        }

        // 3. Observe live state & upsert Changes for every non-core resource.
        let mut emitted_changes: Vec<StoredChange> = Vec::new();
        let ref_docs = build_ref_lookup(&by_short_ref);

        for manifest in &folder.resources {
            if manifest.api_version == CORE_API_VERSION {
                continue;
            }
            let Some(stored) = by_short_ref.get(&manifest.short_ref()).cloned() else {
                continue;
            };
            let Some(op) = self.registry.get(&manifest.api_version, &manifest.kind) else {
                warn!(
                    api_version = %manifest.api_version,
                    kind = %manifest.kind,
                    "skipping resource: no operator registered"
                );
                continue;
            };
            let schema = op.schema();

            // Observe live state (adopting by Find(key) if external_id not yet recorded).
            let (ext_id, observed) = observe_or_find(op.as_ref(), &stored).await?;
            if let Some(obs) = &observed {
                store
                    .record_observation(
                        &stored,
                        ext_id.as_deref(),
                        Some(&obs.spec),
                        &obs.status,
                        obs.ready,
                    )
                    .await?;
            } else {
                store
                    .record_observation(&stored, None, None, &json!({}), false)
                    .await?;
            }

            let resolved_desired = resolve_spec_refs(&manifest.spec, &ref_docs)
                .unwrap_or_else(|_| manifest.spec.clone());
            let observed_spec = observed.as_ref().map(|o| &o.spec);

            // Detect whether this is an `apply` (manifest differs from approved spec) or `drift` (live differs from approved spec).
            let spec_changed = stored.spec != resolved_desired;
            let (reason, target_spec, proposed_spec) = if spec_changed {
                (
                    ChangeReason::Apply,
                    &resolved_desired,
                    Some(&resolved_desired),
                )
            } else {
                (ChangeReason::Drift, &stored.spec, None)
            };

            let Some(computed) = compute_field_diff(target_spec, observed_spec, &schema) else {
                continue;
            };

            let auto_approve = args.apply
                && !computed.destructive
                && match manifest.metadata.approval {
                    ApprovalMode::Auto => true,
                    ApprovalMode::OnDrift => reason != ChangeReason::Drift,
                    ApprovalMode::Always => false,
                };

            let decision = if auto_approve {
                ChangeDecision::Approved
            } else {
                ChangeDecision::Pending
            };

            // Invariant: `resource.spec` only updates immediately when auto-approved; gated edits stay on `Change.proposedSpec`.
            if auto_approve && reason == ChangeReason::Apply {
                let dep_ids = extract_dependencies(manifest)
                    .into_iter()
                    .filter_map(|r| by_short_ref.get(&r).map(|s| s.id))
                    .collect();
                store
                    .commit_approved_spec(
                        stored.id,
                        &manifest.metadata,
                        &resolved_desired,
                        &dep_ids,
                    )
                    .await?;
            }

            let hash = compute_change_hash(
                &stored.short_ref(),
                reason.as_str(),
                computed.action.as_str(),
                &stored.spec,
                proposed_spec,
                observed_spec,
            );

            let ns = stored.namespace.as_deref().unwrap_or("_global");
            let change = store
                .upsert_change(&UpsertChangeInput {
                    target_id: stored.id,
                    target_name: &stored.name,
                    namespace: ns,
                    batch_id,
                    reason,
                    action: computed.action,
                    destructive: computed.destructive,
                    proposed_spec,
                    diff: &computed.diff,
                    hash: &hash,
                    decision,
                    actor: &self.cfg.actor,
                })
                .await?;
            emitted_changes.push(change);
        }

        // 4. Plan deletes for resources owned by this folder that were removed from Git.
        let declared_refs: BTreeSet<String> = folder
            .resources
            .iter()
            .map(ResourceManifest::short_ref)
            .collect();
        let owned = store
            .list_resources(None, Some(&folder.config.name))
            .await?;
        for res in owned {
            if res.api_version == CORE_API_VERSION || declared_refs.contains(&res.short_ref()) {
                continue;
            }
            let diff = json!({ "resource": format!("- {} (onDelete: {:?})", res.short_ref(), res.metadata.on_delete) });
            let hash = compute_change_hash(
                &res.short_ref(),
                ChangeReason::Delete.as_str(),
                ChangeAction::Delete.as_str(),
                &res.spec,
                None,
                res.observed.as_ref(),
            );
            let ns = res.namespace.as_deref().unwrap_or("_global");
            let ch = store
                .upsert_change(&UpsertChangeInput {
                    target_id: res.id,
                    target_name: &res.name,
                    namespace: ns,
                    batch_id,
                    reason: ChangeReason::Delete,
                    action: ChangeAction::Delete,
                    destructive: true,
                    proposed_spec: None,
                    diff: &diff,
                    hash: &hash,
                    decision: ChangeDecision::Pending,
                    actor: &self.cfg.actor,
                })
                .await?;
            emitted_changes.push(ch);
        }

        // 5. If `--apply`, claim and execute all approved Changes in PostgreSQL DAG order.
        if args.apply {
            self.drain_approved_changes(&store).await?;
        }

        // 6. Print summary (plain table or PR markdown comment).
        if args.comment {
            print_changes_markdown(&emitted_changes);
        } else {
            print_changes_table(&emitted_changes);
        }

        Ok(())
    }

    async fn drain_approved_changes(&self, store: &Store) -> Result<()> {
        while let Some(change) = store
            .claim_next_approved_change(DEFAULT_LEASE_SECONDS)
            .await?
        {
            let Some(resource) = store.get_resource_by_id(change.target_id).await? else {
                store
                    .finish_change(&change, ChangePhase::Stale, Some("target resource removed"))
                    .await?;
                continue;
            };
            let Some(op) = self.registry.get(&resource.api_version, &resource.kind) else {
                store
                    .finish_change(&change, ChangePhase::Failed, Some("no operator registered"))
                    .await?;
                continue;
            };

            let all_resources = store
                .list_resources(resource.namespace.as_deref(), None)
                .await?;
            let by_ref: BTreeMap<String, StoredResource> = all_resources
                .into_iter()
                .map(|r| (r.short_ref(), r))
                .collect();
            let ref_docs = build_ref_lookup(&by_ref);
            let want = resolve_spec_refs(&resource.spec, &ref_docs)?;

            let exec_result = self
                .execute_one_change(store, op.as_ref(), &resource, &change, &want)
                .await;

            match exec_result {
                Ok(()) => {
                    store
                        .finish_change(&change, ChangePhase::Applied, None)
                        .await?;
                    println!("{}   applied (ready)", resource.short_ref());
                }
                Err(err) => {
                    let msg = err.to_string();
                    store
                        .finish_change(&change, ChangePhase::Failed, Some(&msg))
                        .await?;
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    async fn execute_one_change(
        &self,
        store: &Store,
        op: &dyn Operator,
        resource: &StoredResource,
        change: &StoredChange,
        want: &Value,
    ) -> Result<()> {
        let key = resource.crash_safety_key();

        match change.action.as_str() {
            "create" => {
                store
                    .record_create_intent(change.id, change.lease_epoch, &key)
                    .await?;
                let ext_id = match op.find(&key, &resource.name, want).await {
                    Ok(existing) => existing,
                    Err(OperatorError::NotFound) => op
                        .create(&key, &resource.name, want)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?,
                    Err(e) => return Err(anyhow::anyhow!("{e}")),
                };
                let obs = wait_until_ready(op, &ext_id, want).await?;
                store
                    .record_observation(
                        resource,
                        Some(&ext_id),
                        Some(&obs.spec),
                        &obs.status,
                        obs.ready,
                    )
                    .await?;
            }
            "update" => {
                let ext_id = resource
                    .external_id
                    .as_deref()
                    .context("cannot update resource without external_id")?;
                op.update(ext_id, want)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let obs = wait_until_ready(op, ext_id, want).await?;
                store
                    .record_observation(
                        resource,
                        Some(ext_id),
                        Some(&obs.spec),
                        &obs.status,
                        obs.ready,
                    )
                    .await?;
            }
            "replace" => {
                if let Some(old_id) = resource.external_id.as_deref() {
                    op.delete(old_id, want)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                }
                store
                    .record_create_intent(change.id, change.lease_epoch, &key)
                    .await?;
                let new_id = op
                    .create(&key, &resource.name, want)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let obs = wait_until_ready(op, &new_id, want).await?;
                store
                    .record_observation(
                        resource,
                        Some(&new_id),
                        Some(&obs.spec),
                        &obs.status,
                        obs.ready,
                    )
                    .await?;
            }
            "delete" => {
                if resource.metadata.on_delete == OnDelete::Delete
                    && let Some(ext_id) = resource.external_id.as_deref()
                {
                    op.delete(ext_id, want)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                }
                store.delete_resource(resource.id).await?;
            }
            other => bail!("unknown Change action `{other}`"),
        }
        Ok(())
    }

    pub async fn diff(&self, args: &DirArgs) -> Result<()> {
        let folder = load_folder(&args.dir)?;
        let store = self.open_store(Some(&folder)).await?;
        let mut any = false;

        for manifest in &folder.resources {
            if manifest.api_version == CORE_API_VERSION {
                continue;
            }
            let stored = store
                .get_resource_by_key(
                    &manifest.api_version,
                    &manifest.kind,
                    manifest.metadata.namespace.as_deref(),
                    &manifest.metadata.name,
                )
                .await?;
            let schema = self
                .registry
                .get(&manifest.api_version, &manifest.kind)
                .map_or_else(KindSchema::default, |op| op.schema());

            let observed = stored.as_ref().and_then(|s| s.observed.as_ref());
            if let Some(diff) = compute_field_diff(&manifest.spec, observed, &schema) {
                any = true;
                let tag = if diff.destructive { " DESTRUCTIVE" } else { "" };
                println!("~ {} [{}]{tag}", manifest.short_ref(), diff.action.as_str());
                if let Some(map) = diff.diff.as_object() {
                    for (k, v) in map {
                        println!("    {k}: {}", v.as_str().unwrap_or_default());
                    }
                }
            }
        }
        if !any {
            println!("No changes.");
        }
        Ok(())
    }

    pub async fn approve(&self, args: &DecisionArgs) -> Result<()> {
        let folder = self.load_optional_folder(&args.dir)?;
        let store = self.open_store(folder.as_ref()).await?;
        let ns = args
            .namespace
            .as_deref()
            .or_else(|| folder.as_ref().and_then(|f| f.config.namespace.as_deref()));
        let approved = store
            .approve_changes(
                ns,
                args.target.as_deref(),
                args.batch,
                args.hash.as_deref(),
                &self.cfg.actor,
            )
            .await?;
        print_changes_table(&approved);
        Ok(())
    }

    pub async fn reject(&self, args: &DecisionArgs) -> Result<()> {
        let folder = self.load_optional_folder(&args.dir)?;
        let store = self.open_store(folder.as_ref()).await?;
        let ns = args
            .namespace
            .as_deref()
            .or_else(|| folder.as_ref().and_then(|f| f.config.namespace.as_deref()));
        let rejected = store
            .reject_changes(
                ns,
                args.target.as_deref(),
                args.batch,
                args.hash.as_deref(),
                &self.cfg.actor,
            )
            .await?;
        print_changes_table(&rejected);
        Ok(())
    }

    pub async fn accept(&self, args: &DecisionArgs) -> Result<()> {
        let folder = self.load_optional_folder(&args.dir)?;
        let store = self.open_store(folder.as_ref()).await?;
        let ns = args
            .namespace
            .as_deref()
            .or_else(|| folder.as_ref().and_then(|f| f.config.namespace.as_deref()));
        let accepted = store
            .accept_drift_changes(
                ns,
                args.target.as_deref(),
                args.batch,
                args.hash.as_deref(),
                &self.cfg.actor,
            )
            .await?;
        print_changes_table(&accepted);
        Ok(())
    }

    pub async fn get(&self, args: &GetArgs) -> Result<()> {
        let folder = self.load_optional_folder(&args.dir)?;
        let store = self.open_store(folder.as_ref()).await?;
        let ns = args.namespace.as_deref();

        match args.kind {
            GetKind::Resources => {
                let list = store.list_resources(ns, None).await?;
                match args.output {
                    OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&list)?),
                    OutputFormat::Yaml => println!("{}", serde_yaml_ng::to_string(&list)?),
                    OutputFormat::Table => {
                        println!(
                            "{:<28} {:<16} {:<8} {:<10}",
                            "RESOURCE", "NAMESPACE", "READY", "OWNER"
                        );
                        for r in list {
                            println!(
                                "{:<28} {:<16} {:<8} {:<10}",
                                r.short_ref(),
                                r.namespace.as_deref().unwrap_or("<global>"),
                                if r.ready { "true" } else { "false" },
                                r.owner
                            );
                        }
                    }
                }
            }
            GetKind::Namespaces => {
                let list: Vec<StoredResource> = store
                    .list_resources(None, None)
                    .await?
                    .into_iter()
                    .filter(|r| r.api_version == CORE_API_VERSION && r.kind == "Namespace")
                    .collect();
                match args.output {
                    OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&list)?),
                    OutputFormat::Yaml => println!("{}", serde_yaml_ng::to_string(&list)?),
                    OutputFormat::Table => {
                        println!("{:<24} {:<16}", "NAMESPACE", "OWNER");
                        for r in list {
                            println!("{:<24} {:<16}", r.name, r.owner);
                        }
                    }
                }
            }
            GetKind::Changes => {
                let list = store.list_changes(ns, args.pending).await?;
                match args.output {
                    OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&list)?),
                    OutputFormat::Yaml => println!("{}", serde_yaml_ng::to_string(&list)?),
                    OutputFormat::Table => print_changes_table(&list),
                }
            }
        }
        Ok(())
    }

    pub async fn destroy(&self, args: &DirArgs) -> Result<()> {
        let folder = load_folder(&args.dir)?;
        let store = self.open_store(Some(&folder)).await?;
        let batch_id = Uuid::now_v7();
        let owned = store
            .list_resources(None, Some(&folder.config.name))
            .await?;
        let mut emitted = Vec::new();

        for res in owned {
            if res.api_version == CORE_API_VERSION {
                continue;
            }
            let diff = json!({ "resource": format!("- {} (onDelete: {:?})", res.short_ref(), res.metadata.on_delete) });
            let hash = compute_change_hash(
                &res.short_ref(),
                ChangeReason::Delete.as_str(),
                ChangeAction::Delete.as_str(),
                &res.spec,
                None,
                res.observed.as_ref(),
            );
            let ns = res.namespace.as_deref().unwrap_or("_global");
            let ch = store
                .upsert_change(&UpsertChangeInput {
                    target_id: res.id,
                    target_name: &res.name,
                    namespace: ns,
                    batch_id,
                    reason: ChangeReason::Delete,
                    action: ChangeAction::Delete,
                    destructive: true,
                    proposed_spec: None,
                    diff: &diff,
                    hash: &hash,
                    decision: ChangeDecision::Pending,
                    actor: &self.cfg.actor,
                })
                .await?;
            emitted.push(ch);
        }

        print_changes_table(&emitted);
        if !emitted.is_empty() {
            println!(
                "Batch {batch_id}: approve with `everyctl approve --batch {batch_id}` then run `everyctl sync --apply {}`.",
                Path::display(&args.dir)
            );
        }
        Ok(())
    }

    /// Offline validation of `everyd.yaml`, resource manifests, scoping, unique keys,
    /// `stateStore` URL derivation, `${ref(...)}` / `dependsOn` targets, and DAG acyclicity.
    pub fn validate(args: &DirArgs) -> Result<()> {
        let folder = load_folder(&args.dir)?;
        if folder.resources.is_empty() {
            bail!("no resource manifests found in {}", args.dir.display());
        }

        let mut seen_keys: BTreeSet<(String, String, Option<String>, String)> = BTreeSet::new();
        let mut by_short_ref: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut state_store_count = 0usize;

        for res in &folder.resources {
            let key = (
                res.api_version.clone(),
                res.kind.clone(),
                res.metadata.namespace.clone(),
                res.metadata.name.clone(),
            );
            if !seen_keys.insert(key) {
                bail!("duplicate resource manifest `{}`", res.short_ref());
            }

            if res.metadata.state_store {
                state_store_count += 1;
                let _ = derive_state_store_url(res)?;
            }

            let deps: Vec<String> = extract_dependencies(res).into_iter().collect();
            by_short_ref.insert(res.short_ref(), deps);
        }

        if state_store_count > 1 {
            bail!(
                "expected at most one resource marked `metadata.stateStore: true`, found {state_store_count}"
            );
        }

        for (node, deps) in &by_short_ref {
            for dep in deps {
                if !by_short_ref.contains_key(dep) {
                    bail!("resource `{node}` references unknown dependency `{dep}`");
                }
            }
        }

        // Detect dependency cycles via 3-color DFS (0 = unvisited, 1 = visiting, 2 = done).
        let mut color: BTreeMap<&str, u8> = BTreeMap::new();
        for node in by_short_ref.keys() {
            if color.get(node.as_str()).copied().unwrap_or(0) == 0 {
                check_cycle(node, &by_short_ref, &mut color)?;
            }
        }

        println!(
            "Validated {} resource(s) in {} (owner: {}).",
            folder.resources.len(),
            args.dir.display(),
            folder.config.name
        );
        Ok(())
    }
}

fn check_cycle<'a>(
    node: &'a str,
    graph: &'a BTreeMap<String, Vec<String>>,
    color: &mut BTreeMap<&'a str, u8>,
) -> Result<()> {
    color.insert(node, 1);
    if let Some(deps) = graph.get(node) {
        for dep in deps {
            match color.get(dep.as_str()).copied().unwrap_or(0) {
                1 => bail!("dependency cycle detected involving `{node}` -> `{dep}`"),
                0 => check_cycle(dep, graph, color)?,
                _ => {}
            }
        }
    }
    color.insert(node, 2);
    Ok(())
}

async fn observe_or_find(
    op: &dyn Operator,
    stored: &StoredResource,
) -> Result<(Option<String>, Option<crate::operator::Observed>)> {
    if let Some(ext_id) = &stored.external_id {
        return match op.observe(ext_id, &stored.spec).await {
            Ok(obs) => Ok((Some(ext_id.clone()), Some(obs))),
            Err(OperatorError::NotFound) => Ok((None, None)),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        };
    }

    match op
        .find(&stored.crash_safety_key(), &stored.name, &stored.spec)
        .await
    {
        Ok(found_id) => match op.observe(&found_id, &stored.spec).await {
            Ok(obs) => Ok((Some(found_id), Some(obs))),
            Err(OperatorError::NotFound) => Ok((None, None)),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        },
        Err(OperatorError::NotFound) => Ok((None, None)),
        Err(e) => Err(anyhow::anyhow!("{e}")),
    }
}

async fn wait_until_ready(
    op: &dyn Operator,
    external_id: &str,
    spec_hint: &Value,
) -> Result<crate::operator::Observed> {
    let mut delay = Duration::from_secs(1);
    for _ in 0..MAX_READINESS_POLLS {
        let obs = op
            .observe(external_id, spec_hint)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if obs.ready {
            return Ok(obs);
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(15));
    }
    bail!("timed out waiting for external object `{external_id}` to become ready")
}

fn build_ref_lookup(resources: &BTreeMap<String, StoredResource>) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for (k, r) in resources {
        out.insert(
            k.clone(),
            json!({
                "metadata": r.metadata,
                "spec": r.spec,
                "status": r.status,
            }),
        );
    }
    out
}

fn print_changes_table(changes: &[StoredChange]) {
    if changes.is_empty() {
        println!("No changes.");
        return;
    }
    println!(
        "{:<24} {:<26} {:<8} {:<9} {:<10} {:<10}",
        "NAME", "TARGET", "REASON", "ACTION", "DECISION", "PHASE"
    );
    for ch in changes {
        let suffix = if ch.destructive { " (destructive)" } else { "" };
        println!(
            "{:<24} {:<26} {:<8} {:<9} {:<10} {}{suffix}",
            ch.name, ch.target_ref, ch.reason, ch.action, ch.decision, ch.phase
        );
    }
}

fn build_gcp_bootstrap_folder(args: &BootstrapArgs) -> Result<LoadedFolder> {
    let project = args
        .gcp_project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("--gcp requires --gcp-project <PROJECT> (or GOOGLE_CLOUD_PROJECT)")?;

    let ns_manifest = ResourceManifest {
        api_version: CORE_API_VERSION.to_string(),
        kind: "Namespace".to_string(),
        metadata: Metadata {
            name: args.name.clone(),
            ..Metadata::default()
        },
        spec: json!({}),
    };

    let sql_manifest = ResourceManifest {
        api_version: "gcp.everyd.dev/v1".to_string(),
        kind: "CloudSqlInstance".to_string(),
        metadata: Metadata {
            name: args.instance.clone(),
            namespace: Some(args.name.clone()),
            approval: ApprovalMode::OnDrift,
            on_delete: OnDelete::Retain,
            state_store: true,
            ..Metadata::default()
        },
        spec: json!({
            "project": project,
            "region": args.gcp_region,
            "engine": "POSTGRES_17",
            "tier": args.tier,
            "highAvailability": !args.no_ha,
            "iamAuth": true,
            "requireSsl": true,
            "connectorOnly": true,
        }),
    };

    Ok(LoadedFolder {
        config: FolderConfig {
            name: args.name.clone(),
            namespace: Some(args.name.clone()),
        },
        resources: vec![ns_manifest, sql_manifest],
    })
}

fn ensure_no_existing_manifests(dir: &Path) -> Result<()> {
    for name in ["everyd.yaml", "resources.yaml"] {
        let path = dir.join(name);
        if path.exists() {
            bail!(
                "{} already exists; refusing to overwrite with --write",
                path.display()
            );
        }
    }
    Ok(())
}

fn write_bootstrap_manifests(dir: &Path, folder: &LoadedFolder) -> Result<()> {
    ensure_no_existing_manifests(dir)?;
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create directory {}", dir.display()))?;

    let everyd_yaml = serde_yaml_ng::to_string(&folder.config)
        .context("failed to serialize generated everyd.yaml")?;
    std::fs::write(dir.join("everyd.yaml"), everyd_yaml)
        .with_context(|| format!("failed to write {}", dir.join("everyd.yaml").display()))?;

    let mut docs = Vec::with_capacity(folder.resources.len());
    for resource in &folder.resources {
        let doc = serde_yaml_ng::to_string(resource).with_context(|| {
            format!(
                "failed to serialize generated manifest for {}",
                resource.short_ref()
            )
        })?;
        docs.push(doc);
    }
    std::fs::write(dir.join("resources.yaml"), docs.join("---\n"))
        .with_context(|| format!("failed to write {}", dir.join("resources.yaml").display()))?;
    Ok(())
}

fn print_changes_markdown(changes: &[StoredChange]) {
    if changes.is_empty() {
        println!("### Everyd sync: no changes\n");
        return;
    }
    println!("### Everyd proposed Changes\n");
    println!("| Change | Target | Reason | Action | Decision | Phase | Hash |");
    println!("|---|---|---|---|---|---|---|");
    for ch in changes {
        let action = if ch.destructive {
            format!("**{} (destructive)**", ch.action)
        } else {
            ch.action.clone()
        };
        let short_hash: String = ch.hash.chars().take(19).collect();
        println!(
            "| `{}` | `{}` | {} | {} | {} | {} | `{}` |",
            ch.name, ch.target_ref, ch.reason, action, ch.decision, ch.phase, short_hash
        );
    }
}
