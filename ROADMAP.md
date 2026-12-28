# Roadmap

Start with a zero-daemon v1 usable from CI, then add the continuous distributed `everyd` server on the exact same PostgreSQL schema. Each milestone is done when its check passes.

| | Milestone | Done when |
|---|---|---|
| 1 | **v1 local & PostgreSQL one-shot engine.** `everyctl sync --propose` / `--apply` with a Docker operator: `Change` table (partial unique index, `resource_deps` DAG `SKIP LOCKED`, `lease_epoch` + `hash` CAS), encrypted `sensitive: true` fields, destructive approval gate | Killing `everyctl` mid-create/update/delete never loses or duplicates a container; overlapping runs never race or apply stale approvals |
| 2 | **v1 CI workflow + first real operator** (e.g. AWS/K8s or GitHub). PRs run `sync --propose`, merges run `sync --apply`, scheduled workflow checks drift (`reason: drift`) | A real resource is managed end-to-end from GitHub Actions with OIDC creds, empty diff after sync, and destructive changes blocked until approved |
| 3 | **v2 continuous distributed `everyd` server.** Wrap the same engine + PostgreSQL in HA `everyd` replicas (TLS, OIDC, Kubernetes-style RBAC), outbound-only distributed operators, and `everyctl bootstrap` placing `everyd` compute | A fresh cluster bootstraps in one command, survives mid-bootstrap crash via `Find(key)` adoption, and reconciles continuously across multiple networks |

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
