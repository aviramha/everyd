# Architecture (MVP)

Minimal design for bootstrapping and running a secure, distributed `everyd` cluster. See [DECISIONS.md](DECISIONS.md) for open choices and [FUTURE.md](FUTURE.md) for post-MVP extensions.

```text
  Git / CI / laptop (everyctl — embeds engine for --local & bootstrap)
          │ HTTPS + OIDC
          ▼
  ┌─ everyd (--role=api, N replicas) ──────────┐
  │  OIDC auth, RBAC, planner, lease API       │
  └──────┬─────────────────────────────▲───────┘
         │ TLS (private network)       │ outbound TLS + scoped worker identity
         ▼                             │
     PostgreSQL          ┌─────────────┴──────────────────────┐
   (revisions, state,    │ everyd --role=worker (1..N sites)  │
    work queue, audit)   │ resolves local secretRefs,         │
                         │ runs operators (subprocesses)      │
                         └─────────────┬──────────────────────┘
                                       ▼
                           External APIs (K8s, AWS, Docker...)
```

## Modes and topology

Both `everyctl` and `everyd` embed the same engine. PostgreSQL transactions enforce all invariants, so multiple `everyd` replicas run active-active without leader election.

| Role / Mode | Purpose |
|---|---|
| `everyctl --local` | Local engine + temporary private PostgreSQL under `~/.everyd` (trying it out, bootstrap) |
| `everyd` (all-in-one) | Single-site server running both API and workers |
| `everyd --role=api` | Stateless HA control plane; talks to PostgreSQL, never holds provider credentials |
| `everyd --role=worker` | Distributed worker placed near target resources; connects **outbound over TLS** to the API, never touches PostgreSQL directly |

### Bootstrap (placing `everyd` compute)

Bootstrapping a cluster is declaring PostgreSQL + `everyd`'s own compute in normal manifests and running:

```console
$ everyctl bootstrap ./cluster
```

1. `everyctl` runs the embedded engine locally (with local subprocess providers) to create PostgreSQL and place `everyd` compute on Kubernetes, Docker, ECS, Cloud Run or a VM.
2. Once `everyd` passes its TLS healthcheck, `everyctl` authenticates via OIDC (as `EVERYD_FIRST_ADMIN`), transfers desired and observed state through the API, and deletes temporary local state.
3. `everyd` now manages its own compute (with its database marked `metadata.onDelete: retain`) and every other resource. If the laptop dies mid-bootstrap, rerunning adopts already-created objects via crash recovery.

### Distributed worker placement

To manage resources inside a private VPC, cluster or separate cloud account without opening inbound ports:
- Declare an `everyd --role=worker` workload inside that network (or start it there manually).
- The worker authenticates outbound to `everyd` over TLS with a workload identity (OIDC/mTLS) bound to specific `Connection`s.
- It pulls leased work only for those connections and resolves `secretRef:` credentials locally (e.g. from that VPC's Vault, AWS Secrets Manager or K8s Secret), so the control plane never sees those credentials.

## Minimal resource model

Every resource has the Kubernetes 4-key shape: `apiVersion`, `kind`, `metadata`, `spec` (plus engine-managed `status`, `generation`, `resourceVersion`). Versioned schemas define types; Everyd does not implement the Kubernetes API.

**Four MVP core kinds** (`core.everyd.dev/v1`):

| Kind | Scope | Purpose |
|---|---|---|
| `Namespace` | Global (admin) | Isolation boundary with admin-only labels |
| `Connection` | Namespaced (admin) | Provider credentials (`secretRef`) + optional worker scope + `metadata.allow` |
| `Provider` | Global (admin) | Installs a signed operator package (subprocess on workers) |
| `RoleBinding` | Namespaced or `scope: global` | Grants built-in `viewer`, `editor` or `admin` to OIDC subjects |

**Metadata control fields:**
- `connection`: credential to use (optional when the namespace has only one connection for that provider).
- `enforce`: drift-reverted field paths or `all` (default: report only).
- `onDelete`: `delete` (default) or `retain` (unmanage without deleting externally — required for the cluster's own DB).
- `allow`: cross-namespace permission list on `Connection` (and extendable to any resource later).
- `dependsOn`: explicit ordering when no reference links two resources.
- `scope: global`: explicitly marks a `RoleBinding` cluster-wide (admin-only, fail-safe with folder defaults).

**References:** typed CEL `${ref("Kind/name").status.field}` extracts dependencies statically to order applies and deletes without text templating.

## Storage (PostgreSQL)

etcd semantics (revisions, watches, compaction) on PostgreSQL, without the etcd wire protocol:

- **Revisions:** Desired-state commits and observed changes increment one global counter row (sequences can commit out of order and drop watch events). Steady-state `Observe` polls with no diff update `last_observed_at` without locking the counter row. Keep transactions short.
- **Atomic plans:** An approved plan commits all desired-state changes in one transaction. External API calls are never atomic.
- **Lists & watches:** `list` returns its snapshot revision; `LISTEN/NOTIFY` wakes watchers to read all revisions after their last seen revision. Revisions past retention return an explicit error so clients re-list.
- **Audit & encryption:** Every write records actor, timestamp and diff. Schema fields marked `sensitive: true` are encrypted at rest (envelope encryption via KMS or `EVERYD_ENCRYPTION_KEY`) and redacted from plans, logs and history.

## Reconciliation and crash safety

Work is queued in PostgreSQL and claimed with `FOR UPDATE SKIP LOCKED` using an expiring lease + fencing token (no DB transaction stays open during external calls). Expired workers are rejected on commit, so operators must be idempotent. Per-provider rate limits are enforced across all workers.

- **Crash safety:** Before creating an external object, the engine (1) writes create intent, (2) calls `Create(key, want)` with an idempotency key/marker, (3) stores the returned external ID. On retry without an ID, the engine calls `Find(key)` to adopt it. If an operator declares its API supports neither keys nor lookup, the engine pauses for a human instead of risking a duplicate.
- **Async readiness:** `Create`, `Update` and `Delete` return once accepted; workers re-poll `Observe` with backoff until `ready: true`, never holding a lease across slow provisions.
- **Field-level diffs & destructive changes:** Only declared `spec` fields are diffed/written (leaving unmanaged fields untouched). Deletes and updates to `replace: true` fields are flagged destructive and require explicit confirmation.

## Operators (5-call contract)

A provider is a signed OCI package containing operators that implement five calls:

```text
Observe(conn, id) -> { spec, status, ready }
Create(conn, key, want) -> id
Update(conn, id, want)
Delete(conn, id)
Find(conn, key) -> id
```

The engine owns queueing, leases, retries, rate limits, diffs and drift. Providers run as sandboxed subprocesses of `everyctl` (local/bootstrap) or `everyd --role=worker` and never watch desired state directly.

## Security model

- **Transport & sign-in:** TLS on API and PostgreSQL. Humans and CI authenticate via OIDC (`EVERYD_OIDC_ISSUER`, `EVERYD_OIDC_CLIENT_ID`); no static API tokens. `everyd` refuses to bind a non-localhost address without OIDC and TLS. `EVERYD_FIRST_ADMIN` bootstraps the initial admin and is ignored once any admin exists.
- **Worker isolation:** Workers authenticate outbound via mTLS or OIDC workload identity, are restricted to explicit `Connection`s, have no PostgreSQL credentials, and cannot commit after lease expiry.
- **RBAC:** Deny-by-default (`viewer` reads, `editor` plans/applies in bound namespaces, `admin` manages global kinds, `Connection`s and `RoleBinding`s). Nobody can grant more permissions than they hold.
- **Secrets:** Manifests store `secretRef:` pointers only, resolved by the executing worker right before an API call. Sensitive outputs/fields are encrypted at rest and never printed in plans or audit logs.
- **Self-protection:** Bootstrapped cluster databases carry `onDelete: retain`. Uninstalling `everyd` or `everyctl` never deletes managed external resources.
