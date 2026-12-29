-- Everyd v1 PostgreSQL schema
-- Implements etcd-like global revisions, resources, static dependency edges,
-- first-class Changes with a partial unique index (at most one active Change per resource),
-- and time-partitioned immutable Change history.

CREATE TABLE IF NOT EXISTS revisions (
    id SMALLINT PRIMARY KEY CHECK (id = 1),
    current BIGINT NOT NULL DEFAULT 0
);

INSERT INTO revisions (id, current) VALUES (1, 0) ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS resources (
    id UUID PRIMARY KEY,
    api_version TEXT NOT NULL,
    kind TEXT NOT NULL,
    namespace TEXT,
    name TEXT NOT NULL,
    owner TEXT NOT NULL,
    metadata JSONB NOT NULL DEFAULT '{}'::jsonb,
    spec JSONB NOT NULL DEFAULT '{}'::jsonb,
    observed JSONB,
    status JSONB NOT NULL DEFAULT '{}'::jsonb,
    external_id TEXT,
    ready BOOLEAN NOT NULL DEFAULT FALSE,
    generation BIGINT NOT NULL DEFAULT 1,
    revision BIGINT NOT NULL,
    last_observed_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Strict per-kind scoping: global kinds have namespace IS NULL; namespaced kinds have namespace IS NOT NULL.
CREATE UNIQUE INDEX IF NOT EXISTS resources_global_key
    ON resources (api_version, kind, name)
    WHERE namespace IS NULL;

CREATE UNIQUE INDEX IF NOT EXISTS resources_namespaced_key
    ON resources (api_version, kind, namespace, name)
    WHERE namespace IS NOT NULL;

CREATE INDEX IF NOT EXISTS resources_owner_idx ON resources (owner);
CREATE INDEX IF NOT EXISTS resources_spec_gin ON resources USING GIN (spec jsonb_path_ops);
CREATE INDEX IF NOT EXISTS resources_observed_gin ON resources USING GIN (observed jsonb_path_ops);

CREATE TABLE IF NOT EXISTS resource_deps (
    resource_id UUID NOT NULL REFERENCES resources (id) ON DELETE CASCADE,
    depends_on_id UUID NOT NULL REFERENCES resources (id) ON DELETE CASCADE,
    PRIMARY KEY (resource_id, depends_on_id),
    CHECK (resource_id <> depends_on_id)
);

CREATE INDEX IF NOT EXISTS resource_deps_depends_on_idx ON resource_deps (depends_on_id);

CREATE TABLE IF NOT EXISTS changes (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL,
    namespace TEXT NOT NULL,
    target_id UUID NOT NULL REFERENCES resources (id) ON DELETE CASCADE,
    batch_id UUID NOT NULL,
    reason TEXT NOT NULL CHECK (reason IN ('apply', 'drift', 'delete')),
    action TEXT NOT NULL CHECK (action IN ('create', 'update', 'replace', 'delete')),
    destructive BOOLEAN NOT NULL DEFAULT FALSE,
    proposed_spec JSONB,
    diff JSONB NOT NULL DEFAULT '{}'::jsonb,
    hash TEXT NOT NULL,
    decision TEXT NOT NULL DEFAULT 'pending' CHECK (decision IN ('pending', 'approved', 'rejected', 'accepted')),
    phase TEXT NOT NULL DEFAULT 'waiting' CHECK (phase IN ('waiting', 'running', 'applied', 'rejected', 'failed', 'stale')),
    lease_epoch BIGINT NOT NULL DEFAULT 0,
    lease_until TIMESTAMPTZ,
    create_intent_key TEXT,
    actor TEXT NOT NULL,
    approved_by TEXT,
    approved_at TIMESTAMPTZ,
    error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Core PostgreSQL invariant: at most one active Change per target resource.
CREATE UNIQUE INDEX IF NOT EXISTS changes_one_active
    ON changes (target_id)
    WHERE phase IN ('waiting', 'running');

CREATE UNIQUE INDEX IF NOT EXISTS changes_ns_name
    ON changes (namespace, name);

CREATE INDEX IF NOT EXISTS changes_batch_idx ON changes (batch_id);
CREATE INDEX IF NOT EXISTS changes_claim_idx
    ON changes (decision, phase, lease_until, created_at)
    WHERE decision = 'approved' AND phase = 'waiting';
CREATE INDEX IF NOT EXISTS changes_diff_gin ON changes USING GIN (diff jsonb_path_ops);

-- Time-partitioned immutable archive for completed Changes (clean retention without VACUUM bloat).
CREATE TABLE IF NOT EXISTS changes_history (
    id UUID NOT NULL,
    name TEXT NOT NULL,
    namespace TEXT NOT NULL,
    target_id UUID NOT NULL,
    batch_id UUID NOT NULL,
    reason TEXT NOT NULL,
    action TEXT NOT NULL,
    destructive BOOLEAN NOT NULL,
    proposed_spec JSONB,
    diff JSONB NOT NULL,
    hash TEXT NOT NULL,
    decision TEXT NOT NULL,
    phase TEXT NOT NULL,
    actor TEXT NOT NULL,
    approved_by TEXT,
    approved_at TIMESTAMPTZ,
    error TEXT,
    created_at TIMESTAMPTZ NOT NULL,
    completed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (id, completed_at)
) PARTITION BY RANGE (completed_at);

CREATE TABLE IF NOT EXISTS changes_history_default
    PARTITION OF changes_history DEFAULT;

CREATE INDEX IF NOT EXISTS changes_history_target_idx
    ON changes_history (target_id, completed_at DESC);
