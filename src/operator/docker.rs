use super::{BoxFuture, Observed, Operator, OperatorError};
use crate::model::KindSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use tokio::process::Command;

const KEY_LABEL: &str = "everyd.key";

/// Built-in Milestone 1 operator for `docker.everyd.dev/v1` `Container`.
pub struct DockerContainerOperator;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectEntry {
    id: String,
    state: InspectState,
    config: InspectConfig,
    host_config: InspectHostConfig,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectState {
    running: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectConfig {
    image: String,
    #[serde(default)]
    env: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct InspectHostConfig {
    #[serde(default)]
    port_bindings: HashMap<String, Option<Vec<PortBinding>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PortBinding {
    host_port: String,
}

impl Operator for DockerContainerOperator {
    fn schema(&self) -> KindSchema {
        KindSchema {
            replace_fields: vec!["image".to_string(), "ports".to_string(), "env".to_string()],
            sensitive_fields: Vec::new(),
        }
    }

    fn observe<'a>(
        &'a self,
        id: &'a str,
        _spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<Observed, OperatorError>> {
        Box::pin(async move {
            let output = Command::new("docker")
                .args(["inspect", id])
                .output()
                .await
                .map_err(|e| OperatorError::Failed(format!("failed to run docker inspect: {e}")))?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.contains("No such") {
                    return Err(OperatorError::NotFound);
                }
                return Err(OperatorError::Failed(stderr.trim().to_string()));
            }

            let entries: Vec<InspectEntry> =
                serde_json::from_slice(&output.stdout).map_err(|e| {
                    OperatorError::Failed(format!("failed to parse docker inspect: {e}"))
                })?;
            let entry = entries.into_iter().next().ok_or(OperatorError::NotFound)?;

            let mut ports = Map::new();
            for (container_port, bindings) in entry.host_config.port_bindings {
                let cport_num = container_port
                    .split('/')
                    .next()
                    .and_then(|s| s.parse::<u64>().ok());
                if let (Some(cport), Some(list)) = (cport_num, bindings) {
                    for b in list {
                        if !b.host_port.is_empty() {
                            ports.insert(b.host_port, json!(cport));
                        }
                    }
                }
            }

            let mut env_map = Map::new();
            for kv in entry.config.env {
                if let Some((k, v)) = kv.split_once('=') {
                    env_map.insert(k.to_string(), Value::String(v.to_string()));
                }
            }

            let spec = json!({
                "image": entry.config.image,
                "ports": ports,
                "env": env_map,
            });
            let status = json!({
                "id": entry.id,
                "running": entry.state.running,
            });

            Ok(Observed {
                spec,
                status,
                ready: entry.state.running,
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
            let image = want.get("image").and_then(|v| v.as_str()).ok_or_else(|| {
                OperatorError::Failed("Container spec missing `image`".to_string())
            })?;

            let mut args = vec![
                "run".to_string(),
                "-d".to_string(),
                "--name".to_string(),
                name.to_string(),
                "--label".to_string(),
                format!("{KEY_LABEL}={key}"),
            ];

            if let Some(ports) = want.get("ports").and_then(|v| v.as_object()) {
                for (host_port, container_port) in ports {
                    args.push("-p".to_string());
                    args.push(format!("{host_port}:{container_port}"));
                }
            }

            if let Some(env) = want.get("env").and_then(|v| v.as_object()) {
                for (k, v) in env {
                    let val_str = v
                        .as_str()
                        .map_or_else(|| v.to_string(), ToString::to_string);
                    args.push("-e".to_string());
                    args.push(format!("{k}={val_str}"));
                }
            }

            args.push(image.to_string());

            let output = Command::new("docker")
                .args(&args)
                .output()
                .await
                .map_err(|e| OperatorError::Failed(format!("failed to run docker run: {e}")))?;

            if !output.status.success() {
                return Err(OperatorError::Failed(
                    String::from_utf8_lossy(&output.stderr).trim().to_string(),
                ));
            }

            Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
        })
    }

    fn update<'a>(
        &'a self,
        id: &'a str,
        _want: &'a Value,
    ) -> BoxFuture<'a, Result<(), OperatorError>> {
        Box::pin(async move {
            let output = Command::new("docker")
                .args(["start", id])
                .output()
                .await
                .map_err(|e| OperatorError::Failed(format!("failed to start container: {e}")))?;
            if !output.status.success() {
                return Err(OperatorError::Failed(
                    String::from_utf8_lossy(&output.stderr).trim().to_string(),
                ));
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
            let output = Command::new("docker")
                .args(["rm", "-f", id])
                .output()
                .await
                .map_err(|e| OperatorError::Failed(format!("failed to run docker rm: {e}")))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.contains("No such") {
                    return Ok(());
                }
                return Err(OperatorError::Failed(stderr.trim().to_string()));
            }
            Ok(())
        })
    }

    fn find<'a>(
        &'a self,
        key: &'a str,
        _name: &'a str,
        _spec_hint: &'a Value,
    ) -> BoxFuture<'a, Result<String, OperatorError>> {
        Box::pin(async move {
            let output = Command::new("docker")
                .args(["ps", "-aq", "--filter", &format!("label={KEY_LABEL}={key}")])
                .output()
                .await
                .map_err(|e| OperatorError::Failed(format!("failed to run docker ps: {e}")))?;

            if !output.status.success() {
                return Err(OperatorError::Failed(
                    String::from_utf8_lossy(&output.stderr).trim().to_string(),
                ));
            }

            let ids: Vec<&str> = std::str::from_utf8(&output.stdout)
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();

            match ids.as_slice() {
                [] => Err(OperatorError::NotFound),
                [single] => Ok((*single).to_string()),
                many => Err(OperatorError::Failed(format!(
                    "expected at most 1 container with label {KEY_LABEL}={key}, found {}",
                    many.len()
                ))),
            }
        })
    }
}
