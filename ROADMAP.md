# Roadmap (MVP)

Three milestones to reach a secure, bootstrapped, distributed `everyd` cluster. Each milestone is done when its check passes.

| | Milestone | Done when |
|---|---|---|
| 1 | **Local engine & crash-safe loop.** Run `everyctl --local` with a Docker provider: declare a container, plan, apply, detect/revert drift via `watch` | Killing `everyctl` at any point during create/update/delete never loses the container or creates a duplicate |
| 2 | **Secure distributed server.** Run HA `everyd --role=api` replicas over PostgreSQL with TLS, OIDC, RBAC, encrypted sensitive fields, and outbound-only `everyd --role=worker` nodes scoped per `Connection` | Under load, API restarts and worker disconnects, no change is missed, applied out of order, or executed by an unauthorized/expired worker |
| 3 | **Self-bootstrapped cluster.** Run `everyctl bootstrap ./cluster` to place PostgreSQL (`onDelete: retain`) + `everyd` API + remote workers, then hand state over automatically over TLS+OIDC | A fresh cluster bootstraps in one command, survives a mid-bootstrap crash via adoption, and reconciles its own compute afterward |

## After MVP

Iterated on top of this foundation — design notes preserved in [FUTURE.md](FUTURE.md):

1. SaaS drift control (`import`, `drift accept/revert`, drift circuit-breaker)
2. Governance (`Policy` for approvals + drift, human & AI/webhook `Reviewer`, custom `Role`)
3. Packaging & releases (signed OCI `Package`, `Installation`, `Pipeline`)
4. Simplified CRDs (`Definition`), workload `connects`, Terraform provider adapter, previews

## Out of scope

- etcd wire compatibility or a Kubernetes-compatible API
- A container scheduler of our own (Everyd places compute on existing platforms)
- A web UI
