use crate::model::ResourceManifest;
use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use google_cloud_auth::credentials::Builder as CredentialsBuilder;
use google_cloud_kms_v1::client::KeyManagementService;
use google_cloud_sql_v1::{client::SqlInstancesService, model::SqlIpAddressType};
use reqwest::Client;
use serde::Deserialize;
use url::Url;

const METADATA_EMAIL_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/email";

#[derive(Debug, Clone)]
pub struct ResolvedDatabase {
    pub postgres_url: String,
    pub display_name: String,
}

#[derive(Deserialize)]
struct TokenInfo {
    email: Option<String>,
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

    /// Obtains a short-lived Google `OAuth2` access token via the official `google-cloud-auth` ADC
    /// chain (Workload Identity Federation, service account, gcloud ADC, or GCE/GKE metadata server).
    pub async fn access_token(&self) -> Result<String> {
        if let Ok(tok) = std::env::var("GOOGLE_OAUTH_ACCESS_TOKEN")
            && !tok.trim().is_empty()
        {
            return Ok(tok.trim().to_string());
        }

        let creds = CredentialsBuilder::default()
            .build_access_token_credentials()
            .context("failed to build Google Application Default Credentials")?;
        let tok = creds
            .access_token()
            .await
            .context("failed to fetch Google OAuth2 access token")?;
        Ok(tok.token)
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
            && let Ok(info) = resp.json::<TokenInfo>().await
            && let Some(email) = info.email
        {
            return Ok(normalize_cloudsql_iam_user(&email));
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
    /// a TLS PostgreSQL connection URL authenticated with a short-lived IAM `OAuth2` token.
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
            Self::fetch_cloudsql_ip(project, instance).await?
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

    async fn fetch_cloudsql_ip(project: &str, instance: &str) -> Result<String> {
        let client = SqlInstancesService::builder()
            .build()
            .await
            .context("failed to initialize Google Cloud SQL client")?;
        let info = client
            .get()
            .set_project(project)
            .set_instance(instance)
            .send()
            .await
            .with_context(|| format!("failed to fetch Cloud SQL instance {project}/{instance}"))?;

        info.ip_addresses
            .iter()
            .find(|ip| ip.r#type == SqlIpAddressType::Private)
            .or_else(|| info.ip_addresses.first())
            .map(|ip| ip.ip_address.clone())
            .ok_or_else(|| {
                anyhow::anyhow!("Cloud SQL instance {project}/{instance} has no IP addresses")
            })
    }

    /// Encrypts a Data Encryption Key (DEK) with Google Cloud KMS via `google-cloud-kms-v1`.
    pub async fn kms_encrypt(&self, kms_key: &str, plaintext: &[u8]) -> Result<String> {
        let client = KeyManagementService::builder()
            .build()
            .await
            .context("failed to initialize Google Cloud KMS client")?;
        let resp = client
            .encrypt()
            .set_name(kms_key)
            .set_plaintext(plaintext.to_vec())
            .send()
            .await
            .context("Cloud KMS encrypt failed")?;
        Ok(B64.encode(&resp.ciphertext))
    }

    /// Decrypts a Data Encryption Key (DEK) with Google Cloud KMS via `google-cloud-kms-v1`.
    pub async fn kms_decrypt(&self, kms_key: &str, ciphertext_b64: &str) -> Result<Vec<u8>> {
        let ciphertext = B64
            .decode(ciphertext_b64)
            .context("invalid base64 ciphertext for Cloud KMS decrypt")?;
        let client = KeyManagementService::builder()
            .build()
            .await
            .context("failed to initialize Google Cloud KMS client")?;
        let resp = client
            .decrypt()
            .set_name(kms_key)
            .set_ciphertext(ciphertext)
            .send()
            .await
            .context("Cloud KMS decrypt failed")?;
        Ok(resp.plaintext.to_vec())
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
