use crate::model::ResourceManifest;
use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use url::Url;

const METADATA_TOKEN_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/token";
const METADATA_EMAIL_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/email";

#[derive(Debug, Clone)]
pub struct ResolvedDatabase {
    pub postgres_url: String,
    pub display_name: String,
}

#[derive(Clone)]
pub struct GcpAuth {
    client: Client,
}

impl Default for GcpAuth {
    fn default() -> Self {
        Self::new()
    }
}

impl GcpAuth {
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: Client::new(),
        }
    }

    #[must_use]
    pub fn http(&self) -> &Client {
        &self.client
    }

    /// Obtains a short-lived Google OAuth2 access token from:
    /// 1. `GOOGLE_OAUTH_ACCESS_TOKEN` (CI/WIF exported token),
    /// 2. `gcloud auth application-default print-access-token` / `gcloud auth print-access-token` (laptop ADC or `google-github-actions/auth`),
    /// 3. GCP GCE/GKE metadata server.
    pub async fn access_token(&self) -> Result<String> {
        if let Ok(tok) = std::env::var("GOOGLE_OAUTH_ACCESS_TOKEN")
            && !tok.trim().is_empty()
        {
            return Ok(tok.trim().to_string());
        }

        for args in [
            &["auth", "application-default", "print-access-token"][..],
            &["auth", "print-access-token"][..],
        ] {
            if let Ok(output) = Command::new("gcloud").args(args).output().await
                && output.status.success()
            {
                let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !token.is_empty() {
                    return Ok(token);
                }
            }
        }

        let resp = self
            .client
            .get(METADATA_TOKEN_URL)
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            .context("failed to obtain GCP OAuth2 token via ADC, gcloud, or metadata server")?;

        if !resp.status().is_success() {
            bail!(
                "GCP metadata server returned {} while fetching access token",
                resp.status()
            );
        }

        #[derive(Deserialize)]
        struct TokenResp {
            access_token: String,
        }
        let body: TokenResp = resp.json().await?;
        Ok(body.access_token)
    }

    /// Resolves the IAM database username (email without `.gserviceaccount.com` suffix for Cloud SQL IAM auth).
    pub async fn iam_db_username(&self, access_token: &str) -> Result<String> {
        if let Ok(email) = std::env::var("EVERYD_GCP_IAM_USER")
            && !email.trim().is_empty()
        {
            return Ok(normalize_cloudsql_iam_user(email.trim()));
        }

        let tokeninfo_url = format!(
            "https://oauth2.googleapis.com/tokeninfo?access_token={}",
            url::form_urlencoded::byte_serialize(access_token.as_bytes()).collect::<String>()
        );
        if let Ok(resp) = self.client.get(&tokeninfo_url).send().await
            && resp.status().is_success()
        {
            #[derive(Deserialize)]
            struct TokenInfo {
                email: Option<String>,
            }
            if let Ok(info) = resp.json::<TokenInfo>().await
                && let Some(email) = info.email
            {
                return Ok(normalize_cloudsql_iam_user(&email));
            }
        }

        if let Ok(resp) = self
            .client
            .get(METADATA_EMAIL_URL)
            .header("Metadata-Flavor", "Google")
            .send()
            .await
            && resp.status().is_success()
        {
            let email = resp.text().await?.trim().to_string();
            if !email.is_empty() {
                return Ok(normalize_cloudsql_iam_user(&email));
            }
        }

        bail!(
            "unable to determine GCP IAM principal email for Cloud SQL IAM auth; set EVERYD_GCP_IAM_USER"
        )
    }

    /// Resolves a canonical `cloudsql://<project>:<region>:<instance>/<db>?auth=gcp-iam` URL into
    /// a TLS PostgreSQL connection URL authenticated with a short-lived IAM OAuth2 token.
    pub async fn resolve_cloudsql_url(&self, raw: &str) -> Result<ResolvedDatabase> {
        let parsed = Url::parse(raw).with_context(|| format!("invalid database URL `{raw}`"))?;
        if parsed.scheme() != "cloudsql" {
            return Ok(ResolvedDatabase {
                postgres_url: raw.to_string(),
                display_name: redact_url(raw),
            });
        }

        let instance_conn_name = parsed
            .host_str()
            .context("cloudsql:// URL missing project:region:instance")?;
        let db_name = parsed.path().trim_start_matches('/');
        let db_name = if db_name.is_empty() {
            "everyd"
        } else {
            db_name
        };

        let parts: Vec<&str> = instance_conn_name.split(':').collect();
        if parts.len() != 3 {
            bail!(
                "cloudsql:// host must be `<project>:<region>:<instance>`, got `{instance_conn_name}`"
            );
        }
        let (project, _region, instance) = (parts[0], parts[1], parts[2]);

        let token = self.access_token().await?;
        let iam_user = self.iam_db_username(&token).await?;

        let host = if let Ok(proxy_host) = std::env::var("EVERYD_CLOUDSQL_PROXY_HOST") {
            proxy_host
        } else {
            self.fetch_cloudsql_ip(project, instance, &token).await?
        };
        let port = std::env::var("EVERYD_CLOUDSQL_PORT").unwrap_or_else(|_| "5432".to_string());

        let mut pg_url = Url::parse(&format!("postgres://{host}:{port}/{db_name}"))?;
        pg_url
            .set_username(&iam_user)
            .map_err(|()| anyhow::anyhow!("failed to set Cloud SQL IAM username"))?;
        pg_url
            .set_password(Some(&token))
            .map_err(|()| anyhow::anyhow!("failed to set Cloud SQL IAM token"))?;
        pg_url.query_pairs_mut().append_pair("sslmode", "require");

        Ok(ResolvedDatabase {
            postgres_url: pg_url.to_string(),
            display_name: format!("cloudsql://{instance_conn_name}/{db_name} ({iam_user})"),
        })
    }

    async fn fetch_cloudsql_ip(
        &self,
        project: &str,
        instance: &str,
        token: &str,
    ) -> Result<String> {
        let endpoint =
            format!("https://sqladmin.googleapis.com/v1/projects/{project}/instances/{instance}");
        let resp = self
            .client
            .get(&endpoint)
            .bearer_auth(token)
            .send()
            .await
            .with_context(|| {
                format!("failed to query Cloud SQL Admin API for {project}/{instance}")
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("Cloud SQL Admin API returned {status} for {project}/{instance}: {text}");
        }

        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct IpAddr {
            ip_address: String,
            #[serde(rename = "type")]
            ip_type: Option<String>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct InstanceResp {
            #[serde(default)]
            ip_addresses: Vec<IpAddr>,
        }

        let info: InstanceResp = resp.json().await?;
        info.ip_addresses
            .iter()
            .find(|ip| ip.ip_type.as_deref() == Some("PRIVATE"))
            .or_else(|| info.ip_addresses.first())
            .map(|ip| ip.ip_address.clone())
            .ok_or_else(|| {
                anyhow::anyhow!("Cloud SQL instance {project}/{instance} has no IP addresses")
            })
    }

    /// Encrypts a Data Encryption Key (DEK) with Google Cloud KMS.
    pub async fn kms_encrypt(&self, kms_key: &str, plaintext: &[u8]) -> Result<String> {
        let token = self.access_token().await?;
        let url = format!("https://cloudkms.googleapis.com/v1/{kms_key}:encrypt");
        #[derive(Serialize)]
        struct Req {
            plaintext: String,
        }
        #[derive(Deserialize)]
        struct Resp {
            ciphertext: String,
        }
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&Req {
                plaintext: B64.encode(plaintext),
            })
            .send()
            .await
            .context("Cloud KMS encrypt request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Cloud KMS encrypt failed ({status}): {body}");
        }
        let out: Resp = resp.json().await?;
        Ok(out.ciphertext)
    }

    /// Decrypts a Data Encryption Key (DEK) with Google Cloud KMS.
    pub async fn kms_decrypt(&self, kms_key: &str, ciphertext_b64: &str) -> Result<Vec<u8>> {
        let token = self.access_token().await?;
        let url = format!("https://cloudkms.googleapis.com/v1/{kms_key}:decrypt");
        #[derive(Serialize)]
        struct Req<'a> {
            ciphertext: &'a str,
        }
        #[derive(Deserialize)]
        struct Resp {
            plaintext: String,
        }
        let resp = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&Req {
                ciphertext: ciphertext_b64,
            })
            .send()
            .await
            .context("Cloud KMS decrypt request failed")?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            bail!("Cloud KMS decrypt failed ({status}): {body}");
        }
        let out: Resp = resp.json().await?;
        B64.decode(out.plaintext)
            .context("invalid base64 plaintext returned by Cloud KMS")
    }
}

/// Derives the canonical database URL from a `metadata.stateStore: true` manifest.
pub fn derive_state_store_url(manifest: &ResourceManifest) -> Result<String> {
    if manifest.api_version == "gcp.everyd.dev/v1" && manifest.kind == "CloudSqlInstance" {
        let project = manifest
            .spec
            .get("project")
            .and_then(|v| v.as_str())
            .context("CloudSqlInstance stateStore missing spec.project")?;
        let region = manifest
            .spec
            .get("region")
            .and_then(|v| v.as_str())
            .context("CloudSqlInstance stateStore missing spec.region")?;
        let name = &manifest.metadata.name;
        let db = manifest
            .spec
            .get("database")
            .and_then(|v| v.as_str())
            .unwrap_or("everyd");
        return Ok(format!(
            "cloudsql://{project}:{region}:{name}/{db}?auth=gcp-iam"
        ));
    }

    if let Some(url) = manifest.spec.get("url").and_then(|v| v.as_str()) {
        return Ok(url.to_string());
    }

    bail!(
        "cannot derive canonical stateStore URL for {}/{}; pass --database-url or set EVERYD_DATABASE_URL",
        manifest.api_version,
        manifest.kind
    )
}

fn normalize_cloudsql_iam_user(email: &str) -> String {
    email
        .strip_suffix(".gserviceaccount.com")
        .map_or_else(|| email.to_string(), ToString::to_string)
}

fn redact_url(raw: &str) -> String {
    Url::parse(raw).map_or_else(
        |_| "<database>".to_string(),
        |mut u| {
            let _ = u.set_password(Some("***"));
            u.to_string()
        },
    )
}
