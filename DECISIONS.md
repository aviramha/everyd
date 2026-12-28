# Decisions (MVP)

Comment on the PR or change a line here in a new one. Don't settle an open decision silently.

## Blocking Milestone 1

1. **Native PostgreSQL or Kubernetes API compatibility?** Native gives atomic plans, `SKIP LOCKED` leasing and queryable history. Compatibility gives `kubectl`, `controller-runtime` and Crossplane providers (via Kine/kcp). *Proposed: native.*
2. **Who writes operators: users, or mostly the core team?** If users, SDK ergonomics and compatibility weigh more heavily.
3. **Implementation language?** Check Terraform plugin protocol support first (even though the adapter is post-MVP).

## Settled for MVP

- `everyctl` embeds the engine so it works `--local` and bootstraps a cluster before any server exists.
- Bootstrapping an `everyd` cluster means declaring and placing PostgreSQL + `everyd` + initial operators as normal manifests (`everyctl bootstrap`).
- Namespaces and deny-by-default RBAC (`Role` / `RoleBinding`) follow Kubernetes.

## Proposed for MVP

- **3 core kinds:** `Namespace`, `Role`, `RoleBinding` (with `metadata.scope: global` instead of `Cluster*` prefixes, and pre-seeded `viewer`/`editor`/`admin` roles).
- **No `Connection` or `Provider` core kinds:** operators *are* the distributed workers. Each operator holds its own native credentials (IRSA, ServiceAccount, Vault, env), connects outbound over TLS to `everyd`, registers its kinds/schemas, and is scoped to exact kinds and namespaces via normal `RoleBinding` (`lease` verb). Target-specific settings live on the resource's `spec` (or via per-target operator instances).
- **Bootstrap handoff via adoption:** once `everyd` is healthy, `everyctl` runs a normal `apply` against it; operators adopt the bootstrapped DB and deployments via `Find(key)` with no separate state-transfer protocol.
- **Strict 4-key K8s shape** (`apiVersion`, `kind`, `metadata`, `spec`) with control fields in `metadata` (`enforce`, `onDelete`, `dependsOn`, `scope`), typed `${ref(...)}`, 5-call crash-safe operators (`Observe` returning `{spec, status, ready}`), field-level diffs, and `sensitive: true` encryption at rest.

## Open (needed during MVP)

- **Local PostgreSQL:** how `everyctl --local` runs local state on laptops (embedded/downloaded PostgreSQL vs. lightweight local store for bootstrap) — needed for Milestone 1.
- **Operator auth mechanism:** OIDC workload identity vs. mTLS client certificates (or both) for distributed operators in Milestone 2.
- **Write throughput:** verify in Milestone 2 whether non-noop status updates need batching around the revision counter row.
- **Name, domain & license:** trademark review for "Everyd", registering `everyd.dev`, and open-source vs. source-available license.
