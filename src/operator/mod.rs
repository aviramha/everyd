pub mod docker;
pub mod gcp;

use crate::gcp::GcpAuth;
use crate::model::KindSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::Command;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Error)]
pub enum OperatorError {
    #[error("external object not found")]
    NotFound,
    #[error("operator call failed: {0}")]
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observed {
    pub spec: Value,
    pub status: Value,
    pub ready: bool,
}

/// 5-call crash-safe operator contract from ARCHITECTURE.md.
pub trait Operator: Send + Sync {
    fn schema(&self) -> KindSchema;
    fn observe<'a>(
        &'a self,
        id: &'a str,
        spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<Observed, OperatorError>>;
    fn create<'a>(
        &'a self,
        key: &'a str,
        name: &'a str,
        want: &'a Value,
    ) -> BoxFuture<'a, Result<String, OperatorError>>;
    fn update<'a>(
        &'a self,
        id: &'a str,
        want: &'a Value,
    ) -> BoxFuture<'a, Result<(), OperatorError>>;
    fn delete<'a>(
        &'a self,
        id: &'a str,
        spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<(), OperatorError>>;
    fn find<'a>(
        &'a self,
        key: &'a str,
        name: &'a str,
        spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<String, OperatorError>>;
}

/// Runs an external operator binary as a local subprocess speaking newline-delimited JSON over stdio.
pub struct SubprocessOperator {
    binary: PathBuf,
    api_version: String,
    kind: String,
    schema: KindSchema,
}

impl SubprocessOperator {
    #[must_use]
    pub fn new(binary: PathBuf, api_version: String, kind: String, schema: KindSchema) -> Self {
        Self {
            binary,
            api_version,
            kind,
            schema,
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, OperatorError> {
        let mut child = Command::new(&self.binary)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .map_err(|e| {
                OperatorError::Failed(format!("failed to spawn {}: {e}", self.binary.display()))
            })?;

        let req = serde_json::json!({
            "apiVersion": self.api_version,
            "kind": self.kind,
            "method": method,
            "params": params,
        });
        let mut line =
            serde_json::to_string(&req).map_err(|e| OperatorError::Failed(e.to_string()))?;
        line.push('\n');

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|e| OperatorError::Failed(e.to_string()))?;
        }

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| OperatorError::Failed("subprocess missing stdout".to_string()))?;
        let mut reader = BufReader::new(stdout);
        let mut resp_line = String::new();
        reader
            .read_line(&mut resp_line)
            .await
            .map_err(|e| OperatorError::Failed(e.to_string()))?;

        let _ = child.wait().await;

        #[derive(Deserialize)]
        struct RpcResp {
            ok: bool,
            not_found: Option<bool>,
            result: Option<Value>,
            error: Option<String>,
        }
        let parsed: RpcResp = serde_json::from_str(&resp_line)
            .map_err(|e| OperatorError::Failed(format!("invalid operator JSON response: {e}")))?;

        if parsed.not_found == Some(true) {
            return Err(OperatorError::NotFound);
        }
        if !parsed.ok {
            return Err(OperatorError::Failed(
                parsed
                    .error
                    .unwrap_or_else(|| "unknown operator error".to_string()),
            ));
        }
        Ok(parsed.result.unwrap_or(Value::Null))
    }
}

impl Operator for SubprocessOperator {
    fn schema(&self) -> KindSchema {
        self.schema.clone()
    }

    fn observe<'a>(
        &'a self,
        id: &'a str,
        spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<Observed, OperatorError>> {
        Box::pin(async move {
            let val = self
                .call(
                    "observe",
                    serde_json::json!({ "id": id, "spec": spec_hint }),
                )
                .await?;
            serde_json::from_value(val).map_err(|e| OperatorError::Failed(e.to_string()))
        })
    }

    fn create<'a>(
        &'a self,
        key: &'a str,
        name: &'a str,
        want: &'a Value,
    ) -> BoxFuture<'a, Result<String, OperatorError>> {
        Box::pin(async move {
            let val = self
                .call(
                    "create",
                    serde_json::json!({ "key": key, "name": name, "want": want }),
                )
                .await?;
            val.get("id")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .ok_or_else(|| OperatorError::Failed("operator create missing `id`".to_string()))
        })
    }

    fn update<'a>(
        &'a self,
        id: &'a str,
        want: &'a Value,
    ) -> BoxFuture<'a, Result<(), OperatorError>> {
        Box::pin(async move {
            let _ = self
                .call("update", serde_json::json!({ "id": id, "want": want }))
                .await?;
            Ok(())
        })
    }

    fn delete<'a>(
        &'a self,
        id: &'a str,
        spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<(), OperatorError>> {
        Box::pin(async move {
            let _ = self
                .call("delete", serde_json::json!({ "id": id, "spec": spec_hint }))
                .await?;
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
            let val = self
                .call(
                    "find",
                    serde_json::json!({ "key": key, "name": name, "spec": spec_hint }),
                )
                .await?;
            val.get("id")
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .ok_or(OperatorError::NotFound)
        })
    }
}

pub struct OperatorRegistry {
    operators: HashMap<(String, String), Arc<dyn Operator>>,
}

impl OperatorRegistry {
    #[must_use]
    pub fn with_builtins(gcp_auth: GcpAuth) -> Self {
        let mut reg = Self {
            operators: HashMap::new(),
        };
        reg.register(
            "docker.everyd.dev/v1",
            "Container",
            Arc::new(docker::DockerContainerOperator),
        );
        reg.register(
            "gcp.everyd.dev/v1",
            "CloudSqlInstance",
            Arc::new(gcp::CloudSqlOperator::new(gcp_auth.clone())),
        );
        reg.register(
            "gcp.everyd.dev/v1",
            "WorkloadIdentityBinding",
            Arc::new(gcp::WorkloadIdentityOperator::new(gcp_auth)),
        );
        reg
    }

    pub fn register(&mut self, api_version: &str, kind: &str, op: Arc<dyn Operator>) {
        self.operators
            .insert((api_version.to_string(), kind.to_string()), op);
    }

    #[must_use]
    pub fn get(&self, api_version: &str, kind: &str) -> Option<Arc<dyn Operator>> {
        if let Some(op) = self
            .operators
            .get(&(api_version.to_string(), kind.to_string()))
        {
            return Some(Arc::clone(op));
        }
        // Fallback: discover external subprocess operator `everyd-operator-<group>` on PATH.
        let group = api_version.split('.').next().unwrap_or(api_version);
        let candidate = PathBuf::from(format!("everyd-operator-{group}"));
        if std::env::var_os("PATH").is_some_and(|paths| {
            std::env::split_paths(&paths).any(|dir| dir.join(&candidate).is_file())
        }) {
            return Some(Arc::new(SubprocessOperator::new(
                candidate,
                api_version.to_string(),
                kind.to_string(),
                KindSchema::default(),
            )));
        }
        None
    }
}
