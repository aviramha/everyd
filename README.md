# Everyd (v1 MVP)

A control plane for anything. You declare desired state; Everyd reads live state, turns every proposed mutation — from an `apply` or from live drift — into a first-class `Change` resource in PostgreSQL, gates destructive changes, and applies approved changes safely.

> **Status: v1 MVP design.** Nothing here is implemented yet. v1 runs as a **one-shot CLI/CI engine over PostgreSQL** — no always-on server or compute to manage yet. Continuous reconciliation, distributed operators, RBAC and cluster bootstrap build on the exact same PostgreSQL schema in v2 (see [FUTURE.md](FUTURE.md)).

## v1 scope

Run Everyd directly from CI (or a laptop) with zero control-plane compute:

1. **One-shot reconcile (`everyctl sync`):** reads manifests and PostgreSQL state, runs local operator subprocesses to `Observe` live reality, emits first-class `Change` resources (`--propose` on PRs or scheduled drift checks), and executes approved `Change`s in dependency order (`--apply` on merge).
2. **PostgreSQL as the coordination backbone:** enforces at most one active `Change` per resource (partial unique index), executes dependency graphs with `SKIP LOCKED`, fences concurrent CI runs with `lease_epoch` + `hash` CAS, and keeps full encrypted audit history.
3. **First-class `Change`:** unifies `plan`, `drift`, `approve`, and audit history into one resource. `resource.spec` always holds approved desired state, `status.observed` holds live reality, and pending proposals live on `Change`.
4. **Minimal core:** just 2 v1 core kinds (`Namespace`, `Change`), 5-call crash-safe operators using CI's native credentials (e.g. GitHub OIDC, `KUBECONFIG`), and no daemon to operate.

## What it looks like

```console
# On a pull request (or scheduled drift check): observe everything and propose Changes
$ everyctl sync --propose ./examples/ci
NAME              TARGET               REASON   ACTION    DECISION   PHASE
rds-orders-0001   RdsInstance/orders   apply    replace   pending    waiting (destructive)
api-0002          Deployment/api       apply    update    pending    waiting

# Approve a destructive Change by its exact hash, then apply on merge
$ everyctl approve Change/rds-orders-0001 --hash sha256:9f2c...
$ everyctl sync --apply ./examples/ci
RdsInstance/orders   applied (ready)
Deployment/api       applied (ready)
```

## Components (v1)

- `everyctl`: Single CLI binary containing the full engine.
- **Operators:** Local subprocesses using the runner's native credentials (CI OIDC / env / `KUBECONFIG`).
- **PostgreSQL:** The only stateful dependency (or auto-managed local PG with `--local`).

## Documents

- [Architecture](ARCHITECTURE.md): one-shot sync loop, first-class `Change`, PostgreSQL design, 5-call operators and security.
- [CI example](examples/ci/github-workflow.yaml): PR propose, merge apply, and scheduled drift check with [resources.yaml](examples/ci/resources.yaml).
- [Decisions](DECISIONS.md): blocking Milestone 1 choices, v1 decisions and open questions.
- [Roadmap](ROADMAP.md): v1 (one-shot CI) -> v2 (continuous distributed `everyd` server).
- [Future](FUTURE.md): v2 distributed `everyd` cluster + post-v2 ideas (policies, AI reviewers, packages, pipelines, simplified CRDs, `connects`, SaaS import).

> "Everyd" is a working name pending trademark review; `everyd.dev` is not registered yet.
