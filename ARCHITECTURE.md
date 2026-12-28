# Architecture (MVP)

Minimal design for bootstrapping and running a secure, distributed `everyd` cluster. See [DECISIONS.md](DECISIONS.md) for open choices and [FUTURE.md](FUTURE.md) for post-MVP extensions.

```text
  Git / CI / laptop (everyctl — embeds engine for --local & bootstrap)
          │ HTTPS + OIDC
          ▼
  ┌─ everyd (N stateless HA replicas) ─────────┐
  │  OIDC auth, RBAC, Change store & lease API │
  │  (holds ZERO external credentials)         │
  └──────┬─────────────────────────────▲───────┘
         │ TLS (private network)       │ outbound TLS + RBAC-scoped identity
         ▼                             │
     PostgreSQL          ┌─────────────┴──────────────────────────┐
   (resources, deps,     │ Operators (distributed workers, 1..N)  │
    changes, history)    │ own native creds (IRSA, SA, Vault...)  │
                         └─────────────┬──────────────────────────┘
                                       ▼
                           External APIs (K8s, AWS, Docker...)
```

## Control plane and distributed operators

- **`everyd`** is a stateless control plane (API, revision store, dependency graph, `Change` lease queue). PostgreSQL transactions enforce all invariants, so N replicas run active-active without leader election. `everyd` never stores or uses external cloud/SaaS credentials.
- **Operators** *are* the distributed workers. Place an operator wherever its target lives — inside the core cluster, a private VPC, another cloud account, or locally under `everyctl --local`.
  - Each operator holds its own native credentials (AWS IRSA / Pod Identity, K8s ServiceAccount, Vault Agent, env vars — or your laptop's `AWS_PROFILE`/`KUBECONFIG` during `--local`).
  - Operators connect **outbound over TLS** to `everyd` (no inbound ports into private networks, and no PostgreSQL access), register the `apiVersion`/`kind` schemas they serve, and pull leased work only for the kinds and namespaces their RBAC permits.
  - **Multi-cluster / multi-account:** either run one operator per target scoped to matching namespaces (e.g. a `k8s-operator` inside `edge-vpc` bound to label `site: edge` — hard credential isolation for free), or put target-specific fields on the resource's `spec` (e.g. `spec.region`, `spec.accountId`).

### Bootstrap (placing `everyd` compute)

Bootstrapping a cluster is declaring PostgreSQL, `everyd`, and initial operators in normal manifests and running:

```console
$ everyctl bootstrap ./cluster
```

1. `everyctl` runs the embedded engine locally (spawning local operator binaries using your laptop's credentials) to create PostgreSQL and place `everyd` and its in-cluster operators on Kubernetes, Docker, ECS, Cloud Run or a VM.
2. Once `everyd` passes its TLS healthcheck, `everyctl` signs in via OIDC (as `EVERYD_FIRST_ADMIN`) and runs a normal `apply ./cluster` against `everyd`.
3. Because each bootstrap resource was tagged with its deterministic crash-safety key, `everyd`'s operators adopt the existing database and deployments via `Find(key)` into PostgreSQL — no separate state-transfer protocol needed.
4. `everyd` now reconciles its own compute (with its database marked `metadata.onDelete: retain`) and everything else. If the laptop dies mid-bootstrap, rerunning adopts already-created objects.

## Resource model

Every resource has the Kubernetes 4-key shape: `apiVersion`, `kind`, `metadata`, `spec` (plus engine-managed `status`, `generation`, `resourceVersion`). Every kind is strictly either **global** (`(kind, name)`) or **namespaced** (`(kind, namespace, name)`). Operators register schemas; Everyd does not implement the Kubernetes API.

**Six MVP core kinds** (`core.everyd.dev/v1`):

| Kind | Scope | Purpose |
|---|---|---|
| `Namespace` | Global | Isolation boundary with admin-only labels |
| `ClusterRole` | Global | Reusable permission rules (`kinds` + `verbs`); built-ins: `viewer`, `editor`, `admin` |
| `ClusterRoleBinding` | Global | Grants a `ClusterRole` cluster-wide or to namespaces matching labels |
| `Role` | Namespaced | Permission rules scoped to one namespace |
| `RoleBinding` | Namespaced | Grants a `Role` or `ClusterRole` inside one namespace |
| `Change` | Namespaced | First-class proposed/executed external mutation (unifies plan, drift, approval and audit) |

**Metadata control fields:**
- `approval`: `auto` (default: auto-approve non-destructive changes), `onDrift` (require approval for external drift), or `always`. Destructive changes (`delete` / `replace`) always require approval.
- `onDelete`: `delete` (default) or `retain` (unmanage without deleting externally — required for the cluster's own DB).
- `dependsOn`: explicit ordering when no reference links two resources.

**References:** typed CEL `${ref("Kind/name").status.field}` extracts dependencies statically to order creates and reverse-order deletes without text templating.

## First-class `Change` loop

Instead of separate `plan`, `drift`, and `approve` subsystems, every external mutation is a `Change` resource. **`resource.spec` is always the approved desired state**, and **`resource.status.observed` is always live reality**:

```yaml
apiVersion: core.everyd.dev/v1
kind: Change
metadata:
  name: rds-everyd-0042
  namespace: everyd-system
  labels:
    batch: apply-8f3a
spec:
  target: RdsInstance/everyd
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

1. **Apply (`everyctl apply`):** previews via `diff`.
   - **Auto-approved** (non-destructive on `approval: auto`): PostgreSQL atomically updates `resource.spec` (and `resource_deps`) and inserts an `approved` `Change` in one transaction.
   - **Gated** (destructive or `approval: always`): `resource.spec` stays untouched; Everyd inserts a `pending` `Change` holding `proposedSpec`.
   - **Decisions on `apply`:** `approve` atomically commits `proposedSpec` into `resource.spec` and marks the `Change` `approved`; `reject` closes the `Change` while leaving `resource.spec` untouched (matching live reality, with no reconcile loop).
2. **Observe & drift:** operators continuously compare `resource.spec` vs live state (diffing only declared `spec` fields) and update `status.observed`. When live state differs from `spec`, the operator upserts a `Change` with `reason: drift`.
   - **Decisions on `drift`:** `approve` reverts live state back to `resource.spec`; `accept` updates `resource.spec` to match `status.observed` and closes the `Change`. (On `approval: auto`, non-destructive drift auto-approves.)
3. **Execute:** operators **only** execute `Change`s with `decision: approved`, re-checking `hash` so stale approvals never run. Approvals use normal RBAC (`kinds: [Change], verbs: [approve]`).

Because `Change` is a normal watchable resource, advanced workflows (AI reviewers, Slack/GitHub bots, maintenance-window gates, drift-to-PR bots) are just operators watching `kind: Change` — no core engine bloat.

## Storage (PostgreSQL)

etcd semantics (revisions, watches, compaction) plus four native PostgreSQL patterns that turn `changes` into a distributed DAG engine with no central scheduler:

- **Revisions & watches:** desired-state and observed changes increment one global counter row (sequences can commit out of order and drop watch events); steady-state `Observe` no-ops only update `last_observed_at` without locking the counter row. `list` returns its snapshot revision; `LISTEN/NOTIFY` wakes watchers to read subsequent revisions.
- **One active `Change` per target (partial unique index):**
  ```sql
  CREATE UNIQUE INDEX changes_one_active
    ON changes (target_id)
    WHERE phase IN ('waiting', 'running');
  ```
  PostgreSQL guarantees no two conflicting active `Change`s exist for the same resource. Upserting with `ON CONFLICT ... DO UPDATE` compares `EXCLUDED.hash <> changes.hash` and automatically resets `decision = 'pending'` (invalidating stale approvals) in the same atomic statement. Completed `Change`s drop out of the partial index and are archived into a time-partitioned `changes_history` table for clean retention without `VACUUM` bloat.
- **Dependency-aware `FOR UPDATE SKIP LOCKED`:** statically extracted `${ref(...)}` and `dependsOn` edges live in `resource_deps (resource_id, depends_on_id)`. Operators claim `decision = 'approved' AND phase = 'waiting'` rows only when `NOT EXISTS` an unready or actively-changing dependency (reversing the edge for `action = 'delete'` so nothing is deleted while dependents exist).
- **Fencing token (`lease_epoch`) + `hash` CAS:** claiming a `Change` increments `lease_epoch` and sets `lease_until` (no DB transaction stays open during external calls). Committing checks `WHERE id = $1 AND lease_epoch = $2 AND hash = $3 AND decision = 'approved'`, so expired operators or stale approvals are rejected by PostgreSQL (0 rows updated).
- **Batching, SQL queryability & encryption:** `batch_id UUID` groups all `Change`s from one `apply`/PR for atomic batch approval; GIN-indexed `JSONB` makes all resources and diffs queryable in SQL; schema fields marked `sensitive: true` are envelope-encrypted at rest (KMS or `EVERYD_ENCRYPTION_KEY`) and redacted from `Change.spec.diff`, plans, logs and history.

## Operators and crash safety

Operators implement five calls; the engine owns queueing, DAG ordering, leases, retries, rate limits and `Change` gating:

```text
Observe(id) -> spec, status, ready
Create(key, want) -> id
Update(id, want)
Delete(id)
Find(key) -> id
```

- **Crash safety:** before creating an external object, the engine (1) records create intent on the `Change`, (2) calls `Create(key, want)` with an idempotency key/marker, (3) stores the returned external ID. On retry (or bootstrap adoption) without an ID, the engine calls `Find(key)` to adopt it. If an operator declares its API supports neither keys nor lookup, the engine pauses for a human instead of risking a duplicate.
- **Async readiness:** `Create`, `Update` and `Delete` return once accepted; operators re-poll `Observe` with backoff until `ready: true`, never holding a lease across slow provisions.
- **Destructive detection:** schema marks `replace: true` fields (and operators may optionally classify custom destructive updates) so they always produce `destructive: true` `Change`s.

## Security model

- **Transport & sign-in:** TLS on API and PostgreSQL. Humans, CI and operators authenticate via OIDC (or mTLS for operators); no static API tokens. `everyd` refuses to bind a non-localhost address without OIDC and TLS. `EVERYD_FIRST_ADMIN` bootstraps the initial admin and is ignored once any admin exists.
- **Unified RBAC:** deny-by-default for users and operators alike, with strict per-kind global vs. namespaced separation. Users get `get`/`apply`/`approve`; operators get `lease` scoped to the exact `kinds` and namespaces they serve. Nobody can approve their own `Change` or grant more permissions than they hold.
- **Zero external credentials in core:** `everyd` never stores cloud or SaaS credentials. Each operator uses its own runtime identity inside its own network/account and has no PostgreSQL access.
- **Self-protection:** bootstrapped cluster databases carry `onDelete: retain`. Uninstalling `everyd` or `everyctl` never deletes managed external resources.
