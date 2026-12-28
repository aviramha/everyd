# Future design notes

Preserves ideas explored for post-MVP use cases so the MVP stays minimal without backing us into a corner.

## Governance: unified `Policy` and AI `Reviewer`

- **`Policy`** (namespaced or `scope: global` with namespace label `match`) combines drift enforcement (`enforce`) and approval rules (`approvals`) in one resource. Every matching global and namespaced policy must pass, so namespace rules can only be stricter.
- **`Reviewer`** (AI model prompt or webhook) receives a secret-redacted plan with no tools or credentials and returns `approve`, `deny` or `escalate` (timeouts/errors always `escalate`). Destructive changes and edits to policies, reviewers, role bindings or namespace labels always require a human other than the author (with audited `--bypass`).
- **Custom `Role`** extends the built-in `viewer`/`editor`/`approver`/`admin` roles with per-kind verb rules and expiring bindings.

## Packaging and releases (`Package`, `Installation`, `Pipeline`)

- **OCI `Package` + `Installation`:** bundles `config.schema.yaml`, `resources/`, and container images locked to digests (`artifacts:` — undeclared images rejected at build and admission). `everyctl package mirror` mirrors packages and images into private registries without editing manifests. `Installation` binds `config` and `connections` per namespace (staging and prod are just labelled namespaces sharing one package).
- **Expressions:** extend `${ref(...)}` with `${config.*}`, `${artifacts.*}`, `${pipeline(...)}`, `when`, `forEach` and build-time generators — still typed CEL, never text templating.
- **`Pipeline`:** advances pinned package digests across namespaces through gates (`healthy`, `job`, `approval`), with pause-on-rollback and optional `record: git` PRs. Separate staging/prod servers share the `Pipeline` definition; prod reads staging gate status without staging ever holding prod credentials.

## Simplified CRDs (`Definition`)

- External-API kinds never need CRD YAML (`Provider` auto-registers their kinds and schemas).
- **`Definition`** (namespaced or `scope: global`) lets teams declare custom `group`/`kind` + `schema` in plain YAML:
  - With `resources:` + `status:`, it expands into owned child Everyd resources at plan time (golden paths like `WebService` or `OrgTeam`), so plans, policies and blast-radius diffs apply to the concrete children automatically.
  - Without `resources:`, it defines a validated, versioned data/config kind (typed ConfigMap) that other resources can `${ref(...)}`.

## Workload dependencies (`connects`) and cross-namespace sharing

- **Universal `metadata.allow`:** any resource (`Service`, `Database`, `Topic`, not just `Connection`) can allow other namespaces to `${ref("ns/Kind/name")}` or connect to it — no separate `Export` kind. Deleting a still-referenced resource fails the plan.
- **`spec.connects` as a provider capability:** workloads list targets directly (no `Binding` kind). The target provider implements `Grant(caller, access)` (e.g. creating an isolated PostgreSQL user or IAM policy) and the caller provider injects env vars + platform network rules. Engine opens new grants before rollout and revokes old ones after, honestly reporting partial enforcement (e.g. shared DB server limits or CNI limitations).

## Broad ecosystem ("for everything")

- **SaaS onboarding (`import`):** optional `List` capability on operators; `everyctl import` writes observe-only resources with `onDelete: retain` and guarantees an empty initial `plan`. Combined with field-level ownership and a **drift circuit-breaker** (backing off when fighting an external controller like SCIM), managing existing SaaS objects and non-deletable singletons is safe by default.
- **Terraform adapter & Helm:** run existing Terraform providers via their plugin protocol (encrypting provider state and keeping it out of plans/history), and support existing Helm charts.
- **Previews:** optional `Isolate` provider capability (mirrord default) so `everyctl preview create` isolates changed workloads and stateful write targets while sharing the rest.
- **Composite code operators:** allow operators to emit desired child resources back to the engine during planning so dynamic code-based abstractions still pass through plans and approvals.
