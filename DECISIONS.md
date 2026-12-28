# Decisions (MVP)

Comment on the PR or change a line here in a new one. Don't settle an open decision silently.

## Blocking Milestone 1

1. **Native PostgreSQL or Kubernetes API compatibility?** Native gives atomic plans, dependency-aware `SKIP LOCKED` leasing, partial unique indexes on `Change`, and queryable SQL history. Compatibility gives `kubectl`, `controller-runtime` and Crossplane providers (via Kine/kcp). *Proposed: native.*
2. **Who writes operators: users, or mostly the core team?** If users, SDK ergonomics and compatibility weigh more heavily.
3. **Implementation language?** Check Terraform plugin protocol support first (even though the adapter is post-MVP).

## Settled for MVP

- `everyctl` embeds the engine so it works `--local` and bootstraps a cluster before any server exists.
- Bootstrapping an `everyd` cluster means declaring and placing PostgreSQL + `everyd` + initial operators as normal manifests (`everyctl bootstrap`).
- Every kind is strictly global or namespaced (Kubernetes RBAC model: `ClusterRole`/`ClusterRoleBinding` vs `Role`/`RoleBinding`).

## Proposed for MVP

- **6 core kinds:** `Namespace`, `ClusterRole`, `ClusterRoleBinding` (global) and `Role`, `RoleBinding`, `Change` (namespaced), with pre-seeded `viewer`/`editor`/`admin` ClusterRoles.
- **First-class `Change` resource:** unifies `plan`, `drift`, `approve`, and audit history into one watchable, RBAC-governed resource backed by PostgreSQL (partial unique index for one active `Change` per target, dependency-aware `SKIP LOCKED`, `lease_epoch` + `hash` CAS, `batch_id`, and partitioned `changes_history`).
- **No `Connection` or `Provider` core kinds:** operators *are* the distributed workers. Each operator holds its own native credentials (IRSA, ServiceAccount, Vault, env), connects outbound over TLS to `everyd`, registers its kinds/schemas, and is scoped via normal RBAC (`lease` verb). Target-specific settings live on the resource `spec` or via per-target operator instances.
- **Bootstrap handoff via adoption:** once `everyd` is healthy, `everyctl` runs a normal `apply` against it; operators adopt bootstrapped resources via `Find(key)` with no separate state-transfer protocol.
- **Strict 4-key K8s shape** (`apiVersion`, `kind`, `metadata`, `spec`), typed `${ref(...)}`, 5-call crash-safe operators (`Observe` returning spec, status, ready), field-level diffs, and `sensitive: true` encryption at rest.

## Open (needed during MVP)

- **Local PostgreSQL:** how `everyctl --local` runs local state on laptops (embedded/downloaded PostgreSQL vs. lightweight local store for bootstrap) — needed for Milestone 1.
- **Operator auth mechanism:** OIDC workload identity vs. mTLS client certificates (or both) for distributed operators in Milestone 2.
- **Write throughput:** verify in Milestone 2 whether non-noop status updates need batching around the revision counter row.
- **Name, domain & license:** trademark review for "Everyd", registering `everyd.dev`, and open-source vs. source-available license.
