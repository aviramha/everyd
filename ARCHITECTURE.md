# Architecture (MVP)

Minimal design for bootstrapping and running a secure, distributed `everyd` cluster. See [DECISIONS.md](DECISIONS.md) for open choices and [FUTURE.md](FUTURE.md) for post-MVP extensions.

```text
  Git / CI / laptop (everyctl — embeds engine for --local & bootstrap)
          │ HTTPS + OIDC
          ▼
  ┌─ everyd (N stateless HA replicas) ─────────┐
  │  OIDC auth, RBAC, planner, lease queue     │
  │  (holds ZERO external credentials)         │
  └──────┬─────────────────────────────▲───────┘
         │ TLS (private network)       │ outbound TLS + RBAC-scoped identity
         ▼                             │
     PostgreSQL          ┌─────────────┴──────────────────────────┐
   (revisions, state,    │ Operators (distributed workers, 1..N)  │
    work queue, audit)   │ own native creds (IRSA, SA, Vault...)  │
                         └─────────────┬──────────────────────────┘
                                       ▼
                           External APIs (K8s, AWS, Docker...)
```

## Control plane and distributed operators

- **`everyd`** is a stateless control plane (API, planner, revision store, leased work queue). PostgreSQL transactions enforce all invariants, so N replicas run active-active without leader election. `everyd` never stores or uses external cloud/SaaS credentials.
- **Operators** *are* the distributed workers. You place an operator wherever its target lives — inside the core cluster, a private VPC, another cloud account, or locally under `everyctl --local`.
  - Each operator holds its own native credentials (AWS IRSA / Pod Identity, K8s ServiceAccount, Vault Agent, env vars — or your laptop's `AWS_PROFILE`/`KUBECONFIG` during `--local`).
  - Operators connect **outbound over TLS** to `everyd` (no inbound ports into private networks, and no PostgreSQL access), register the `apiVersion`/`kind` schemas they serve, and pull leased work only for the kinds and namespaces their `RoleBinding` allows.
  - **Multi-cluster / multi-account:** either run one operator per target scoped to matching namespaces (e.g. a `k8s-operator` inside `edge-vpc` bound to label `site: edge` — hard credential isolation for free), or put target-specific fields directly on the resource's `spec` (e.g. `spec.region`, `spec.accountId`).

### Bootstrap (placing `everyd` compute)

Bootstrapping a cluster is declaring PostgreSQL, `everyd`, and initial operators in normal manifests and running:

```console
$ everyctl bootstrap ./cluster
```

1. `everyctl` runs the embedded engine locally (spawning local operator binaries using your laptop's credentials) to create PostgreSQL and place `everyd` and its in-cluster operators on Kubernetes, Docker, ECS, Cloud Run or a VM.
2. Once `everyd` passes its TLS healthcheck, `everyctl` signs in via OIDC (as `EVERYD_FIRST_ADMIN`) and runs a normal `apply ./cluster` against `everyd`.
3. Because each bootstrap resource was tagged with its deterministic crash-safety key, `everyd`'s operators adopt the existing database and deployments via `Find(key)` into PostgreSQL — no separate state-transfer protocol needed.
4. `everyd` now reconciles its own compute (with its database marked `metadata.onDelete: retain`) and everything else. If the laptop dies mid-bootstrap, rerunning adopts already-created objects.

## Minimal resource model

Every resource has the Kubernetes 4-key shape: `apiVersion`, `kind`, `metadata`, `spec` (plus engine-managed `status`, `generation`, `resourceVersion`). Versioned schemas are registered by operators; Everyd does not implement the Kubernetes API.

**Three MVP core kinds** (`core.everyd.dev/v1`):

| Kind | Scope | Purpose |
|---|---|---|
| `Namespace` | Global (admin) | Isolation boundary with admin-only labels |
| `Role` | Namespaced or `scope: global` | Permission rules (`kinds` + `verbs`); pre-seeded built-ins: `viewer`, `editor`, `admin` |
| `RoleBinding` | Namespaced or `scope: global` | Grants a `Role` to humans, CI or operators (with label `match` when global) |

**Metadata control fields:**
- `enforce`: drift-reverted field paths or `all` (default: report only).
- `onDelete`: `delete` (default) or `retain` (unmanage without deleting externally — required for the cluster's own DB).
- `dependsOn`: explicit ordering when no reference links two resources.
- `scope: global`: explicitly marks a `Role` or `RoleBinding` cluster-wide (admin-only, fail-safe with folder defaults).

**References:** typed CEL `${ref("Kind/name").status.field}` extracts dependencies statically to order applies and deletes without text templating.

## Storage (PostgreSQL)

etcd semantics (revisions, watches, compaction) on PostgreSQL, without the etcd wire protocol:

- **Revisions:** Desired-state commits and observed changes increment one global counter row (sequences can commit out of order and drop watch events). Steady-state `Observe` polls with no diff update `last_observed_at` without locking the counter row. Keep transactions short.
- **Atomic plans:** An approved plan commits all desired-state changes in one transaction. External API calls are never atomic.
- **Lists & watches:** `list` returns its snapshot revision; `LISTEN/NOTIFY` wakes watchers to read all revisions after their last seen revision. Revisions past retention return an explicit error so clients re-list.
- **Audit & encryption:** Every write records actor, timestamp and diff. Schema fields marked `sensitive: true` are encrypted at rest (envelope encryption via KMS or `EVERYD_ENCRYPTION_KEY`) and redacted from plans, logs and history.

## Reconciliation and crash safety

Work is queued in PostgreSQL and claimed with `FOR UPDATE SKIP LOCKED` using an expiring lease + fencing token (no DB transaction stays open during external calls). Expired operators are rejected on commit, so operators must be idempotent. Per-operator rate limits are enforced across all instances.

- **Crash safety:** Before creating an external object, the engine (1) writes create intent, (2) calls `Create(key, want)` with an idempotency key/marker, (3) stores the returned external ID. On retry (or bootstrap adoption) without an ID, the engine calls `Find(key)` to adopt it. If an operator declares its API supports neither keys nor lookup, the engine pauses for a human instead of risking a duplicate.
- **Async readiness:** `Create`, `Update` and `Delete` return once accepted; operators re-poll `Observe` with backoff until `ready: true`, never holding a lease across slow provisions.
- **Field-level diffs & destructive changes:** Only declared `spec` fields are diffed/written (leaving unmanaged fields untouched). Deletes and updates to `replace: true` fields are flagged destructive and require explicit confirmation.

## Operator contract (5 calls)

Operators implement five calls; the engine owns queueing, leases, retries, rate limits, diffs and drift:

```text
Observe(id) -> { spec, status, ready }
Create(key, want) -> id
Update(id, want)
Delete(id)
Find(key) -> id
```

Operators never watch desired state independently and act on their own, so they cannot bypass plans, RBAC or crash safety.

## Security model

- **Transport & sign-in:** TLS on API and PostgreSQL. Humans, CI and operators authenticate via OIDC (or mTLS for operators); no static API tokens. `everyd` refuses to bind a non-localhost address without OIDC and TLS. `EVERYD_FIRST_ADMIN` bootstraps the initial admin and is ignored once any admin exists.
- **Unified RBAC:** Deny-by-default for both users and operators. Users get `get`/`plan`/`apply` via `RoleBinding`; operators get `lease` scoped to the exact `kinds` and namespaces (by name or label `match`) they serve. Only admins can manage `Namespace`s and `scope: global` RBAC, and nobody can grant more than they hold.
- **Zero external credentials in core:** `everyd` never stores cloud or SaaS credentials. Each operator uses its own runtime identity inside its own network/account and has no PostgreSQL access.
- **Sensitive fields:** Outputs/fields marked `sensitive: true` (e.g. a generated DB URL) are encrypted at rest in PostgreSQL and redacted from plans, logs and history.
- **Self-protection:** Bootstrapped cluster databases carry `onDelete: retain`. Uninstalling `everyd` or `everyctl` never deletes managed external resources.
