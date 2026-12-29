# Future design notes

Preserves ideas explored for v2 and beyond so v1 stays minimal without backing us into a corner.

## v2: Continuous distributed `everyd` cluster

Wraps the exact same v1 PostgreSQL schema and engine in a long-running control plane:

- **Stateless HA `everyd` server:** N active-active replicas over private PostgreSQL (`LISTEN/NOTIFY` watches), holding **zero** external credentials. TLS everywhere; OIDC sign-in for humans and CI (refuses non-localhost bind without OIDC+TLS; `EVERYD_FIRST_ADMIN` bootstraps initial admin).
- **Strict per-kind Kubernetes RBAC:** adds global `ClusterRole` / `ClusterRoleBinding` and namespaced `Role` / `RoleBinding` (pre-seeded `viewer`, `editor`, `admin`). Deny-by-default for users (`get`/`apply`/`approve`, no self-approval) and operators (`lease` scoped to exact kinds and namespaces).
- **Distributed operators:** operators run wherever targets live (core cluster, private VPC, separate AWS account) using their own native identity (IRSA, K8s ServiceAccount, Vault), connect **outbound over TLS** to `everyd` (OIDC workload identity or mTLS), never touch PostgreSQL directly, and pull fenced `SKIP LOCKED` leases.
- **Bootstrap (`everyctl bootstrap ./cluster`):** declares PostgreSQL (`onDelete: retain`), HA `everyd`, and initial operators as normal manifests; `everyctl` places them locally, waits for TLS+OIDC health, and runs a normal `apply` against `everyd` so operators adopt the existing objects via `Find(key)` with no separate state-transfer protocol.

## Governance as `Change` operators (`Policy`, AI reviewers, bots)

Because every proposed mutation is a watchable `Change` resource, governance plugs in without bloating `everyd` core:

- **`ClusterPolicy` / `Policy`:** strict global vs. namespaced policies setting approval rules and drift modes per namespace/kind. Every matching global and namespaced policy must pass, so namespace rules can only be stricter.
- **AI & webhook reviewers:** normal operators watching `kind: Change` (`decision: pending`). They read the secret-redacted `diff` with no tools or credentials and record `approve`, `deny` or `escalate` (timeouts/errors always `escalate`). Destructive changes and RBAC/policy/namespace-label edits always require a human other than the author (with audited `--bypass`).
- **Workflow operators:** Slack approval bots, GitHub PR comment/drift-to-PR bots, and maintenance-window gates are plain operators watching `kind: Change`.

## Packaging and releases (`Package`, `Installation`, `Pipeline`)

- **OCI `Package` + `Installation`:** bundles `config.schema.yaml`, `resources/`, and container images locked to digests (`artifacts:` — undeclared images rejected at build and admission). `everyctl package mirror` copies packages and images into private registries without editing manifests. Staging and prod are labelled namespaces installing the same package with different `config`.
- **Expressions:** extend `${ref(...)}` with `${config.*}`, `${artifacts.*}`, `${pipeline(...)}`, `when`, `forEach` and build-time generators — still typed CEL, never text templating.
- **`Pipeline`:** advances pinned package digests across namespaces through gates (`healthy`, `job`, `approval`), with pause-on-rollback and optional `record: git` PRs. Separate staging/prod servers share the `Pipeline`; prod reads staging gate status without staging ever holding prod credentials.

## Simplified CRDs (`Definition`)

- External-API kinds never need CRD YAML (operators auto-register their kinds and schemas).
- **`ClusterDefinition` / `Definition`:** declare custom `group`/`kind` + `schema` in plain YAML:
  - With `resources:` + `status:`, expands into owned child Everyd resources (golden paths like `WebService` or `OrgTeam`), so child `Change`s pass through all approvals and blast-radius diffs automatically.
  - Without `resources:`, defines a validated, versioned data/config kind (typed ConfigMap) that other resources can `${ref(...)}`.

## Workload dependencies (`connects`) and cross-namespace sharing

- **Universal `metadata.allow`:** any resource (`Service`, `Database`, `Topic`) can allow other namespaces to `${ref("ns/Kind/name")}` or connect to it — no separate `Export` kind. Deleting a still-referenced resource fails.
- **`spec.connects` as an operator capability:** workloads list targets directly (no `Binding` kind). The target operator implements `Grant(caller, access)` (e.g. creating an isolated PostgreSQL user or IAM policy) and the caller operator injects env vars + platform network rules. The engine opens new grants before rollout and revokes old ones after, honestly reporting partial enforcement.

## Broad ecosystem ("for everything")

- **SaaS onboarding (`import`):** optional `List` capability on operators; `everyctl import` writes resources with `approval: onDrift` and `onDelete: retain` and guarantees zero pending `Change`s right after import. Combined with field-level ownership and a **drift circuit-breaker** (backing off when fighting an external controller like SCIM), managing existing SaaS objects and non-deletable singletons is safe by default.
- **Terraform adapter & Helm:** run existing Terraform providers via their plugin protocol inside an adapter operator (encrypting provider state and keeping it out of `Change` diffs/history), and support existing Helm charts.
- **Previews:** optional `Isolate` operator capability (mirrord default) so `everyctl preview create` isolates changed workloads and stateful write targets while sharing the rest.
- **Composite code operators:** allow operators to emit desired child resources back to the engine so dynamic code-based abstractions still flow through `Change` approvals.
