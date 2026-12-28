# Decisions (MVP)

Comment on the PR or change a line here in a new one. Don't settle an open decision silently.

## Blocking Milestone 1

1. **Native PostgreSQL or Kubernetes API compatibility?** Native gives atomic plans, `SKIP LOCKED` leasing and queryable history. Compatibility gives `kubectl`, `controller-runtime` and Crossplane providers (via Kine/kcp). *Proposed: native.*
2. **Who writes operators: users, or mostly the core team?** If users, SDK ergonomics and compatibility weigh more heavily.
3. **Implementation language?** Check Terraform plugin protocol support first (even though the adapter is post-MVP).

## Settled for MVP

- `everyctl` embeds the full engine so it works `--local` and bootstraps a cluster without a pre-existing server.
- Bootstrapping an `everyd` cluster means declaring and placing PostgreSQL + `everyd` compute as normal manifests (`everyctl bootstrap`).
- Namespaces and deny-by-default RBAC follow Kubernetes (`viewer`, `editor`, `admin`).

## Proposed for MVP

- **4 core kinds:** `Namespace`, `Connection`, `Provider`, `RoleBinding` (with `metadata.scope: global` instead of `Cluster*` prefixes).
- **Distributed workers connect outbound over TLS to the `everyd` API** with scoped identities (mTLS / OIDC workload identity) and resolve `secretRef:` locally — PostgreSQL stays private to the control plane.
- **Strict 4-key K8s shape** (`apiVersion`, `kind`, `metadata`, `spec`) with control fields in `metadata` (`connection`, `enforce`, `onDelete`, `allow`, `dependsOn`, `scope`) and typed `${ref(...)}` expressions.
- **5-call crash-safe operator protocol** (`Observe` returning `{spec, status, ready}`, `Create`, `Update`, `Delete`, `Find`), field-level diffs, and `sensitive: true` encryption at rest.

## Open (needed during MVP)

- **Local PostgreSQL:** how `everyctl --local` provisions PostgreSQL cleanly on macOS/Linux (needed for Milestone 1).
- **Worker auth mechanism:** mTLS client certificates vs. OIDC workload identity (or both) for `everyd --role=worker` in Milestone 2.
- **Secret backends:** which `secretRef:` schemes to ship first (env, K8s Secret, Vault, AWS/GCP Secrets Manager).
- **Local provider sandbox:** OS-level sandboxing for subprocess providers.
- **Write throughput:** verify in Milestone 2 whether non-noop status updates need batching around the revision counter row.
- **Name, domain & license:** trademark review for "Everyd", registering `everyd.dev`, and open-source vs. source-available license.
