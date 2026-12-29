use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use time::OffsetDateTime;
use uuid::Uuid;

pub const CORE_API_VERSION: &str = "core.everyd.dev/v1";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderConfig {
    pub name: String,
    pub namespace: Option<String>,
    pub kms_key: Option<String>,
    pub pqc_public_key: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalMode {
    #[default]
    Auto,
    OnDrift,
    Always,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OnDelete {
    #[default]
    Delete,
    Retain,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub approval: ApprovalMode,
    #[serde(default)]
    pub on_delete: OnDelete,
    #[serde(default)]
    pub state_store: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

/// Strict 4-key Kubernetes-shaped resource (`apiVersion`, `kind`, `metadata`, `spec`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceManifest {
    pub api_version: String,
    pub kind: String,
    pub metadata: Metadata,
    #[serde(default = "default_json_object")]
    pub spec: Value,
}

fn default_json_object() -> Value {
    Value::Object(serde_json::Map::new())
}

impl ResourceManifest {
    /// Returns true for strictly global (cluster-scoped) kinds.
    #[must_use]
    pub fn is_global_kind(api_version: &str, kind: &str) -> bool {
        api_version == CORE_API_VERSION && kind == "Namespace"
    }

    #[must_use]
    pub fn is_global(&self) -> bool {
        Self::is_global_kind(&self.api_version, &self.kind)
    }

    /// Deterministic crash-safety key used by `Create(key, ...)` and `Find(key)`.
    #[must_use]
    pub fn crash_safety_key(&self) -> String {
        match &self.metadata.namespace {
            Some(ns) => format!("everyd/{ns}/{}/{}", self.kind, self.metadata.name),
            None => format!("everyd/_global/{}/{}", self.kind, self.metadata.name),
        }
    }

    #[must_use]
    pub fn short_ref(&self) -> String {
        format!("{}/{}", self.kind, self.metadata.name)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredResource {
    pub id: Uuid,
    pub api_version: String,
    pub kind: String,
    pub namespace: Option<String>,
    pub name: String,
    pub owner: String,
    pub metadata: Metadata,
    pub spec: Value,
    pub observed: Option<Value>,
    pub status: Value,
    pub external_id: Option<String>,
    pub ready: bool,
    pub generation: i64,
    pub revision: i64,
    #[serde(with = "time::serde::rfc3339::option")]
    pub last_observed_at: Option<OffsetDateTime>,
}

impl StoredResource {
    #[must_use]
    pub fn short_ref(&self) -> String {
        format!("{}/{}", self.kind, self.name)
    }

    #[must_use]
    pub fn crash_safety_key(&self) -> String {
        match &self.namespace {
            Some(ns) => format!("everyd/{ns}/{}/{}", self.kind, self.name),
            None => format!("everyd/_global/{}/{}", self.kind, self.name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeReason {
    Apply,
    Drift,
    Delete,
}

impl ChangeReason {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apply => "apply",
            Self::Drift => "drift",
            Self::Delete => "delete",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeAction {
    Create,
    Update,
    Replace,
    Delete,
}

impl ChangeAction {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Replace => "replace",
            Self::Delete => "delete",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeDecision {
    Pending,
    Approved,
    Rejected,
    Accepted,
}

impl ChangeDecision {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Accepted => "accepted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangePhase {
    Waiting,
    Running,
    Applied,
    Rejected,
    Failed,
    Stale,
}

impl ChangePhase {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Running => "running",
            Self::Applied => "applied",
            Self::Rejected => "rejected",
            Self::Failed => "failed",
            Self::Stale => "stale",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredChange {
    pub id: Uuid,
    pub name: String,
    pub namespace: String,
    pub target_id: Uuid,
    pub target_ref: String,
    pub batch_id: Uuid,
    pub reason: String,
    pub action: String,
    pub destructive: bool,
    pub proposed_spec: Option<Value>,
    pub diff: Value,
    pub hash: String,
    pub decision: String,
    pub phase: String,
    pub lease_epoch: i64,
    pub create_intent_key: Option<String>,
    pub actor: String,
    pub approved_by: Option<String>,
    pub error: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// Static schema hints provided by operators for destructive/sensitive field detection.
#[derive(Debug, Clone, Default)]
pub struct KindSchema {
    pub replace_fields: Vec<String>,
    pub sensitive_fields: Vec<String>,
}
