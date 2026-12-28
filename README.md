# Everyd (MVP)

A control plane for anything. You declare desired state; Everyd plans changes, applies them safely, and reconciles drift continuously.

It combines Kubernetes-style reconciliation and operators with Terraform-style plans, backed by PostgreSQL.

> **Status: MVP design.** Nothing here is implemented yet. This design scopes the smallest secure, distributed foundation we can build first, while preserving our longer-term design notes in [FUTURE.md](FUTURE.md).

## MVP scope

Bootstrapping and running a secure, distributed `everyd` cluster:

1. **Bootstrap:** declare PostgreSQL + `everyd` compute as normal manifests and run `everyctl bootstrap ./cluster`. `everyctl` places the compute locally, waits for `everyd` to come up over TLS+OIDC, and hands state over so `everyd` manages itself.
2. **Distributed execution:** run multiple stateless `everyd` API replicas over one private PostgreSQL, and place `everyd --role=worker` compute inside any cluster, VPC or cloud account. Workers connect outbound over TLS, pull leased work only for their authorized connections, and resolve credentials locally.
3. **Minimal core:** 4 core kinds (`Namespace`, `Connection`, `Provider`, `RoleBinding`), 5-call crash-safe operators, etcd-like PostgreSQL store, and kubectl-style CLI (`bootstrap`, `plan`, `apply`, `get`, `drift`, `watch`, `destroy`, `login`).

## What it looks like

```console
$ everyctl bootstrap ./examples/bootstrap
+ RdsInstance/everyd          onDelete: retain
+ Deployment/everyd-api       2 replicas
+ Deployment/everyd-worker-core  2 replicas
+ Deployment/everyd-worker-edge  1 replica (via k8s-edge)
Apply? [y/N] y
Handing state over to https://everyd.acme.internal... done.

$ everyctl get all -n everyd-system
RdsInstance/everyd            ready
Deployment/everyd-api         ready   2/2
Deployment/everyd-worker-core ready   2/2
Deployment/everyd-worker-edge ready   1/1
```

## Components

- `everyctl`: CLI embedding the full engine so it can run `--local` and bootstrap before a server exists.
- `everyd`: Single binary running the API and workers (`--role=api` / `--role=worker` to split compute across trust boundaries).
- PostgreSQL: The only stateful dependency (private to the control plane).

## Documents

- [Architecture](ARCHITECTURE.md): bootstrap, distributed workers, storage, reconciliation, operators and security.
- [Bootstrap example](examples/bootstrap/cluster.yaml): manifests that place an HA `everyd` control plane and an edge worker.
- [Decisions](DECISIONS.md): blocking Milestone 1 choices, MVP decisions and open questions.
- [Roadmap](ROADMAP.md): 3-milestone MVP path.
- [Future](FUTURE.md): deferred design notes (policies, AI reviewers, packages, pipelines, simplified CRDs, `connects`, SaaS drift).

> "Everyd" is a working name pending trademark review; `everyd.dev` is not registered yet.
