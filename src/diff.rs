use crate::model::{ChangeAction, KindSchema};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

pub const REDACTED: &str = "<redacted>";

#[derive(Debug, Clone)]
pub struct ComputedDiff {
    pub action: ChangeAction,
    pub destructive: bool,
    pub diff: Value,
}

/// Computes a field-level diff strictly over fields declared in `desired_spec` (leaving unmanaged external
/// fields untouched), redacting any `sensitive` paths and flagging `replace` paths as destructive.
#[must_use]
pub fn compute_field_diff(
    desired_spec: &Value,
    observed_spec: Option<&Value>,
    schema: &KindSchema,
) -> Option<ComputedDiff> {
    let Some(observed) = observed_spec else {
        let mut diff_map = Map::new();
        flatten_created(
            "spec",
            desired_spec,
            &schema.sensitive_fields,
            &mut diff_map,
        );
        return Some(ComputedDiff {
            action: ChangeAction::Create,
            destructive: false,
            diff: Value::Object(diff_map),
        });
    };

    let mut diff_map = Map::new();
    let mut requires_replace = false;
    collect_declared_diffs(
        "spec",
        desired_spec,
        observed,
        &schema.replace_fields,
        &schema.sensitive_fields,
        &mut diff_map,
        &mut requires_replace,
    );

    if diff_map.is_empty() {
        return None;
    }

    let action = if requires_replace {
        ChangeAction::Replace
    } else {
        ChangeAction::Update
    };

    Some(ComputedDiff {
        action,
        destructive: requires_replace,
        diff: Value::Object(diff_map),
    })
}

fn collect_declared_diffs(
    prefix: &str,
    desired: &Value,
    observed: &Value,
    replace_fields: &[String],
    sensitive_fields: &[String],
    out: &mut Map<String, Value>,
    requires_replace: &mut bool,
) {
    match (desired, observed) {
        (Value::Object(d_map), Value::Object(o_map)) => {
            for (k, d_val) in d_map {
                let path = format!("{prefix}.{k}");
                match o_map.get(k) {
                    Some(o_val) => collect_declared_diffs(
                        &path,
                        d_val,
                        o_val,
                        replace_fields,
                        sensitive_fields,
                        out,
                        requires_replace,
                    ),
                    None => {
                        if is_path_match(&path, replace_fields) {
                            *requires_replace = true;
                        }
                        let shown = format_value(&path, d_val, sensitive_fields);
                        out.insert(path, Value::String(format!("<unset> -> {shown}")));
                    }
                }
            }
        }
        _ => {
            if desired != observed {
                if is_path_match(prefix, replace_fields) {
                    *requires_replace = true;
                }
                let from = format_value(prefix, observed, sensitive_fields);
                let to = format_value(prefix, desired, sensitive_fields);
                out.insert(prefix.to_string(), Value::String(format!("{from} -> {to}")));
            }
        }
    }
}

fn flatten_created(
    prefix: &str,
    desired: &Value,
    sensitive_fields: &[String],
    out: &mut Map<String, Value>,
) {
    if let Value::Object(map) = desired {
        for (k, v) in map {
            let path = format!("{prefix}.{k}");
            flatten_created(&path, v, sensitive_fields, out);
        }
    } else {
        let shown = format_value(prefix, desired, sensitive_fields);
        out.insert(prefix.to_string(), Value::String(format!("+ {shown}")));
    }
}

fn format_value(path: &str, val: &Value, sensitive_fields: &[String]) -> String {
    if is_path_match(path, sensitive_fields) {
        return REDACTED.to_string();
    }
    match val {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn is_path_match(path: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|p| p == path || path.strip_prefix("spec.").is_some_and(|s| s == p))
}

/// Deterministic SHA-256 hash binding a Change to exact target, action, spec, proposedSpec, and observed state.
#[must_use]
pub fn compute_change_hash(
    target_ref: &str,
    reason: &str,
    action: &str,
    approved_spec: &Value,
    proposed_spec: Option<&Value>,
    observed: Option<&Value>,
) -> String {
    let payload = serde_json::json!({
        "target": target_ref,
        "reason": reason,
        "action": action,
        "approvedSpec": canonicalize(approved_spec),
        "proposedSpec": proposed_spec.map(canonicalize),
        "observed": observed.map(canonicalize),
    });
    let encoded = serde_json::to_vec(&payload).unwrap_or_default();
    let digest = Sha256::digest(&encoded);
    format!("sha256:{}", hex::encode(digest))
}

fn canonicalize(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, canonicalize(v))).collect();
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize).collect()),
        other => other.clone(),
    }
}
