use crate::model::{CORE_API_VERSION, DEFAULT_NAMESPACE, ResourceManifest};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct LoadedFolder {
    pub owner: String,
    pub resources: Vec<ResourceManifest>,
}

/// Loads all `*.yaml` / `*.yml` resource manifests from a directory (non-recursive except `resources/` and `namespaces/`).
pub fn load_folder(
    dir: &Path,
    owner_override: Option<&str>,
    namespace_override: Option<&str>,
) -> Result<LoadedFolder> {
    let mut yaml_files = Vec::new();
    collect_yaml_files(dir, &mut yaml_files)?;
    yaml_files.sort();

    let mut resources = Vec::new();
    for path in yaml_files {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if file_name.contains("workflow") {
            continue;
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;

        for doc in serde_yaml_ng::Deserializer::from_str(&raw) {
            let val = Value::deserialize(doc)
                .with_context(|| format!("failed to parse YAML document in {}", path.display()))?;
            if val.is_null() {
                continue;
            }
            let manifest: ResourceManifest = serde_json::from_value(val)
                .with_context(|| format!("invalid resource manifest in {}", path.display()))?;

            if manifest.is_global() && manifest.metadata.namespace.is_some() {
                bail!(
                    "global kind {}/{} in {} must not specify metadata.namespace",
                    manifest.kind,
                    manifest.metadata.name,
                    path.display()
                );
            }
            resources.push(manifest);
        }
    }

    let owner = owner_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            dir.canonicalize().ok().and_then(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(ToString::to_string)
            })
        })
        .or_else(|| {
            dir.file_name()
                .and_then(|n| n.to_str())
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());

    let default_ns = namespace_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            let mut ns_iter = resources
                .iter()
                .filter(|r| r.api_version == CORE_API_VERSION && r.kind == "Namespace")
                .map(|r| r.metadata.name.clone());
            let first = ns_iter.next()?;
            if ns_iter.next().is_none() {
                Some(first)
            } else {
                None
            }
        })
        .unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());

    for manifest in &mut resources {
        if !manifest.is_global() && manifest.metadata.namespace.is_none() {
            manifest.metadata.namespace = Some(default_ns.clone());
        }
    }

    Ok(LoadedFolder { owner, resources })
}

fn collect_yaml_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name == "resources" || name == "namespaces" {
                collect_yaml_files(&path, out)?;
            }
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("yaml" | "yml")
        ) {
            out.push(path);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RefExpr {
    pub target_short_ref: String,
    pub field_path: Vec<String>,
}

/// Statically extracts all `${ref("Kind/name")...}` targets referenced anywhere inside a resource's `spec`
/// plus explicit `metadata.dependsOn` entries.
#[must_use]
pub fn extract_dependencies(manifest: &ResourceManifest) -> BTreeSet<String> {
    let mut deps = BTreeSet::new();
    for explicit in &manifest.metadata.depends_on {
        deps.insert(explicit.clone());
    }
    collect_refs_in_value(&manifest.spec, &mut deps);
    deps
}

fn collect_refs_in_value(val: &Value, deps: &mut BTreeSet<String>) {
    match val {
        Value::String(s) => {
            if let Some(expr) = parse_ref_expr(s) {
                deps.insert(expr.target_short_ref);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs_in_value(item, deps);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_refs_in_value(v, deps);
            }
        }
        _ => {}
    }
}

/// Parses typed CEL reference expressions of the form `${ref("Kind/name")}` or `${ref("Kind/name").status.url}`.
#[must_use]
pub fn parse_ref_expr(input: &str) -> Option<RefExpr> {
    let trimmed = input.trim();
    let inner = trimmed.strip_prefix("${")?.strip_suffix('}')?.trim();
    let rest = inner.strip_prefix("ref(")?;
    let (quoted, after_call) = rest.split_once(')')?;
    let target = quoted
        .trim()
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            quoted
                .trim()
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })?;

    let field_path = if after_call.is_empty() {
        Vec::new()
    } else {
        after_call
            .strip_prefix('.')?
            .split('.')
            .filter(|seg| !seg.is_empty())
            .map(ToString::to_string)
            .collect()
    };

    Some(RefExpr {
        target_short_ref: target.to_string(),
        field_path,
    })
}

/// Resolves `${ref("Kind/name").status.field}` expressions in `spec` using a map of `Kind/name -> resource JSON`.
pub fn resolve_spec_refs(spec: &Value, lookup: &BTreeMap<String, Value>) -> Result<Value> {
    match spec {
        Value::String(s) => {
            if let Some(escaped) = s.strip_prefix("$${") {
                return Ok(Value::String(format!("${{{escaped}")));
            }
            if let Some(expr) = parse_ref_expr(s) {
                let target_doc = lookup.get(&expr.target_short_ref).ok_or_else(|| {
                    anyhow::anyhow!("unresolved reference `{}`", expr.target_short_ref)
                })?;
                if expr.field_path.is_empty() {
                    return Ok(Value::String(expr.target_short_ref));
                }
                let mut cursor = target_doc;
                for seg in &expr.field_path {
                    cursor = cursor.get(seg).ok_or_else(|| {
                        anyhow::anyhow!(
                            "reference `{}` missing field `{}`",
                            expr.target_short_ref,
                            expr.field_path.join(".")
                        )
                    })?;
                }
                return Ok(cursor.clone());
            }
            Ok(Value::String(s.clone()))
        }
        Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                resolved.push(resolve_spec_refs(item, lookup)?);
            }
            Ok(Value::Array(resolved))
        }
        Value::Object(map) => {
            let mut resolved = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                resolved.insert(k.clone(), resolve_spec_refs(v, lookup)?);
            }
            Ok(Value::Object(resolved))
        }
        other => Ok(other.clone()),
    }
}
