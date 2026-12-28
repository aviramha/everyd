# Roadmap

Start with a zero-API v1 (bootstrap PostgreSQL from your machine, run one-shot sync from CI), then add the continuous distributed `everyd` server on the exact same PostgreSQL schema. Each milestone is done when its check passes.

| | Milestone | Done when |
|---|---|---|
| 1 | **v1 local & PostgreSQL one-shot engine.** `everyctl sync --propose` / `--apply` with a Docker operator: `Change` table (partial unique index, `resource_deps` DAG `SKIP LOCKED`, `lease_epoch` + `hash` CAS), encrypted `sensitive: true` fields, destructive approval gate | Killing `everyctl` mid-create/update/delete never loses or duplicates a container; overlapping runs never race or apply stale approvals |
| 2 | **v1 PostgreSQL bootstrap + CI workflow.** `everyctl bootstrap` provisions Everyd's own PostgreSQL (`stateStore: true`, `onDelete: retain`) from your machine and adopts it via `Find(key)`; GitHub Actions connects to it for PR `--propose`, merge `--apply`, and scheduled drift checks | Fresh PostgreSQL bootstraps in one command, survives mid-bootstrap crash via adoption, and CI manages both the DB and app resources end-to-end with OIDC creds |
| 3 | **v2 continuous distributed `everyd` server.** Wrap the same engine + PostgreSQL in HA `everyd` API replicas (TLS, OIDC, Kubernetes-style RBAC) and outbound-only distributed operators | Cluster reconciles continuously across multiple networks with zero external credentials in `everyd` and strict RBAC scoping for users and operators |

## After v2

Built on top of `kind: Change` — design notes preserved in [FUTURE.md](FUTURE.md):

1. Governance as `Change` operators (`ClusterPolicy`/`Policy`, human & AI/webhook reviewers, Slack/GitHub bots)
2. SaaS onboarding (`import`, drift-to-PR operator, drift circuit-breaker)
3. Packaging & releases (signed OCI `Package`, `Installation`, `Pipeline`)
4. Simplified CRDs (`Definition`), workload `connects`, Terraform provider adapter, previews

## Out of scope

- etcd wire compatibility or a Kubernetes-compatible API
- A container scheduler of our own (Everyd places compute on existing platforms)
- A web UI
