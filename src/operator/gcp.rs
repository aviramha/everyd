use super::{BoxFuture, Observed, Operator, OperatorError};
use crate::gcp::GcpAuth;
use crate::model::KindSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

/// Built-in operator for `gcp.everyd.dev/v1` `CloudSqlInstance` using Cloud SQL Admin REST API + OIDC/ADC.
pub struct CloudSqlOperator {
    gcp: GcpAuth,
}

impl CloudSqlOperator {
    #[must_use]
    pub fn new(gcp: GcpAuth) -> Self {
        Self { gcp }
    }

    fn parse_id(id: &str) -> Result<(&str, &str), OperatorError> {
        id.split_once('/').ok_or_else(|| {
            OperatorError::Failed(format!(
                "invalid CloudSqlInstance ID `{id}` (expected project/name)"
            ))
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SqlInstanceResp {
    name: String,
    project: Option<String>,
    region: String,
    database_version: String,
    state: String,
    connection_name: Option<String>,
    settings: Option<SqlSettings>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SqlSettings {
    availability_type: Option<String>,
    #[serde(default)]
    database_flags: Vec<SqlFlag>,
    ip_configuration: Option<SqlIpConfig>,
    #[serde(default)]
    user_labels: HashMap<String, String>,
}

#[derive(Deserialize)]
struct SqlFlag {
    name: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SqlIpConfig {
    require_ssl: Option<bool>,
    #[serde(default)]
    authorized_networks: Vec<Value>,
}

impl Operator for CloudSqlOperator {
    fn schema(&self) -> KindSchema {
        KindSchema {
            replace_fields: vec![
                "project".to_string(),
                "region".to_string(),
                "engine".to_string(),
            ],
            sensitive_fields: vec!["status.url".to_string()],
        }
    }

    fn observe<'a>(
        &'a self,
        id: &'a str,
        _spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<Observed, OperatorError>> {
        Box::pin(async move {
            let (project, instance) = Self::parse_id(id)?;
            let token = self
                .gcp
                .access_token()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            let url = format!(
                "https://sqladmin.googleapis.com/v1/projects/{project}/instances/{instance}"
            );
            let resp = self
                .gcp
                .http()
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            if resp.status().as_u16() == 404 {
                return Err(OperatorError::NotFound);
            }
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(OperatorError::Failed(format!(
                    "Cloud SQL observe failed ({status}): {body}"
                )));
            }

            let info: SqlInstanceResp = resp
                .json()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            let settings = info.settings.as_ref();
            let ha = settings
                .and_then(|s| s.availability_type.as_deref())
                .is_some_and(|t| t == "REGIONAL");
            let iam_auth = settings.is_some_and(|s| {
                s.database_flags
                    .iter()
                    .any(|f| f.name == "cloudsql.iam_authentication" && f.value == "on")
            });
            let require_ssl = settings
                .and_then(|s| s.ip_configuration.as_ref())
                .and_then(|ip| ip.require_ssl)
                .unwrap_or(false);
            let connector_only = settings
                .and_then(|s| s.ip_configuration.as_ref())
                .is_some_and(|ip| ip.authorized_networks.is_empty());

            let conn_name = info
                .connection_name
                .unwrap_or_else(|| format!("{project}:{}:{}", info.region, info.name));
            let spec = json!({
                "project": info.project.unwrap_or_else(|| project.to_string()),
                "region": info.region,
                "engine": info.database_version,
                "highAvailability": ha,
                "iamAuth": iam_auth,
                "requireSsl": require_ssl,
                "connectorOnly": connector_only,
            });
            let status = json!({
                "state": info.state,
                "connectionName": conn_name,
                "url": format!("cloudsql://{conn_name}/everyd?auth=gcp-iam"),
            });

            Ok(Observed {
                spec,
                status,
                ready: info.state == "RUNNABLE",
            })
        })
    }

    fn create<'a>(
        &'a self,
        key: &'a str,
        name: &'a str,
        want: &'a Value,
    ) -> BoxFuture<'a, Result<String, OperatorError>> {
        Box::pin(async move {
            let project = want
                .get("project")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    OperatorError::Failed("CloudSqlInstance missing spec.project".to_string())
                })?;
            let region = want.get("region").and_then(|v| v.as_str()).ok_or_else(|| {
                OperatorError::Failed("CloudSqlInstance missing spec.region".to_string())
            })?;
            let engine = want
                .get("engine")
                .and_then(|v| v.as_str())
                .unwrap_or("POSTGRES_17");
            let tier = want
                .get("tier")
                .and_then(|v| v.as_str())
                .unwrap_or("db-custom-2-7680");
            let ha = want
                .get("highAvailability")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let iam_auth = want.get("iamAuth").and_then(Value::as_bool).unwrap_or(true);
            let require_ssl = want
                .get("requireSsl")
                .and_then(Value::as_bool)
                .unwrap_or(true);

            let token = self
                .gcp
                .access_token()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            let mut flags = Vec::new();
            if iam_auth {
                flags.push(json!({ "name": "cloudsql.iam_authentication", "value": "on" }));
            }

            let sanitized_label = sanitize_gcp_label(key);
            let body = json!({
                "name": name,
                "region": region,
                "databaseVersion": engine,
                "settings": {
                    "tier": tier,
                    "availabilityType": if ha { "REGIONAL" } else { "ZONAL" },
                    "databaseFlags": flags,
                    "ipConfiguration": {
                        "requireSsl": require_ssl,
                        "authorizedNetworks": [],
                    },
                    "userLabels": {
                        "everyd-key": sanitized_label,
                    },
                },
            });

            let url = format!("https://sqladmin.googleapis.com/v1/projects/{project}/instances");
            let resp = self
                .gcp
                .http()
                .post(&url)
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(OperatorError::Failed(format!(
                    "Cloud SQL create failed ({status}): {text}"
                )));
            }

            Ok(format!("{project}/{name}"))
        })
    }

    fn update<'a>(
        &'a self,
        id: &'a str,
        want: &'a Value,
    ) -> BoxFuture<'a, Result<(), OperatorError>> {
        Box::pin(async move {
            let (project, instance) = Self::parse_id(id)?;
            let ha = want
                .get("highAvailability")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let iam_auth = want.get("iamAuth").and_then(Value::as_bool).unwrap_or(true);
            let require_ssl = want
                .get("requireSsl")
                .and_then(Value::as_bool)
                .unwrap_or(true);

            let token = self
                .gcp
                .access_token()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            let mut flags = Vec::new();
            if iam_auth {
                flags.push(json!({ "name": "cloudsql.iam_authentication", "value": "on" }));
            }
            let body = json!({
                "settings": {
                    "availabilityType": if ha { "REGIONAL" } else { "ZONAL" },
                    "databaseFlags": flags,
                    "ipConfiguration": {
                        "requireSsl": require_ssl,
                    },
                },
            });

            let url = format!(
                "https://sqladmin.googleapis.com/v1/projects/{project}/instances/{instance}"
            );
            let resp = self
                .gcp
                .http()
                .patch(&url)
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(OperatorError::Failed(format!(
                    "Cloud SQL update failed ({status}): {text}"
                )));
            }
            Ok(())
        })
    }

    fn delete<'a>(
        &'a self,
        id: &'a str,
        _spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<(), OperatorError>> {
        Box::pin(async move {
            let (project, instance) = Self::parse_id(id)?;
            let token = self
                .gcp
                .access_token()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            let url = format!(
                "https://sqladmin.googleapis.com/v1/projects/{project}/instances/{instance}"
            );
            let resp = self
                .gcp
                .http()
                .delete(&url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            if resp.status().as_u16() == 404 {
                return Ok(());
            }
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(OperatorError::Failed(format!(
                    "Cloud SQL delete failed ({status}): {text}"
                )));
            }
            Ok(())
        })
    }

    fn find<'a>(
        &'a self,
        key: &'a str,
        name: &'a str,
        spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<String, OperatorError>> {
        Box::pin(async move {
            let project = spec_hint
                .get("project")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    OperatorError::Failed("CloudSqlInstance find missing spec.project".to_string())
                })?;
            let token = self
                .gcp
                .access_token()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            let url = format!("https://sqladmin.googleapis.com/v1/projects/{project}/instances");
            let resp = self
                .gcp
                .http()
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(OperatorError::Failed(format!(
                    "Cloud SQL list failed ({status}): {text}"
                )));
            }

            #[derive(Deserialize)]
            struct ListResp {
                #[serde(default)]
                items: Vec<SqlInstanceResp>,
            }
            let list: ListResp = resp
                .json()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            let wanted_label = sanitize_gcp_label(key);

            for inst in list.items {
                let label_match = inst
                    .settings
                    .as_ref()
                    .and_then(|s| s.user_labels.get("everyd-key"))
                    .is_some_and(|v| v == &wanted_label);
                if label_match || inst.name == name {
                    return Ok(format!("{project}/{}", inst.name));
                }
            }
            Err(OperatorError::NotFound)
        })
    }
}

/// Built-in operator for `gcp.everyd.dev/v1` `WorkloadIdentityBinding` (IAM WIF provider for GitHub OIDC).
pub struct WorkloadIdentityOperator {
    gcp: GcpAuth,
}

impl WorkloadIdentityOperator {
    #[must_use]
    pub fn new(gcp: GcpAuth) -> Self {
        Self { gcp }
    }
}

impl Operator for WorkloadIdentityOperator {
    fn schema(&self) -> KindSchema {
        KindSchema {
            replace_fields: vec!["project".to_string(), "pool".to_string()],
            sensitive_fields: Vec::new(),
        }
    }

    fn observe<'a>(
        &'a self,
        id: &'a str,
        _spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<Observed, OperatorError>> {
        Box::pin(async move {
            let token = self
                .gcp
                .access_token()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            let url = format!("https://iam.googleapis.com/v1/{id}");
            let resp = self
                .gcp
                .http()
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            if resp.status().as_u16() == 404 {
                return Err(OperatorError::NotFound);
            }
            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(OperatorError::Failed(format!(
                    "WIF observe failed ({status}): {body}"
                )));
            }
            let raw: Value = resp
                .json()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            let active = raw.get("state").and_then(|v| v.as_str()) == Some("ACTIVE");
            let spec = json!({
                "issuer": raw.pointer("/oidc/issuerUri").cloned().unwrap_or(Value::Null),
                "condition": raw.get("attributeCondition").cloned().unwrap_or(Value::Null),
            });
            Ok(Observed {
                spec,
                status: json!({ "resourceName": id, "state": raw.get("state").cloned().unwrap_or(Value::Null) }),
                ready: active,
            })
        })
    }

    fn create<'a>(
        &'a self,
        _key: &'a str,
        name: &'a str,
        want: &'a Value,
    ) -> BoxFuture<'a, Result<String, OperatorError>> {
        Box::pin(async move {
            let project = want
                .get("project")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    OperatorError::Failed(
                        "WorkloadIdentityBinding missing spec.project".to_string(),
                    )
                })?;
            let pool = want.get("pool").and_then(|v| v.as_str()).ok_or_else(|| {
                OperatorError::Failed("WorkloadIdentityBinding missing spec.pool".to_string())
            })?;
            let issuer = want
                .get("issuer")
                .and_then(|v| v.as_str())
                .unwrap_or("https://token.actions.githubusercontent.com");
            let condition = want.get("condition").and_then(|v| v.as_str()).unwrap_or("");

            let token = self
                .gcp
                .access_token()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            let parent =
                format!("projects/{project}/locations/global/workloadIdentityPools/{pool}");
            let url = format!(
                "https://iam.googleapis.com/v1/{parent}/providers?workloadIdentityPoolProviderId={name}"
            );
            let body = json!({
                "displayName": name,
                "attributeMapping": {
                    "google.subject": "assertion.sub",
                    "attribute.repository": "assertion.repository",
                    "attribute.ref": "assertion.ref",
                },
                "attributeCondition": condition,
                "oidc": {
                    "issuerUri": issuer,
                },
            });
            let resp = self
                .gcp
                .http()
                .post(&url)
                .bearer_auth(&token)
                .json(&body)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(OperatorError::Failed(format!(
                    "WIF create failed ({status}): {text}"
                )));
            }
            Ok(format!("{parent}/providers/{name}"))
        })
    }

    fn update<'a>(
        &'a self,
        id: &'a str,
        want: &'a Value,
    ) -> BoxFuture<'a, Result<(), OperatorError>> {
        Box::pin(async move {
            let condition = want.get("condition").and_then(|v| v.as_str()).unwrap_or("");
            let token = self
                .gcp
                .access_token()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            let url = format!("https://iam.googleapis.com/v1/{id}?updateMask=attributeCondition");
            let resp = self
                .gcp
                .http()
                .patch(&url)
                .bearer_auth(&token)
                .json(&json!({ "attributeCondition": condition }))
                .send()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(OperatorError::Failed(format!(
                    "WIF update failed ({status}): {text}"
                )));
            }
            Ok(())
        })
    }

    fn delete<'a>(
        &'a self,
        id: &'a str,
        _spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<(), OperatorError>> {
        Box::pin(async move {
            let token = self
                .gcp
                .access_token()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            let url = format!("https://iam.googleapis.com/v1/{id}");
            let resp = self
                .gcp
                .http()
                .delete(&url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
            if resp.status().as_u16() == 404 {
                return Ok(());
            }
            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                return Err(OperatorError::Failed(format!(
                    "WIF delete failed ({status}): {text}"
                )));
            }
            Ok(())
        })
    }

    fn find<'a>(
        &'a self,
        _key: &'a str,
        name: &'a str,
        spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<String, OperatorError>> {
        Box::pin(async move {
            let project = spec_hint
                .get("project")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    OperatorError::Failed(
                        "WorkloadIdentityBinding find missing spec.project".to_string(),
                    )
                })?;
            let pool = spec_hint
                .get("pool")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    OperatorError::Failed(
                        "WorkloadIdentityBinding find missing spec.pool".to_string(),
                    )
                })?;
            let candidate = format!(
                "projects/{project}/locations/global/workloadIdentityPools/{pool}/providers/{name}"
            );
            let _ = self.observe(&candidate, spec_hint).await?;
            Ok(candidate)
        })
    }
}

fn sanitize_gcp_label(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(63)
        .collect()
}
