use super::{BoxFuture, Observed, Operator, OperatorError};
use crate::gcp::{GcpAuth, normalize_cloudsql_iam_user};
use crate::model::KindSchema;
use google_cloud_sql_v1::{
    client::{SqlDatabasesService, SqlInstancesService, SqlOperationsService, SqlUsersService},
    model::{
        Database, DatabaseFlags, DatabaseInstance, IpConfiguration, Settings, SqlAvailabilityType,
        SqlDatabaseVersion, User, database_instance::SqlInstanceState, ip_configuration::CaMode,
        operation::SqlOperationStatus, user::SqlUserType,
    },
};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::time::Duration;

const MAX_OP_POLLS: usize = 60;

/// Built-in operator for `gcp.everyd.dev/v1` `CloudSqlInstance` backed by the official
/// `google-cloud-sql-v1` SDK client.
pub struct CloudSqlOperator;

impl Default for CloudSqlOperator {
    fn default() -> Self {
        Self::new()
    }
}

impl CloudSqlOperator {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    fn parse_id(id: &str) -> Result<(&str, &str), OperatorError> {
        id.split_once('/').ok_or_else(|| {
            OperatorError::Failed(format!(
                "invalid CloudSqlInstance ID `{id}` (expected project/name)"
            ))
        })
    }

    async fn client() -> Result<SqlInstancesService, OperatorError> {
        SqlInstancesService::builder()
            .build()
            .await
            .map_err(|e| OperatorError::Failed(format!("failed to build Cloud SQL client: {e}")))
    }

    fn build_settings(key: Option<&str>, want: &Value) -> Settings {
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

        let mut flags = Vec::new();
        if iam_auth {
            flags.push(
                DatabaseFlags::new()
                    .set_name("cloudsql.iam_authentication")
                    .set_value("on"),
            );
        }

        let mut ip_cfg = IpConfiguration::new().set_require_ssl(require_ssl);
        if key.is_some() {
            ip_cfg = ip_cfg.set_server_ca_mode(CaMode::GoogleManagedCasCa);
        }
        if let Some(net) = want.get("privateNetwork").and_then(|v| v.as_str()) {
            ip_cfg = ip_cfg.set_private_network(net);
        }

        let mut settings = Settings::new()
            .set_tier(tier)
            .set_availability_type(if ha {
                SqlAvailabilityType::Regional
            } else {
                SqlAvailabilityType::Zonal
            })
            .set_database_flags(flags)
            .set_ip_configuration(ip_cfg);

        if let Some(k) = key {
            let mut labels = HashMap::new();
            labels.insert("everyd-key".to_string(), sanitize_gcp_label(k));
            settings = settings.set_user_labels(labels);
        }
        settings
    }

    /// Ensures the target database (`spec.database`, default `"everyd"`) and declared IAM database
    /// users (`spec.iamUsers`, plus an optional bootstrap principal granted `cloudsqlsuperuser`) exist.
    pub async fn ensure_database_and_iam_users(
        project: &str,
        instance: &str,
        spec: &Value,
        bootstrap_principal: Option<&str>,
    ) -> Result<(), OperatorError> {
        let db_name = spec
            .get("database")
            .and_then(|v| v.as_str())
            .unwrap_or("everyd");

        let db_client = SqlDatabasesService::builder().build().await.map_err(|e| {
            OperatorError::Failed(format!("failed to build Cloud SQL databases client: {e}"))
        })?;
        let existing_dbs = db_client
            .list()
            .set_project(project)
            .set_instance(instance)
            .send()
            .await
            .map_err(|e| OperatorError::Failed(format!("Cloud SQL database list failed: {e}")))?;
        if !existing_dbs.items.iter().any(|d| d.name == db_name) {
            let op = db_client
                .insert()
                .set_project(project)
                .set_instance(instance)
                .set_body(
                    Database::new()
                        .set_name(db_name)
                        .set_project(project)
                        .set_instance(instance),
                )
                .send()
                .await
                .map_err(|e| {
                    OperatorError::Failed(format!("Cloud SQL database create failed: {e}"))
                })?;
            wait_for_operation(project, &op.name).await?;
        }

        let mut desired_users: Vec<(SqlUserType, String, String)> = Vec::new();
        if let Some(entries) = spec.get("iamUsers").and_then(Value::as_array) {
            for entry in entries {
                let Some(principal) = entry.get("principal").and_then(Value::as_str) else {
                    continue;
                };
                let role = entry
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("everyd_proposer");
                let (user_type, name) = parse_iam_principal(principal);
                desired_users.push((user_type, name, role.to_string()));
            }
        }
        if let Some(bootstrap) = bootstrap_principal {
            let (user_type, name) = parse_iam_principal(bootstrap);
            if !desired_users.iter().any(|(_, n, _)| n == &name) {
                desired_users.push((user_type, name, "everyd_admin".to_string()));
            }
        }

        if desired_users.is_empty() {
            return Ok(());
        }

        let user_client = SqlUsersService::builder().build().await.map_err(|e| {
            OperatorError::Failed(format!("failed to build Cloud SQL users client: {e}"))
        })?;
        let existing_users = user_client
            .list()
            .set_project(project)
            .set_instance(instance)
            .send()
            .await
            .map_err(|e| OperatorError::Failed(format!("Cloud SQL user list failed: {e}")))?;

        for (user_type, name, role) in desired_users {
            if existing_users.items.iter().any(|u| u.name == name) {
                continue;
            }
            let mut body = User::new()
                .set_name(&name)
                .set_project(project)
                .set_instance(instance)
                .set_type(user_type);
            if role == "everyd_admin" {
                body = body.set_database_roles(["cloudsqlsuperuser"]);
            }
            let op = user_client
                .insert()
                .set_project(project)
                .set_instance(instance)
                .set_body(body)
                .send()
                .await
                .map_err(|e| {
                    OperatorError::Failed(format!("Cloud SQL user create failed for `{name}`: {e}"))
                })?;
            wait_for_operation(project, &op.name).await?;
        }
        Ok(())
    }
}

/// Extracts `(normalized_db_username, role)` pairs from `spec.iamUsers` for SQL `GRANT` provisioning.
#[must_use]
pub fn parse_iam_users_for_grants(spec: &Value) -> Vec<(String, String)> {
    let Some(entries) = spec.get("iamUsers").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let principal = entry.get("principal").and_then(Value::as_str)?;
            let role = entry.get("role").and_then(Value::as_str)?;
            let (_, name) = parse_iam_principal(principal);
            Some((name, role.to_string()))
        })
        .collect()
}

fn parse_iam_principal(principal: &str) -> (SqlUserType, String) {
    if let Some(email) = principal.strip_prefix("serviceAccount:") {
        (
            SqlUserType::CloudIamServiceAccount,
            normalize_cloudsql_iam_user(email),
        )
    } else if let Some(email) = principal.strip_prefix("group:") {
        (SqlUserType::CloudIamGroup, email.to_string())
    } else {
        let email = principal.strip_prefix("user:").unwrap_or(principal);
        if email.ends_with(".gserviceaccount.com") {
            (
                SqlUserType::CloudIamServiceAccount,
                normalize_cloudsql_iam_user(email),
            )
        } else {
            (SqlUserType::CloudIamUser, email.to_string())
        }
    }
}

async fn wait_for_operation(project: &str, op_name: &str) -> Result<(), OperatorError> {
    if op_name.is_empty() {
        return Ok(());
    }
    let client = SqlOperationsService::builder().build().await.map_err(|e| {
        OperatorError::Failed(format!("failed to build Cloud SQL operations client: {e}"))
    })?;

    let mut delay = Duration::from_secs(1);
    for _ in 0..MAX_OP_POLLS {
        let op = client
            .get()
            .set_project(project)
            .set_operation(op_name)
            .send()
            .await
            .map_err(|e| {
                OperatorError::Failed(format!("Cloud SQL operation poll failed ({op_name}): {e}"))
            })?;
        if op.status == SqlOperationStatus::Done {
            if let Some(errs) = op.error
                && !errs.errors.is_empty()
            {
                let msg = errs
                    .errors
                    .iter()
                    .map(|e| format!("{}: {}", e.code, e.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(OperatorError::Failed(format!(
                    "Cloud SQL operation {op_name} failed: {msg}"
                )));
            }
            return Ok(());
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(15));
    }
    Err(OperatorError::Failed(format!(
        "timed out waiting for Cloud SQL operation `{op_name}`"
    )))
}

impl Operator for CloudSqlOperator {
    fn schema(&self) -> KindSchema {
        KindSchema {
            replace_fields: vec![
                "project".to_string(),
                "region".to_string(),
                "engine".to_string(),
            ],
            sensitive_fields: Vec::new(),
        }
    }

    fn observe<'a>(
        &'a self,
        id: &'a str,
        spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<Observed, OperatorError>> {
        Box::pin(async move {
            let (project, instance) = Self::parse_id(id)?;
            let client = Self::client().await?;
            let info = match client
                .get()
                .set_project(project)
                .set_instance(instance)
                .send()
                .await
            {
                Ok(inst) => inst,
                Err(e) if e.http_status_code() == Some(404) => return Err(OperatorError::NotFound),
                Err(e) => {
                    return Err(OperatorError::Failed(format!(
                        "Cloud SQL observe failed: {e}"
                    )));
                }
            };

            let settings = info.settings.as_ref();
            let ha = settings.is_some_and(|s| s.availability_type == SqlAvailabilityType::Regional);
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

            let conn_name = if info.connection_name.is_empty() {
                format!("{project}:{}:{}", info.region, info.name)
            } else {
                info.connection_name
            };
            let proj = if info.project.is_empty() {
                project.to_string()
            } else {
                info.project
            };
            let engine = info
                .database_version
                .name()
                .unwrap_or("POSTGRES_17")
                .to_string();
            let state_name = info.state.name().unwrap_or("UNKNOWN").to_string();
            let ready = info.state == SqlInstanceState::Runnable;
            let db_name = spec_hint
                .get("database")
                .and_then(Value::as_str)
                .unwrap_or("everyd");

            let mut spec_map = Map::new();
            spec_map.insert("project".to_string(), json!(proj));
            spec_map.insert("region".to_string(), json!(info.region));
            spec_map.insert("engine".to_string(), json!(engine));
            spec_map.insert("highAvailability".to_string(), json!(ha));
            spec_map.insert("iamAuth".to_string(), json!(iam_auth));
            spec_map.insert("requireSsl".to_string(), json!(require_ssl));
            spec_map.insert("connectorOnly".to_string(), json!(connector_only));

            if let Some(s) = settings {
                if !s.tier.is_empty() {
                    spec_map.insert("tier".to_string(), json!(s.tier));
                }
                if let Some(ip) = s.ip_configuration.as_ref()
                    && !ip.private_network.is_empty()
                {
                    spec_map.insert("privateNetwork".to_string(), json!(ip.private_network));
                }
            }

            if spec_hint.get("database").is_some()
                && let Ok(db_client) = SqlDatabasesService::builder().build().await
                && let Ok(dbs) = db_client
                    .list()
                    .set_project(project)
                    .set_instance(instance)
                    .send()
                    .await
                && dbs.items.iter().any(|d| d.name == db_name)
            {
                spec_map.insert("database".to_string(), json!(db_name));
            }

            if let Some(desired_users) = spec_hint.get("iamUsers").and_then(Value::as_array)
                && let Ok(user_client) = SqlUsersService::builder().build().await
                && let Ok(users) = user_client
                    .list()
                    .set_project(project)
                    .set_instance(instance)
                    .send()
                    .await
            {
                let present: Vec<Value> = desired_users
                    .iter()
                    .filter(|entry| {
                        entry
                            .get("principal")
                            .and_then(Value::as_str)
                            .is_some_and(|p| {
                                let (_, name) = parse_iam_principal(p);
                                users.items.iter().any(|u| u.name == name)
                            })
                    })
                    .cloned()
                    .collect();
                spec_map.insert("iamUsers".to_string(), Value::Array(present));
            }

            let status = json!({
                "state": state_name,
                "connectionName": conn_name,
                "url": format!("cloudsql://{conn_name}/{db_name}?auth=gcp-iam"),
            });

            Ok(Observed {
                spec: Value::Object(spec_map),
                status,
                ready,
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

            let body = DatabaseInstance::new()
                .set_name(name)
                .set_region(region)
                .set_database_version(SqlDatabaseVersion::from(engine))
                .set_settings(Self::build_settings(Some(key), want));

            let client = Self::client().await?;
            let op = client
                .insert()
                .set_project(project)
                .set_body(body)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(format!("Cloud SQL create failed: {e}")))?;

            wait_for_operation(project, &op.name).await?;
            Self::ensure_database_and_iam_users(project, name, want, None).await?;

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
            let body = DatabaseInstance::new().set_settings(Self::build_settings(None, want));

            let client = Self::client().await?;
            let op = client
                .patch()
                .set_project(project)
                .set_instance(instance)
                .set_body(body)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(format!("Cloud SQL update failed: {e}")))?;

            wait_for_operation(project, &op.name).await?;
            Self::ensure_database_and_iam_users(project, instance, want, None).await?;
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
            let client = Self::client().await?;
            match client
                .delete()
                .set_project(project)
                .set_instance(instance)
                .send()
                .await
            {
                Ok(_) => Ok(()),
                Err(e) if e.http_status_code() == Some(404) => Ok(()),
                Err(e) => Err(OperatorError::Failed(format!(
                    "Cloud SQL delete failed: {e}"
                ))),
            }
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

            let client = Self::client().await?;
            let list = client
                .list()
                .set_project(project)
                .send()
                .await
                .map_err(|e| OperatorError::Failed(format!("Cloud SQL list failed: {e}")))?;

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
/// Note: `googleapis/google-cloud-rust` does not publish a Workload Identity Pools client crate yet, so this
/// operator uses `google-cloud-auth` tokens over HTTPS.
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
                status: json!({
                    "resourceName": id,
                    "state": raw.get("state").cloned().unwrap_or(Value::Null),
                }),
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
