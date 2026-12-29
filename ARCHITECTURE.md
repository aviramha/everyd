# Architecture (v1 MVP)

Minimal design for v1: a **one-shot CLI/CI engine backed directly by PostgreSQL** — **no API server and no always-on compute**. You bootstrap PostgreSQL once from your machine, and CI connects to that PostgreSQL for one-shot runs. The exact same PostgreSQL schema, `Change` model and 5-call operator contract extend directly to the continuous distributed `everyd` server in v2 (see [FUTURE.md](FUTURE.md)).

```text
  1. Laptop (once): everyctl bootstrap  ──► creates PostgreSQL & adopts it into itself
  2. CI (per PR / merge / cron):
         │
         ▼
  ┌─ everyctl (one-shot engine, no API) ───────┐
  │  reads manifests, observes live state,     │
  │  proposes / approves / applies Changes     │
  └──────┬─────────────────────────────┬───────┘
         │ TLS                         │ subprocesses (native CI OIDC / env creds)
         ▼                             ▼
     PostgreSQL                    Operators
   (resources, deps,        (AWS, K8s, Docker, SaaS...)
    changes, history)
```

## Bootstrap PostgreSQL and one-shot sync

### 1. Canonical state store (`bootstrap` & `sync` read the same manifest)

One `stateStore: true` resource in your manifests (e.g. `CloudSqlInstance/everyd-state` in [examples/ci/resources.yaml](examples/ci/resources.yaml)) is the single source of truth for **both** provisioning the database and connecting to it — no manual `EVERYD_DATABASE_URL` handoff to CI:

- **Bootstrap (once, from your machine):**
  ```console
  $ everyctl bootstrap ./examples/ci
  ```
  1. Finds the resource marked `metadata.stateStore: true` (`onDelete: retain`) and provisions it (along with its IAM users and WIF bindings) using your machine's native identity (Google ADC).
  2. Derives its canonical connection address directly from the resource (for Cloud SQL: `cloudsql://<project>:<region>:<name>/everyd?auth=gcp-iam`, resolved via the Cloud SQL Connector using IAM — or via `Find(key)` for non-deterministic endpoints), runs schema migrations, and adopts the bootstrapped resources into PostgreSQL.
  3. If your laptop dies mid-bootstrap, rerunning adopts existing objects via `Find(key)`.
- **Connect (every subsequent laptop or CI run):** `everyctl sync ./examples/ci` reads the exact same `stateStore: true` manifest (and `kmsKey` in `everyd.yaml`), resolves the database endpoint automatically, and authenticates with ambient OIDC/ADC (`EVERYD_DATABASE_URL` is only needed as an optional override).

### 2. One-shot sync from CI (`everyctl sync`)

Instead of running a daemon or API server, CI (or a developer) runs `everyctl` directly against PostgreSQL on each PR, merge, or schedule:

- **`everyctl sync --propose`** (PRs & scheduled drift checks):
  1. Loads manifests from the folder and compares against `resources` in PostgreSQL.
  2. Runs operators to `Observe` current external state and updates `status.observed`.
  3. Upserts `Change` resources for every desired-state diff (`reason: apply` / `delete`) and every external mismatch (`reason: drift`), prints a summary (or PR comment), and exits.
- **`everyctl sync --apply`** (on merge):
  1. Runs the same observe/diff step so nothing runs on stale state.
  2. Auto-approves non-destructive `Change`s on `approval: auto` resources; pauses on any `destructive: true` or `approval: always` / `onDrift` `Change` unless explicitly approved (`everyctl approve`).
  3. Claims and executes `approved` `Change`s in dependency order (waiting for async `Observe` readiness), updates `status.observed`, and exits.
- **`--local`**: uses a temporary local PostgreSQL under `~/.everyd` so anyone can try the loop on a laptop with zero setup.

Because PostgreSQL handles locking and fencing, overlapping CI runs are safe and never step on each other.

## Resource model

Every resource uses the Kubernetes 4-key shape: `apiVersion`, `kind`, `metadata`, `spec` (plus engine-managed `status`, `generation`, `resourceVersion`). Every kind is strictly either **global** (`(kind, name)`) or **namespaced** (`(kind, namespace, name)`). Operators register schemas; Everyd does not implement the Kubernetes API.

**Two v1 core kinds** (`core.everyd.dev/v1`):

| Kind | Scope | Purpose |
|---|---|---|
| `Namespace` | Global | Isolation boundary with labels (e.g. `env: staging`, `env: prod`) |
| `Change` | Namespaced | First-class proposed/executed external mutation (unifies plan, drift, approval and audit) |

*(RBAC kinds — `ClusterRole`, `ClusterRoleBinding`, `Role`, `RoleBinding` — arrive with the multi-user `everyd` server in v2; in v1, Git repo permissions and CI OIDC roles enforce access.)*

**Metadata control fields:**
- `approval`: `auto` (default: auto-approve non-destructive changes on `--apply`), `onDrift` (require explicit approval/accept for external drift), or `always`. Destructive changes (`delete` / `replace`) always require approval.
- `onDelete`: `delete` (default) or `retain` (unmanage without deleting externally — required on the bootstrapped PostgreSQL).
- `stateStore`: `true` on the PostgreSQL resource that `everyctl bootstrap` provisions and initializes.
- `dependsOn`: explicit ordering when no reference links two resources.

**References:** typed CEL `${ref("Kind/name").status.field}` extracts dependencies statically to order creates and reverse-order deletes without text templating.

## First-class `Change` loop

Every external mutation is a `Change` resource in PostgreSQL. **`resource.spec` is always the approved desired state**, and **`resource.status.observed` is always live reality**:

```yaml
apiVersion: core.everyd.dev/v1
kind: Change
metadata:
  name: rds-orders-0042
  namespace: shop-prod
  labels:
    batch: apply-8f3a
spec:
  target: RdsInstance/orders
  reason: apply                   # apply | drift | delete
  action: replace                 # create | update | replace | delete
  destructive: true
  proposedSpec:                   # set for pending apply; committed to target spec on approve
    version: "17"
  diff:
    spec.version: "16 -> 17"
  hash: sha256:9f2c...            # binds exact spec + observed state
  decision: pending               # apply: approved|rejected; drift: approved|accepted
status:
  phase: waiting                  # waiting | running | applied | rejected | failed | stale
```

- **Apply (`reason: apply` / `delete`):**
  - Auto-approved changes atomically commit `resource.spec` (and `resource_deps`) + insert an `approved` `Change` in one transaction.
  - Gated/destructive changes leave `resource.spec` untouched and hold `proposedSpec` on the `pending` `Change`.
  - **`approve`** atomically commits `proposedSpec` into `resource.spec` and marks the `Change` `approved`; **`reject`** closes the `Change` while leaving `resource.spec` untouched (matching live reality, no loop).
- **Drift (`reason: drift`):**
  - Operators compare `resource.spec` vs live state (diffing only declared `spec` fields so unmanaged fields stay untouched).
  - **`approve`** reverts live state back to `resource.spec`; **`accept`** updates `resource.spec` to match `status.observed` and closes the `Change`.
- **Execute:** operators **only** execute `decision: approved` `Change`s, re-checking `hash` so stale approvals never run.

## Storage (PostgreSQL)

Built from day one with the exact schema v2's continuous server will share — four native PostgreSQL patterns that run a distributed DAG with no central scheduler:

- **Revisions & history:** desired-state and observed changes increment one global counter row (so v2 watches never miss events); steady-state `Observe` no-ops only update `last_observed_at` without locking the counter row.
- **One active `Change` per target (partial unique index):**
  ```sql
  CREATE UNIQUE INDEX changes_one_active
    ON changes (target_id)
    WHERE phase IN ('waiting', 'running');
  ```
  Guarantees at most one active `Change` per resource. Upserting with `ON CONFLICT ... DO UPDATE` checks `EXCLUDED.hash <> changes.hash` and resets `decision = 'pending'` automatically in the same atomic statement. Completed `Change`s drop out of the index and archive into a time-partitioned `changes_history` table for clean retention without `VACUUM` bloat.
- **Dependency-aware `FOR UPDATE SKIP LOCKED`:** statically extracted `${ref(...)}` and `dependsOn` edges live in `resource_deps (resource_id, depends_on_id)`. `everyctl` (and v2 workers) claim `decision = 'approved' AND phase = 'waiting'` rows only when `NOT EXISTS` an unready or actively-changing dependency (reversing the edge for `action = 'delete'` so nothing is deleted while dependents exist).
- **Fencing token (`lease_epoch`) + `hash` CAS:** claiming a `Change` increments `lease_epoch` and sets `lease_until` (no DB transaction stays open during external API calls). Committing checks `WHERE id = $1 AND lease_epoch = $2 AND hash = $3 AND decision = 'approved'`, so a timed-out/concurrent CI run or stale approval is rejected by PostgreSQL (0 rows updated).
- **Batching, SQL queryability & encryption:** `batch_id UUID` groups all `Change`s from one PR/run for atomic approval; GIN-indexed `JSONB` makes all resources and diffs queryable in SQL; schema fields marked `sensitive: true` are envelope-encrypted at rest (KMS or `EVERYD_ENCRYPTION_KEY`) and redacted from `Change.spec.diff`, CI logs and history.

## Operators and crash safety

Operators are local subprocesses implementing five calls; the engine owns dependency ordering, leases, retries, rate limits and `Change` gating:

```text
Observe(id) -> spec, status, ready
Create(key, want) -> id
Update(id, want)
Delete(id)
Find(key) -> id
```

- **Crash safety:** before creating an external object, the engine (1) writes create intent on the `Change`, (2) calls `Create(key, want)` with an idempotency key/marker, (3) stores the returned external ID. If a CI runner is killed mid-create, the next run calls `Find(key)` to adopt the object instead of creating a duplicate. If an operator declares its API supports neither keys nor lookup, the engine pauses for a human.
- **Async readiness:** `Create`, `Update` and `Delete` return once accepted; the engine polls `Observe` with backoff until `ready: true`.
- **Destructive detection:** schema marks `replace: true` fields (plus optional custom operator classification) so they always emit `destructive: true` `Change`s.

## Security model (v1)

- **Zero stored passwords or cloud keys (Google Cloud SQL + OIDC):**
  - **Canonical connection & transport:** `everyctl` derives `cloudsql://<project>:<region>:<name>/everyd?auth=gcp-iam` straight from the `stateStore: true` `CloudSqlInstance` manifest (no DB URL to copy into CI) and connects via the Cloud SQL Connector protocol (IAM-gated ephemeral TLS client certs — no open `0.0.0.0/0` port 5432 needed, or Private IP when runners sit in the VPC) with Cloud SQL IAM DB authentication (`cloudsql.iam_authentication = on`, short-lived ~1h OAuth2 token instead of a static password).
  - **Laptop bootstrap / manual approvals:** uses your Google Workspace identity via ADC (`gcloud auth application-default login`); PostgreSQL sees your IAM user directly for audit trails.
  - **CI via Workload Identity Federation (WIF):** GitHub Actions exchanges its short-lived OIDC JWT (`id-token: write`) via GCP STS to impersonate a GCP Service Account mapped to a PostgreSQL IAM user — zero secrets in GitHub Secrets.
  - **Split PR vs. `main` trust boundary (enforced by GCP WIF + PostgreSQL roles):**
    - `everyd-ci-propose@...` (WIF allows any PR / cron in the repo): read-only cloud IAM + PostgreSQL role limited to updating `status.observed` and upserting `pending` `Change`s (cannot set `decision = 'approved'` or mutate external infra).
    - `everyd-ci-apply@...` (WIF condition requires `assertion.ref == 'refs/heads/main'`): write cloud IAM + PostgreSQL role allowed to claim and execute approved `Change`s.
- **Encrypted state:** `sensitive: true` fields (e.g. generated DB URLs) are envelope-encrypted at rest via Cloud KMS (`EVERYD_KMS_KEY`) and never printed in PR comments, `Change` diffs, or CI logs.
- **Safe concurrency & approvals:** `SKIP LOCKED` + `lease_epoch` prevents concurrent CI runs from racing; destructive `Change`s require explicit approval bound to `hash`; protected resources use `onDelete: retain`.
- **Git access control:** in v1, branch protection, WIF claim conditions, and PostgreSQL IAM roles enforce who can propose vs. apply (in v2, `everyd` adds native OIDC + Kubernetes-style RBAC).
