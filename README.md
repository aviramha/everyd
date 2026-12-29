# Everyd (v1 MVP)

A control plane for anything. You declare desired state; Everyd reads live state, turns every proposed mutation — from an `apply` or from live drift — into a first-class `Change` resource in PostgreSQL, gates destructive changes, and applies approved changes safely.

> **Status: v1 MVP design.** Nothing here is implemented yet. v1 needs **no API server and no always-on compute**: you bootstrap PostgreSQL once from your machine, and CI runs `everyctl` as a one-shot job against that PostgreSQL. Continuous reconciliation, an API server, distributed operators and RBAC build on the exact same PostgreSQL schema in v2 (see [FUTURE.md](FUTURE.md)).

## v1 scope

1. **Canonical state store (`everyctl bootstrap` & `sync`):** declare the PostgreSQL database once in your manifests (`stateStore: true`, `onDelete: retain`). Running `everyctl bootstrap` from your machine provisions it, initializes the schema, and adopts it via `Find(key)`. Every subsequent laptop or CI run reads the **exact same manifest** to locate and connect to it over OIDC/IAM — no DB URL or password to copy into CI.
2. **One-shot CI runs (`everyctl sync`):** CI authenticates via OIDC (GitHub WIF -> Cloud SQL IAM auth) and runs `--propose` on PRs/cron and `--apply` on merge, using local operator subprocesses with CI's native credentials.
3. **First-class `Change` in PostgreSQL:** unifies `plan`, `drift`, `approve`, and audit history into one resource. Partial unique index, dependency-aware `SKIP LOCKED`, and `lease_epoch` + `hash` CAS make overlapping CI runs safe without a server.
4. **Minimal core:** just 2 v1 core kinds (`Namespace`, `Change`), 5-call crash-safe operators, zero API server, and zero stored cloud keys.

## What it looks like

```console
# 1. Once from your machine (uses Google ADC): provision Cloud SQL + IAM/WIF, adopt into itself
$ everyctl bootstrap ./examples/ci
+ CloudSqlInstance/everyd-state   onDelete: retain, iamAuth: true
+ WorkloadIdentityBinding/ci-propose
+ WorkloadIdentityBinding/ci-apply
Initializing schema and adopting into everyd-state... done.

# 2. From CI on every PR (or hourly drift cron, via GitHub OIDC -> GCP WIF): observe & propose
$ everyctl sync --propose ./examples/ci
NAME              TARGET                    REASON   ACTION    DECISION   PHASE
orders-0001       CloudSqlInstance/orders   apply    replace   pending    waiting (destructive)
api-0002          Deployment/api            apply    update    pending    waiting

# 3. Approve any destructive Change by its exact hash, then apply on merge
$ everyctl approve Change/orders-0001 --hash sha256:9f2c...
$ everyctl sync --apply ./examples/ci
CloudSqlInstance/orders   applied (ready)
Deployment/api            applied (ready)
```

## Components (v1)

- `everyctl`: Single CLI binary containing the full engine (no API server).
- **Operators:** Local subprocesses using the machine's or CI runner's native credentials (OIDC / env / `KUBECONFIG`).
- **PostgreSQL:** The only stateful dependency (bootstrapped by `everyctl bootstrap`, or temporary local PG with `--local`).

## Documents

- [Architecture](ARCHITECTURE.md): PostgreSQL bootstrap, one-shot sync loop, first-class `Change`, PostgreSQL design, 5-call operators and security.
- [CI example](examples/ci/github-workflow.yaml): PR propose, merge apply, and scheduled drift check with [resources.yaml](examples/ci/resources.yaml).
- [Decisions](DECISIONS.md): blocking Milestone 1 choices, v1 decisions and open questions.
- [Roadmap](ROADMAP.md): v1 (zero-API CI + PG bootstrap) -> v2 (continuous distributed `everyd` server).
- [Future](FUTURE.md): v2 distributed `everyd` cluster + post-v2 ideas (policies, AI reviewers, packages, pipelines, simplified CRDs, `connects`, SaaS import).

> "Everyd" is a working name pending trademark review; `everyd.dev` is not registered yet.
