# Everyd (MVP)

A control plane for anything. You declare desired state; Everyd plans changes, applies them safely, and reconciles drift continuously.

It combines Kubernetes-style reconciliation and operators with Terraform-style plans, backed by PostgreSQL.

> **Status: MVP design.** Nothing here is implemented yet. This scopes the smallest secure, distributed foundation we can build first, while preserving post-MVP design notes in [FUTURE.md](FUTURE.md).

## MVP scope

Bootstrapping and running a secure, distributed `everyd` cluster:

1. **Control plane (`everyd`):** stateless HA replicas over one private PostgreSQL. Holds **zero** external credentials — handles OIDC auth, RBAC, planning, and the leased work queue.
2. **Distributed operators:** operators *are* the workers. Run an operator wherever the target lives (same cluster, private VPC, separate cloud account). Each operator holds its own native credentials (IRSA, K8s ServiceAccount, Vault, env), connects **outbound over TLS** to `everyd`, registers its kinds/schemas, and pulls leased work only for the kinds and namespaces its `RoleBinding` permits.
3. **Bootstrap (`everyctl bootstrap`):** declare PostgreSQL + `everyd` + your initial operators as normal manifests. `everyctl` applies them locally, waits for `everyd` over TLS+OIDC, and runs a normal `apply` against `everyd` so it adopts the bootstrapped objects via `Find(key)` and manages itself.
4. **Minimal core:** 3 core kinds (`Namespace`, `Role`, `RoleBinding`), 5-call crash-safe operators, etcd-like PostgreSQL store, and kubectl-style CLI (`bootstrap`, `plan`, `apply`, `get`, `drift`, `watch`, `destroy`, `login`).

## What it looks like

```console
$ everyctl bootstrap ./examples/bootstrap
+ RdsInstance/everyd        onDelete: retain
+ Deployment/everyd         2 replicas
+ Deployment/aws-operator   1 replica
+ Deployment/k8s-operator   1 replica
Apply? [y/N] y
Adopting into https://everyd.acme.internal... done.

$ everyctl get all -n everyd-system
RdsInstance/everyd          ready
Deployment/everyd           ready   2/2
Deployment/aws-operator     ready   1/1
Deployment/k8s-operator     ready   1/1
```

## Components

- `everyctl`: CLI embedding the engine for `--local` and `bootstrap` before a server exists.
- `everyd`: Stateless HA control plane server over PostgreSQL.
- **Operators:** Distributed processes/containers that reconcile external APIs using their own credentials.
- **PostgreSQL:** The only stateful dependency (private to `everyd`).

## Documents

- [Architecture](ARCHITECTURE.md): control plane, distributed operators, bootstrap, storage, crash safety and security.
- [Bootstrap example](examples/bootstrap/cluster.yaml): manifests that place an HA `everyd` control plane and its operators.
- [Decisions](DECISIONS.md): blocking Milestone 1 choices, MVP decisions and open questions.
- [Roadmap](ROADMAP.md): 3-milestone MVP path.
- [Future](FUTURE.md): deferred design notes (policies, AI reviewers, packages, pipelines, simplified CRDs, `connects`, SaaS drift).

> "Everyd" is a working name pending trademark review; `everyd.dev` is not registered yet.
