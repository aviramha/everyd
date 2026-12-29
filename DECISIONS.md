# Decisions (v1 MVP)

Comment on the PR or change a line here in a new one. Don't settle an open decision silently.

## Blocking Milestone 1

1. **Native PostgreSQL or Kubernetes API compatibility?** Native gives atomic commits, dependency-aware `SKIP LOCKED` leasing, partial unique indexes on `Change`, and queryable SQL history. Compatibility gives `kubectl`, `controller-runtime` and Crossplane providers (via Kine/kcp). *Proposed: native.*
2. **Who writes operators: users, or mostly the core team?** If users, SDK ergonomics and compatibility weigh more heavily.
3. **Implementation language?** Check Terraform plugin protocol support first (even though the adapter is post-v1).

## Settled for v1

- **No API server or always-on compute in v1:** you run `everyctl bootstrap` once from your machine to provision PostgreSQL (which adopts itself via `Find(key)`), then CI connects directly to that PostgreSQL for one-shot `everyctl sync` runs. v2 adds the continuous distributed `everyd` API server on the exact same PostgreSQL schema.
- **Every kind is strictly global or namespaced** (no per-instance `scope` field).
- **No `Connection` or `Provider` core kinds:** operators use their own native runtime credentials (laptop/CI OIDC, env, `KUBECONFIG`, IRSA in v2); target-specific settings live on the resource `spec`.

## Proposed for v1

- **2 v1 core kinds:** `Namespace` (global) and `Change` (namespaced). RBAC kinds (`ClusterRole`, `ClusterRoleBinding`, `Role`, `RoleBinding`) ship with the v2 server.
- **First-class `Change` resource:** unifies `plan`, `drift`, `approve`, and audit history. `resource.spec` always holds approved desired state, `status.observed` holds live reality, and pending gated edits hold `proposedSpec` on `Change`.
- **Smart PostgreSQL `changes` schema:** partial unique index (one active `Change` per target + atomic stale-approval reset on `hash` change), dependency-aware `SKIP LOCKED` via `resource_deps`, `lease_epoch` + `hash` CAS, `batch_id`, and partitioned `changes_history`.
- **Strict 4-key K8s shape** (`apiVersion`, `kind`, `metadata`, `spec`), typed `${ref(...)}`, 5-call crash-safe operators (`Observe` returning spec, status, ready), field-level diffs, and `sensitive: true` encryption at rest.

## Open (needed during v1)

- **Local PostgreSQL:** how `everyctl --local` runs local state on laptops without manual Postgres install (needed for Milestone 1).
- **Destructive approval UX in CI:** how a human approves a pending destructive `Change` in v1 before a server exists (e.g. `everyctl approve` against PG, or a GitHub PR comment/label verified by CI).
- **Name, domain & license:** trademark review for "Everyd", registering `everyd.dev`, and open-source vs. source-available license.
