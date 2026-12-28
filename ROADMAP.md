# Roadmap (MVP)

Three milestones to reach a secure, bootstrapped, distributed `everyd` cluster. Each milestone is done when its check passes.

| | Milestone | Done when |
|---|---|---|
| 1 | **Local engine & `Change` loop.** Run `everyctl --local` with a Docker operator: declare a container, apply, observe drift as `Change` resources, approve destructive changes | Killing `everyctl` at any point during create/update/delete never loses the container or creates a duplicate |
| 2 | **Secure distributed server.** Run HA `everyd` replicas over private PostgreSQL (partial unique index, dependency-aware `SKIP LOCKED`, `lease_epoch` + `hash` CAS) with TLS, OIDC, RBAC, encrypted sensitive fields, and outbound-only distributed operators | Under load, API restarts and operator disconnects, no `Change` is missed, executed out of dependency order, or committed by an expired/unauthorized operator |
| 3 | **Self-bootstrapped cluster.** Run `everyctl bootstrap ./cluster` to place PostgreSQL (`onDelete: retain`), `everyd`, and initial operators, then adopt via normal `apply` + `Find(key)` | A fresh cluster bootstraps in one command, survives a mid-bootstrap crash via adoption, and reconciles its own compute afterward |

## After MVP

Iterated on top of this foundation — design notes preserved in [FUTURE.md](FUTURE.md):

1. Governance as `Change` operators (`ClusterPolicy`/`Policy`, human & AI/webhook reviewers, Slack/GitHub bots)
2. SaaS onboarding (`import`, drift-to-PR operator, drift circuit-breaker)
3. Packaging & releases (signed OCI `Package`, `Installation`, `Pipeline`)
4. Simplified CRDs (`Definition`), workload `connects`, Terraform provider adapter, previews

## Out of scope

- etcd wire compatibility or a Kubernetes-compatible API
- A container scheduler of our own (Everyd places compute on existing platforms)
- A web UI
