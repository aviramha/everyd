use crate::model::{
    ChangeAction, ChangeDecision, ChangePhase, ChangeReason, Metadata, ResourceManifest,
    StoredChange, StoredResource,
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgPoolOptions};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
}

pub struct UpsertChangeInput<'a> {
    pub target_id: Uuid,
    pub target_name: &'a str,
    pub namespace: &'a str,
    pub batch_id: Uuid,
    pub reason: ChangeReason,
    pub action: ChangeAction,
    pub destructive: bool,
    pub proposed_spec: Option<&'a Value>,
    pub diff: &'a Value,
    pub hash: &'a str,
    pub decision: ChangeDecision,
    pub actor: &'a str,
}

impl Store {
    pub async fn connect(database_url: &str) -> Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .connect(database_url)
            .await
            .context("failed to connect to PostgreSQL")?;
        Ok(Self { pool })
    }

    pub async fn migrate(&self) -> Result<()> {
        sqlx::migrate!("./migrations")
            .run(&self.pool)
            .await
            .context("failed to run PostgreSQL migrations")?;
        Ok(())
    }

    async fn next_revision(tx: &mut Transaction<'_, Postgres>) -> Result<i64> {
        let row = sqlx::query(
            "UPDATE revisions SET current = current + 1 WHERE id = 1 RETURNING current",
        )
        .fetch_one(&mut **tx)
        .await?;
        Ok(row.get::<i64, _>("current"))
    }

    /// Inserts a newly discovered resource (with empty approved `spec` if gated, or full `spec` if auto-approved)
    /// or returns the existing stored resource without overwriting approved `spec`.
    pub async fn ensure_resource(
        &self,
        manifest: &ResourceManifest,
        owner: &str,
        initial_spec: &Value,
        initial_ready: bool,
    ) -> Result<StoredResource> {
        if let Some(existing) = self
            .get_resource_by_key(
                &manifest.api_version,
                &manifest.kind,
                manifest.metadata.namespace.as_deref(),
                &manifest.metadata.name,
            )
            .await?
        {
            if existing.owner != owner {
                bail!(
                    "resource {} is already owned by `{}` (cannot be managed by `{owner}`)",
                    existing.short_ref(),
                    existing.owner
                );
            }
            return Ok(existing);
        }

        let mut tx = self.pool.begin().await?;
        let rev = Self::next_revision(&mut tx).await?;
        let id = Uuid::now_v7();
        let meta_json = serde_json::to_value(&manifest.metadata)?;

        sqlx::query(
            "INSERT INTO resources (id, api_version, kind, namespace, name, owner, metadata, spec, ready, revision)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(id)
        .bind(&manifest.api_version)
        .bind(&manifest.kind)
        .bind(&manifest.metadata.namespace)
        .bind(&manifest.metadata.name)
        .bind(owner)
        .bind(&meta_json)
        .bind(initial_spec)
        .bind(initial_ready)
        .bind(rev)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        self.get_resource_by_id(id)
            .await?
            .context("inserted resource disappeared")
    }

    /// Updates a resource's metadata/spec atomically with its `resource_deps` edges.
    pub async fn commit_approved_spec(
        &self,
        resource_id: Uuid,
        metadata: &Metadata,
        spec: &Value,
        dep_ids: &BTreeSet<Uuid>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let rev = Self::next_revision(&mut tx).await?;
        let meta_json = serde_json::to_value(metadata)?;

        sqlx::query(
            "UPDATE resources
             SET metadata = $2, spec = $3, generation = generation + 1, revision = $4, updated_at = now()
             WHERE id = $1",
        )
        .bind(resource_id)
        .bind(&meta_json)
        .bind(spec)
        .bind(rev)
        .execute(&mut *tx)
        .await?;

        Self::replace_deps(&mut tx, resource_id, dep_ids).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn sync_deps(&self, resource_id: Uuid, dep_ids: &BTreeSet<Uuid>) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        Self::replace_deps(&mut tx, resource_id, dep_ids).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn replace_deps(
        tx: &mut Transaction<'_, Postgres>,
        resource_id: Uuid,
        dep_ids: &BTreeSet<Uuid>,
    ) -> Result<()> {
        sqlx::query("DELETE FROM resource_deps WHERE resource_id = $1")
            .bind(resource_id)
            .execute(&mut **tx)
            .await?;

        for dep_id in dep_ids {
            if *dep_id == resource_id {
                continue;
            }
            sqlx::query(
                "INSERT INTO resource_deps (resource_id, depends_on_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(resource_id)
            .bind(dep_id)
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    /// Updates observed state. Steady-state no-ops only touch `last_observed_at` without locking `revisions`.
    pub async fn record_observation(
        &self,
        resource: &StoredResource,
        external_id: Option<&str>,
        observed: Option<&Value>,
        status: &Value,
        ready: bool,
    ) -> Result<()> {
        let changed = resource.observed.as_ref() != observed
            || &resource.status != status
            || resource.ready != ready
            || resource.external_id.as_deref() != external_id;

        if !changed {
            sqlx::query("UPDATE resources SET last_observed_at = now() WHERE id = $1")
                .bind(resource.id)
                .execute(&self.pool)
                .await?;
            return Ok(());
        }

        let mut tx = self.pool.begin().await?;
        let rev = Self::next_revision(&mut tx).await?;
        sqlx::query(
            "UPDATE resources
             SET external_id = $2, observed = $3, status = $4, ready = $5,
                 revision = $6, last_observed_at = now(), updated_at = now()
             WHERE id = $1",
        )
        .bind(resource.id)
        .bind(external_id)
        .bind(observed)
        .bind(status)
        .bind(ready)
        .bind(rev)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn delete_resource(&self, resource_id: Uuid) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let _ = Self::next_revision(&mut tx).await?;
        sqlx::query("DELETE FROM resources WHERE id = $1")
            .bind(resource_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn get_resource_by_id(&self, id: Uuid) -> Result<Option<StoredResource>> {
        let row = sqlx::query(
            "SELECT id, api_version, kind, namespace, name, owner, metadata, spec, observed, status,
                    external_id, ready, generation, revision, last_observed_at
             FROM resources WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|r| decode_resource(&r)).transpose()
    }

    pub async fn get_resource_by_key(
        &self,
        api_version: &str,
        kind: &str,
        namespace: Option<&str>,
        name: &str,
    ) -> Result<Option<StoredResource>> {
        let row = match namespace {
            Some(ns) => {
                sqlx::query(
                    "SELECT id, api_version, kind, namespace, name, owner, metadata, spec, observed, status,
                            external_id, ready, generation, revision, last_observed_at
                     FROM resources
                     WHERE api_version = $1 AND kind = $2 AND namespace = $3 AND name = $4",
                )
                .bind(api_version)
                .bind(kind)
                .bind(ns)
                .bind(name)
                .fetch_optional(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT id, api_version, kind, namespace, name, owner, metadata, spec, observed, status,
                            external_id, ready, generation, revision, last_observed_at
                     FROM resources
                     WHERE api_version = $1 AND kind = $2 AND namespace IS NULL AND name = $3",
                )
                .bind(api_version)
                .bind(kind)
                .bind(name)
                .fetch_optional(&self.pool)
                .await?
            }
        };
        row.map(|r| decode_resource(&r)).transpose()
    }

    pub async fn list_resources(
        &self,
        namespace: Option<&str>,
        owner: Option<&str>,
    ) -> Result<Vec<StoredResource>> {
        let rows = match (namespace, owner) {
            (Some(ns), Some(own)) => {
                sqlx::query(
                    "SELECT id, api_version, kind, namespace, name, owner, metadata, spec, observed, status,
                            external_id, ready, generation, revision, last_observed_at
                     FROM resources WHERE namespace = $1 AND owner = $2 ORDER BY kind, name",
                )
                .bind(ns)
                .bind(own)
                .fetch_all(&self.pool)
                .await?
            }
            (Some(ns), None) => {
                sqlx::query(
                    "SELECT id, api_version, kind, namespace, name, owner, metadata, spec, observed, status,
                            external_id, ready, generation, revision, last_observed_at
                     FROM resources WHERE namespace = $1 ORDER BY kind, name",
                )
                .bind(ns)
                .fetch_all(&self.pool)
                .await?
            }
            (None, Some(own)) => {
                sqlx::query(
                    "SELECT id, api_version, kind, namespace, name, owner, metadata, spec, observed, status,
                            external_id, ready, generation, revision, last_observed_at
                     FROM resources WHERE owner = $1 ORDER BY namespace NULLS FIRST, kind, name",
                )
                .bind(own)
                .fetch_all(&self.pool)
                .await?
            }
            (None, None) => {
                sqlx::query(
                    "SELECT id, api_version, kind, namespace, name, owner, metadata, spec, observed, status,
                            external_id, ready, generation, revision, last_observed_at
                     FROM resources ORDER BY namespace NULLS FIRST, kind, name",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.iter().map(decode_resource).collect()
    }

    /// Upserts the single active Change for `target_id` using the partial unique index `changes_one_active`.
    /// When `hash` changes, PostgreSQL atomically resets `decision` (invalidating any stale approval).
    pub async fn upsert_change(&self, input: &UpsertChangeInput<'_>) -> Result<StoredChange> {
        let id = Uuid::now_v7();
        let short = &id.simple().to_string()[24..];
        let name = format!("{}-{short}", input.target_name);
        let decision_str = input.decision.as_str();
        let approved_by = if input.decision == ChangeDecision::Approved {
            Some(input.actor)
        } else {
            None
        };

        let row = sqlx::query(
            "INSERT INTO changes (
                 id, name, namespace, target_id, batch_id, reason, action, destructive,
                 proposed_spec, diff, hash, decision, phase, actor, approved_by, approved_at
             )
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 'waiting', $13, $14,
                     CASE WHEN $12 = 'approved' THEN now() ELSE NULL END)
             ON CONFLICT (target_id) WHERE phase IN ('waiting', 'running')
             DO UPDATE SET
                 batch_id = EXCLUDED.batch_id,
                 reason = EXCLUDED.reason,
                 action = EXCLUDED.action,
                 destructive = EXCLUDED.destructive,
                 proposed_spec = EXCLUDED.proposed_spec,
                 diff = EXCLUDED.diff,
                 hash = EXCLUDED.hash,
                 decision = CASE
                     WHEN changes.hash <> EXCLUDED.hash THEN EXCLUDED.decision
                     WHEN changes.decision = 'pending' AND EXCLUDED.decision = 'approved' THEN 'approved'
                     ELSE changes.decision
                 END,
                 approved_by = CASE
                     WHEN changes.hash <> EXCLUDED.hash THEN EXCLUDED.approved_by
                     WHEN changes.decision = 'pending' AND EXCLUDED.decision = 'approved' THEN EXCLUDED.approved_by
                     ELSE changes.approved_by
                 END,
                 approved_at = CASE
                     WHEN changes.hash <> EXCLUDED.hash THEN EXCLUDED.approved_at
                     WHEN changes.decision = 'pending' AND EXCLUDED.decision = 'approved' THEN EXCLUDED.approved_at
                     ELSE changes.approved_at
                 END,
                 updated_at = now()
             RETURNING id",
        )
        .bind(id)
        .bind(&name)
        .bind(input.namespace)
        .bind(input.target_id)
        .bind(input.batch_id)
        .bind(input.reason.as_str())
        .bind(input.action.as_str())
        .bind(input.destructive)
        .bind(input.proposed_spec)
        .bind(input.diff)
        .bind(input.hash)
        .bind(decision_str)
        .bind(input.actor)
        .bind(approved_by)
        .fetch_one(&self.pool)
        .await?;

        let change_id: Uuid = row.get("id");
        self.get_change_by_id(change_id)
            .await?
            .context("upserted Change disappeared")
    }

    /// Dependency-aware `FOR UPDATE OF c SKIP LOCKED` claim:
    /// - For `create`/`update`/`replace`, claims only when all dependencies are ready with no active Changes.
    /// - For `delete`, reverses the edge so nothing is deleted while dependents still exist.
    pub async fn claim_next_approved_change(
        &self,
        lease_seconds: i64,
    ) -> Result<Option<StoredChange>> {
        let row = sqlx::query(
            "WITH next_change AS (
                 SELECT c.id
                 FROM changes c
                 WHERE c.decision = 'approved'
                   AND c.phase = 'waiting'
                   AND (c.lease_until IS NULL OR c.lease_until < now())
                   AND (
                       (c.action <> 'delete' AND NOT EXISTS (
                           SELECT 1
                           FROM resource_deps d
                           JOIN resources dep ON dep.id = d.depends_on_id
                           WHERE d.resource_id = c.target_id
                             AND (
                                 dep.ready = FALSE
                                 OR EXISTS (
                                     SELECT 1 FROM changes dc
                                     WHERE dc.target_id = dep.id
                                       AND dc.phase IN ('waiting', 'running')
                                 )
                             )
                       ))
                       OR
                       (c.action = 'delete' AND NOT EXISTS (
                           SELECT 1
                           FROM resource_deps d
                           WHERE d.depends_on_id = c.target_id
                       ))
                   )
                 ORDER BY c.created_at
                 FOR UPDATE OF c SKIP LOCKED
                 LIMIT 1
             )
             UPDATE changes c
             SET phase = 'running',
                 lease_epoch = c.lease_epoch + 1,
                 lease_until = now() + make_interval(secs => $1::double precision),
                 updated_at = now()
             FROM next_change nc
             WHERE c.id = nc.id
             RETURNING c.id",
        )
        .bind(lease_seconds)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        let id: Uuid = row.get("id");
        self.get_change_by_id(id).await
    }

    /// Persists crash-safety create intent key before calling `Operator::create`.
    pub async fn record_create_intent(
        &self,
        change_id: Uuid,
        lease_epoch: i64,
        intent_key: &str,
    ) -> Result<()> {
        let res = sqlx::query(
            "UPDATE changes
             SET create_intent_key = $3, updated_at = now()
             WHERE id = $1 AND lease_epoch = $2 AND phase = 'running'",
        )
        .bind(change_id)
        .bind(lease_epoch)
        .bind(intent_key)
        .execute(&self.pool)
        .await?;

        if res.rows_affected() == 0 {
            bail!("lost lease while recording create intent for Change {change_id}");
        }
        Ok(())
    }

    /// Completes a leased Change with fencing token (`lease_epoch`) + `hash` CAS, and archives it to `changes_history`.
    pub async fn finish_change(
        &self,
        change: &StoredChange,
        final_phase: ChangePhase,
        error: Option<&str>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let res = sqlx::query(
            "UPDATE changes
             SET phase = $4, error = $5, lease_until = NULL, updated_at = now()
             WHERE id = $1
               AND lease_epoch = $2
               AND hash = $3
               AND decision = 'approved'",
        )
        .bind(change.id)
        .bind(change.lease_epoch)
        .bind(&change.hash)
        .bind(final_phase.as_str())
        .bind(error)
        .execute(&mut *tx)
        .await?;

        if res.rows_affected() == 0 {
            bail!(
                "CAS failed completing Change {} (lease expired or hash changed)",
                change.name
            );
        }

        Self::archive_change(&mut tx, change.id).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn archive_change(tx: &mut Transaction<'_, Postgres>, change_id: Uuid) -> Result<()> {
        sqlx::query(
            "INSERT INTO changes_history (
                 id, name, namespace, target_id, batch_id, reason, action, destructive,
                 proposed_spec, diff, hash, decision, phase, actor, approved_by, approved_at, error, created_at
             )
             SELECT id, name, namespace, target_id, batch_id, reason, action, destructive,
                    proposed_spec, diff, hash, decision, phase, actor, approved_by, approved_at, error, created_at
             FROM changes
             WHERE id = $1",
        )
        .bind(change_id)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    /// Approves a pending Change (or batch), atomically committing `proposedSpec` into `resources.spec` for `reason = apply`.
    pub async fn approve_changes(
        &self,
        namespace: Option<&str>,
        name: Option<&str>,
        batch_id: Option<Uuid>,
        expected_hash: Option<&str>,
        actor: &str,
    ) -> Result<Vec<StoredChange>> {
        let candidates = self
            .find_pending_changes(namespace, name, batch_id, expected_hash)
            .await?;
        if candidates.is_empty() {
            bail!("no matching pending Change found");
        }

        let mut tx = self.pool.begin().await?;
        let mut updated_ids = Vec::with_capacity(candidates.len());

        for ch in &candidates {
            if ch.reason == ChangeReason::Apply.as_str()
                && let Some(proposed) = &ch.proposed_spec
            {
                let rev = Self::next_revision(&mut tx).await?;
                sqlx::query(
                    "UPDATE resources
                     SET spec = $2, generation = generation + 1, revision = $3, updated_at = now()
                     WHERE id = $1",
                )
                .bind(ch.target_id)
                .bind(proposed)
                .bind(rev)
                .execute(&mut *tx)
                .await?;
            }

            let res = sqlx::query(
                "UPDATE changes
                 SET decision = 'approved', approved_by = $3, approved_at = now(), updated_at = now()
                 WHERE id = $1 AND hash = $2 AND decision = 'pending' AND phase = 'waiting'",
            )
            .bind(ch.id)
            .bind(&ch.hash)
            .bind(actor)
            .execute(&mut *tx)
            .await?;

            if res.rows_affected() == 0 {
                bail!("Change {} changed concurrently while approving", ch.name);
            }
            updated_ids.push(ch.id);
        }

        tx.commit().await?;

        let mut out = Vec::with_capacity(updated_ids.len());
        for id in updated_ids {
            if let Some(ch) = self.get_change_by_id(id).await? {
                out.push(ch);
            }
        }
        Ok(out)
    }

    /// Rejects a pending `apply` Change without modifying target `resource.spec`.
    pub async fn reject_changes(
        &self,
        namespace: Option<&str>,
        name: Option<&str>,
        batch_id: Option<Uuid>,
        expected_hash: Option<&str>,
        actor: &str,
    ) -> Result<Vec<StoredChange>> {
        let candidates = self
            .find_pending_changes(namespace, name, batch_id, expected_hash)
            .await?;
        if candidates.is_empty() {
            bail!("no matching pending Change found");
        }

        let mut tx = self.pool.begin().await?;
        let mut updated_ids = Vec::with_capacity(candidates.len());

        for ch in &candidates {
            if ch.reason == ChangeReason::Drift.as_str() {
                bail!(
                    "Change {} is drift; use `everyctl approve` to revert or `everyctl accept` to adopt live state",
                    ch.name
                );
            }
            let res = sqlx::query(
                "UPDATE changes
                 SET decision = 'rejected', phase = 'rejected', approved_by = $3, approved_at = now(), updated_at = now()
                 WHERE id = $1 AND hash = $2 AND decision = 'pending' AND phase = 'waiting'",
            )
            .bind(ch.id)
            .bind(&ch.hash)
            .bind(actor)
            .execute(&mut *tx)
            .await?;

            if res.rows_affected() == 0 {
                bail!("Change {} changed concurrently while rejecting", ch.name);
            }
            Self::archive_change(&mut tx, ch.id).await?;
            updated_ids.push(ch.id);
        }

        tx.commit().await?;

        let mut out = Vec::with_capacity(updated_ids.len());
        for id in updated_ids {
            if let Some(ch) = self.get_change_by_id(id).await? {
                out.push(ch);
            }
        }
        Ok(out)
    }

    /// Accepts a pending `drift` Change, copying `status.observed` into `resource.spec` and closing the Change.
    pub async fn accept_drift_changes(
        &self,
        namespace: Option<&str>,
        name: Option<&str>,
        batch_id: Option<Uuid>,
        expected_hash: Option<&str>,
        actor: &str,
    ) -> Result<Vec<StoredChange>> {
        let candidates = self
            .find_pending_changes(namespace, name, batch_id, expected_hash)
            .await?;
        if candidates.is_empty() {
            bail!("no matching pending drift Change found");
        }

        let mut tx = self.pool.begin().await?;
        let mut updated_ids = Vec::with_capacity(candidates.len());

        for ch in &candidates {
            if ch.reason != ChangeReason::Drift.as_str() {
                bail!(
                    "Change {} has reason `{}`; `accept` only applies to `drift` Changes",
                    ch.name,
                    ch.reason
                );
            }

            let rev = Self::next_revision(&mut tx).await?;
            sqlx::query(
                "UPDATE resources
                 SET spec = COALESCE(observed, spec), generation = generation + 1, revision = $2, updated_at = now()
                 WHERE id = $1",
            )
            .bind(ch.target_id)
            .bind(rev)
            .execute(&mut *tx)
            .await?;

            let res = sqlx::query(
                "UPDATE changes
                 SET decision = 'accepted', phase = 'applied', approved_by = $3, approved_at = now(), updated_at = now()
                 WHERE id = $1 AND hash = $2 AND decision = 'pending' AND phase = 'waiting'",
            )
            .bind(ch.id)
            .bind(&ch.hash)
            .bind(actor)
            .execute(&mut *tx)
            .await?;

            if res.rows_affected() == 0 {
                bail!("Change {} changed concurrently while accepting", ch.name);
            }
            Self::archive_change(&mut tx, ch.id).await?;
            updated_ids.push(ch.id);
        }

        tx.commit().await?;

        let mut out = Vec::with_capacity(updated_ids.len());
        for id in updated_ids {
            if let Some(ch) = self.get_change_by_id(id).await? {
                out.push(ch);
            }
        }
        Ok(out)
    }

    async fn find_pending_changes(
        &self,
        namespace: Option<&str>,
        name: Option<&str>,
        batch_id: Option<Uuid>,
        expected_hash: Option<&str>,
    ) -> Result<Vec<StoredChange>> {
        let all = self.list_changes(namespace, true).await?;
        let clean_name = name.map(|n| n.strip_prefix("Change/").unwrap_or(n));
        let filtered: Vec<StoredChange> = all
            .into_iter()
            .filter(|ch| clean_name.is_none_or(|n| ch.name == n))
            .filter(|ch| batch_id.is_none_or(|b| ch.batch_id == b))
            .filter(|ch| expected_hash.is_none_or(|h| ch.hash == h))
            .collect();
        Ok(filtered)
    }

    pub async fn get_change_by_id(&self, id: Uuid) -> Result<Option<StoredChange>> {
        let row = sqlx::query(
            "SELECT c.id, c.name, c.namespace, c.target_id,
                    r.kind || '/' || r.name AS target_ref,
                    c.batch_id, c.reason, c.action, c.destructive, c.proposed_spec, c.diff,
                    c.hash, c.decision, c.phase, c.lease_epoch, c.create_intent_key,
                    c.actor, c.approved_by, c.error, c.created_at
             FROM changes c
             JOIN resources r ON r.id = c.target_id
             WHERE c.id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(decode_change))
    }

    pub async fn list_changes(
        &self,
        namespace: Option<&str>,
        pending_only: bool,
    ) -> Result<Vec<StoredChange>> {
        let rows = match (namespace, pending_only) {
            (Some(ns), true) => {
                sqlx::query(
                    "SELECT c.id, c.name, c.namespace, c.target_id,
                            r.kind || '/' || r.name AS target_ref,
                            c.batch_id, c.reason, c.action, c.destructive, c.proposed_spec, c.diff,
                            c.hash, c.decision, c.phase, c.lease_epoch, c.create_intent_key,
                            c.actor, c.approved_by, c.error, c.created_at
                     FROM changes c
                     JOIN resources r ON r.id = c.target_id
                     WHERE c.namespace = $1 AND c.decision = 'pending' AND c.phase = 'waiting'
                     ORDER BY c.created_at DESC",
                )
                .bind(ns)
                .fetch_all(&self.pool)
                .await?
            }
            (Some(ns), false) => {
                sqlx::query(
                    "SELECT c.id, c.name, c.namespace, c.target_id,
                            r.kind || '/' || r.name AS target_ref,
                            c.batch_id, c.reason, c.action, c.destructive, c.proposed_spec, c.diff,
                            c.hash, c.decision, c.phase, c.lease_epoch, c.create_intent_key,
                            c.actor, c.approved_by, c.error, c.created_at
                     FROM changes c
                     JOIN resources r ON r.id = c.target_id
                     WHERE c.namespace = $1
                     ORDER BY c.created_at DESC",
                )
                .bind(ns)
                .fetch_all(&self.pool)
                .await?
            }
            (None, true) => {
                sqlx::query(
                    "SELECT c.id, c.name, c.namespace, c.target_id,
                            r.kind || '/' || r.name AS target_ref,
                            c.batch_id, c.reason, c.action, c.destructive, c.proposed_spec, c.diff,
                            c.hash, c.decision, c.phase, c.lease_epoch, c.create_intent_key,
                            c.actor, c.approved_by, c.error, c.created_at
                     FROM changes c
                     JOIN resources r ON r.id = c.target_id
                     WHERE c.decision = 'pending' AND c.phase = 'waiting'
                     ORDER BY c.created_at DESC",
                )
                .fetch_all(&self.pool)
                .await?
            }
            (None, false) => {
                sqlx::query(
                    "SELECT c.id, c.name, c.namespace, c.target_id,
                            r.kind || '/' || r.name AS target_ref,
                            c.batch_id, c.reason, c.action, c.destructive, c.proposed_spec, c.diff,
                            c.hash, c.decision, c.phase, c.lease_epoch, c.create_intent_key,
                            c.actor, c.approved_by, c.error, c.created_at
                     FROM changes c
                     JOIN resources r ON r.id = c.target_id
                     ORDER BY c.created_at DESC",
                )
                .fetch_all(&self.pool)
                .await?
            }
        };
        Ok(rows.iter().map(decode_change).collect())
    }
}

fn decode_resource(row: &sqlx::postgres::PgRow) -> Result<StoredResource> {
    let meta_val: Value = row.get("metadata");
    let metadata: Metadata = serde_json::from_value(meta_val)?;
    Ok(StoredResource {
        id: row.get("id"),
        api_version: row.get("api_version"),
        kind: row.get("kind"),
        namespace: row.get("namespace"),
        name: row.get("name"),
        owner: row.get("owner"),
        metadata,
        spec: row.get("spec"),
        observed: row.get("observed"),
        status: row.get("status"),
        external_id: row.get("external_id"),
        ready: row.get("ready"),
        generation: row.get("generation"),
        revision: row.get("revision"),
        last_observed_at: row.get::<Option<DateTime<Utc>>, _>("last_observed_at"),
    })
}

fn decode_change(row: &sqlx::postgres::PgRow) -> StoredChange {
    StoredChange {
        id: row.get("id"),
        name: row.get("name"),
        namespace: row.get("namespace"),
        target_id: row.get("target_id"),
        target_ref: row.get("target_ref"),
        batch_id: row.get("batch_id"),
        reason: row.get("reason"),
        action: row.get("action"),
        destructive: row.get("destructive"),
        proposed_spec: row.get("proposed_spec"),
        diff: row.get("diff"),
        hash: row.get("hash"),
        decision: row.get("decision"),
        phase: row.get("phase"),
        lease_epoch: row.get("lease_epoch"),
        create_intent_key: row.get("create_intent_key"),
        actor: row.get("actor"),
        approved_by: row.get("approved_by"),
        error: row.get("error"),
        created_at: row.get("created_at"),
    }
}
