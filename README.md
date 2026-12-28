# Everyd (MVP)

A control plane for anything. You declare desired state; Everyd turns every proposed mutation — from an `apply` or from live drift — into a first-class `Change` resource, gates destructive or policy-controlled changes, and reconciles continuously.

It combines Kubernetes-style reconciliation and operators with PostgreSQL-backed change control.

> **Status: MVP design.** Nothing here is implemented yet. This scopes the smallest secure, distributed foundation we can build first, while preserving post-MVP design notes in [FUTURE.md](FUTURE.md).

## MVP scope

Bootstrapping and running a secure, distributed `everyd` cluster:

1. **Control plane (`everyd`):** stateless HA replicas over one private PostgreSQL. Holds **zero** external credentials — handles OIDC auth, RBAC, dependency tracking, and the leased `Change` queue.
2. **Distributed operators:** operators *are* the workers. Run them wherever the target lives (same cluster, private VPC, separate cloud account) using their own native credentials (IRSA, K8s ServiceAccount, Vault, env). They connect **outbound over TLS** to `everyd`, register their kinds/schemas, and lease work only for the kinds and namespaces their RBAC permits.
3. **First-class `Change`:** every external mutation (from `apply` or live `drift`) is a queryable, watchable, RBAC-governed `Change` resource. Routine changes auto-approve; destructive or gated changes wait in `decision: pending` until approved (`everyctl approve`).
4. **Bootstrap (`everyctl bootstrap`):** declare PostgreSQL + `everyd` + initial operators in normal manifests. `everyctl` applies them locally, waits for `everyd` over TLS+OIDC, and runs a normal `apply` against `everyd` so operators adopt the existing objects via `Find(key)`.
5. **Minimal core (6 kinds):** `Namespace`, `ClusterRole`, `ClusterRoleBinding` (global) and `Role`, `RoleBinding`, `Change` (namespaced), plus a kubectl-style CLI (`bootstrap`, `apply`, `diff`, `get`, `approve`, `accept`, `watch`, `destroy`, `login`).

## What it looks like

```console
$ everyctl bootstrap ./examples/bootstrap
+ RdsInstance/everyd        onDelete: retain
+ Deployment/everyd         2 replicas
+ Deployment/aws-operator   1 replica
+ Deployment/k8s-operator   1 replica
Apply? [y/N] y
Adopting into https://everyd.acme.internal... done.

$ everyctl get changes -n everyd-system
NAME              TARGET               REASON   ACTION    DECISION   PHASE
rds-everyd-0001   RdsInstance/everyd   apply    replace   pending    waiting (destructive)

$ everyctl approve Change/rds-everyd-0001 -n everyd-system
```

## Components

- `everyctl`: CLI embedding the engine for `--local` and `bootstrap` before a server exists.
- `everyd`: Stateless HA control plane server over PostgreSQL.
- **Operators:** Distributed processes/containers reconciling external APIs with their own credentials.
- **PostgreSQL:** The only stateful dependency (private to `everyd`).

## Documents

- [Architecture](ARCHITECTURE.md): control plane, distributed operators, `Change` loop, PostgreSQL design, bootstrap and security.
- [Bootstrap example](examples/bootstrap/cluster.yaml): manifests that place an HA `everyd` control plane and its operators.
- [Decisions](DECISIONS.md): blocking Milestone 1 choices, MVP decisions and open questions.
- [Roadmap](ROADMAP.md): 3-milestone MVP path.
- [Future](FUTURE.md): deferred design notes (AI reviewers & policies as `Change` operators, OCI packages, pipelines, simplified CRDs, `connects`, SaaS import).

> "Everyd" is a working name pending trademark review; `everyd.dev` is not registered yet.
