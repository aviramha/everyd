# Future design notes

Preserves ideas explored for post-MVP use cases so the MVP stays minimal without backing us into a corner.

## Governance as `Change` operators (`Policy`, AI reviewers, bots)

Because every proposed mutation is a watchable `Change` resource, governance plugs in without bloating `everyd` core:

- **`ClusterPolicy` / `Policy`:** strict global vs. namespaced policies setting approval rules and drift modes per namespace/kind. Every matching global and namespaced policy must pass, so namespace rules can only be stricter.
- **AI & webhook reviewers:** implemented as normal operators watching `kind: Change` (`decision: pending`). They read the secret-redacted `diff` with no tools or credentials and record `approve`, `deny` or `escalate` (timeouts/errors always `escalate`). Destructive changes and RBAC/policy/namespace-label edits always require a human other than the author (with audited `--bypass`).
- **Workflow operators:** Slack approval bots, GitHub PR comment/drift-to-PR bots, and maintenance-window gates are all plain operators watching `kind: Change`.

## Packaging and releases (`Package`, `Installation`, `Pipeline`)

- **OCI `Package` + `Installation`:** bundles `config.schema.yaml`, `resources/`, and container images locked to digests (`artifacts:` — undeclared images rejected at build and admission). `everyctl package mirror` mirrors packages and images into private registries without editing manifests. Staging and prod are labelled namespaces installing the same package with different `config` (and separate per-env operators).
- **Expressions:** extend `${ref(...)}` with `${config.*}`, `${artifacts.*}`, `${pipeline(...)}`, `when`, `forEach` and build-time generators — still typed CEL, never text templating.
- **`Pipeline`:** advances pinned package digests across namespaces through gates (`healthy`, `job`, `approval`), with pause-on-rollback and optional `record: git` PRs. Separate staging/prod servers share the `Pipeline`; prod reads staging gate status without staging ever holding prod credentials.

## Simplified CRDs (`Definition`)

- External-API kinds never need CRD YAML (operators auto-register their kinds and schemas on connect).
- **`ClusterDefinition` / `Definition`:** lets teams declare custom `group`/`kind` + `schema` in plain YAML:
  - With `resources:` + `status:`, it expands into owned child Everyd resources (golden paths like `WebService` or `OrgTeam`), so child `Change`s pass through all policies, approvals and blast-radius diffs automatically.
  - Without `resources:`, it defines a validated, versioned data/config kind (typed ConfigMap) that other resources can `${ref(...)}`.

## Workload dependencies (`connects`) and cross-namespace sharing

- **Universal `metadata.allow`:** any resource (`Service`, `Database`, `Topic`) can allow other namespaces to `${ref("ns/Kind/name")}` or connect to it — no separate `Export` kind. Deleting a still-referenced resource fails.
- **`spec.connects` as an operator capability:** workloads list targets directly (no `Binding` kind). The target operator implements `Grant(caller, access)` (e.g. creating an isolated PostgreSQL user or IAM policy) and the caller operator injects env vars + platform network rules. The engine opens new grants before rollout and revokes old ones after, honestly reporting partial enforcement (e.g. shared DB server limits or CNI limitations).

## Broad ecosystem ("for everything")

- **SaaS onboarding (`import`):** optional `List` capability on operators; `everyctl import` writes resources with `approval: onDrift` and `onDelete: retain` and guarantees zero pending `Change`s right after import. Combined with field-level ownership and a **drift circuit-breaker** (backing off when fighting an external controller like SCIM), managing existing SaaS objects and non-deletable singletons is safe by default.
- **Terraform adapter & Helm:** run existing Terraform providers via their plugin protocol inside an adapter operator (encrypting provider state and keeping it out of `Change` diffs/history), and support existing Helm charts.
- **Previews:** optional `Isolate` operator capability (mirrord default) so `everyctl preview create` isolates changed workloads and stateful write targets while sharing the rest.
- **Composite code operators:** allow operators to emit desired child resources back to the engine so dynamic code-based abstractions still flow through `Change` approvals.
