use crate::model::ResourceManifest;
use anyhow::{Context, Result, bail};
use aws_lc_rs::{
    encoding::{AsDer, Pkcs8V1Der, PublicKeyX509Der},
    rsa::{KeySize, PrivateDecryptingKey},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use google_cloud_auth::credentials::Builder as CredentialsBuilder;
use google_cloud_kms_v1::client::KeyManagementService;
use google_cloud_sql_v1::{
    client::SqlConnectService,
    model::{SqlIpAddressType, connect_settings::CaMode},
};
use reqwest::Client;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as RustlsError, OtherError,
    SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature},
    pki_types::{
        CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, TrustAnchor, UnixTime,
        pem::PemObject as _,
    },
};
use serde::Deserialize;
use std::net::IpAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tracing::debug;
use url::Url;
use webpki::{EndEntityCert, KeyUsage, anchor_from_trusted_cert};

const METADATA_EMAIL_URL: &str =
    "http://metadata.google.internal/computeMetadata/v1/instance/service-accounts/default/email";
const CLOUDSQL_PROXY_PORT: u16 = 3307;
const COMMON_NAME_OID: &[u8] = &[0x55, 0x04, 0x03];

/// RAII handle for a local loopback mTLS tunnel forwarding to a Cloud SQL instance on port `3307`.
#[derive(Debug)]
pub struct CloudSqlTunnel {
    task: JoinHandle<()>,
}

impl Drop for CloudSqlTunnel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedDatabase {
    pub postgres_url: String,
    pub display_name: String,
    pub tunnel: Option<Arc<CloudSqlTunnel>>,
}

#[derive(Deserialize)]
struct TokenInfo {
    email: Option<String>,
}

#[derive(Debug)]
struct CloudSqlServerVerifier {
    anchors: Vec<TrustAnchor<'static>>,
    expected_dns_name: Option<ServerName<'static>>,
    expected_cn: String,
    supported_algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for CloudSqlServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        let cert = EndEntityCert::try_from(end_entity).map_err(|e| {
            RustlsError::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(e))))
        })?;
        cert.verify_for_usage(
            self.supported_algs.all,
            &self.anchors,
            intermediates,
            now,
            KeyUsage::server_auth(),
            None,
            None,
        )
        .map_err(|e| {
            RustlsError::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(e))))
        })?;

        let dns_ok = self
            .expected_dns_name
            .as_ref()
            .is_some_and(|dns| cert.verify_is_valid_for_subject_name(dns).is_ok());
        let cn_ok = subject_contains_cn(cert.subject(), &self.expected_cn);

        if dns_ok || cn_ok {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::InvalidCertificate(
                CertificateError::NotValidForName,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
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
    /// a PostgreSQL connection URL authenticated with a short-lived IAM `OAuth2` token.
    ///
    /// By default, opens a native Cloud SQL Connector `mTLS` loopback tunnel on port `3307` using
    /// an ephemeral `PKCS#8` RSA-2048 keypair and `generate_ephemeral_cert`. When
    /// `EVERYD_CLOUDSQL_PROXY_HOST` is set, delegates `mTLS` termination to that external proxy.
    pub async fn resolve_cloudsql_url(&self, raw: &str) -> Result<ResolvedDatabase> {
        let parsed = Url::parse(raw).with_context(|| format!("invalid database URL `{raw}`"))?;
        if parsed.scheme() != "cloudsql" {
            return Ok(ResolvedDatabase {
                postgres_url: raw.to_string(),
                display_name: redact_url(raw),
                tunnel: None,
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

        let (host, port, tunnel) = if let Ok(proxy_host) =
            std::env::var("EVERYD_CLOUDSQL_PROXY_HOST")
        {
            let port = std::env::var("EVERYD_CLOUDSQL_PORT")
                .unwrap_or_else(|_| "5432".to_string())
                .parse::<u16>()
                .context("EVERYD_CLOUDSQL_PORT must be a valid TCP port")?;
            (proxy_host, port, None)
        } else {
            let (local_port, tunnel) = open_cloudsql_mtls_tunnel(project, instance, &token).await?;
            ("127.0.0.1".to_string(), local_port, Some(tunnel))
        };

        let mut pg_url = Url::parse(&format!("postgres://{host}:{port}/{db_name}"))?;
        pg_url
            .set_username(&iam_user)
            .map_err(|()| anyhow::anyhow!("failed to set Cloud SQL IAM username"))?;
        pg_url
            .set_password(Some(&token))
            .map_err(|()| anyhow::anyhow!("failed to set Cloud SQL IAM token"))?;
        pg_url.query_pairs_mut().append_pair("sslmode", "disable");

        Ok(ResolvedDatabase {
            postgres_url: pg_url.to_string(),
            display_name: format!("cloudsql://{instance_conn_name}/{db_name} ({iam_user})"),
            tunnel,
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

async fn open_cloudsql_mtls_tunnel(
    project: &str,
    instance: &str,
    access_token: &str,
) -> Result<(u16, Arc<CloudSqlTunnel>)> {
    let connect_client = SqlConnectService::builder()
        .build()
        .await
        .context("failed to initialize Google Cloud SQL Connect client")?;

    let settings = connect_client
        .get_connect_settings()
        .set_project(project)
        .set_instance(instance)
        .send()
        .await
        .with_context(|| {
            format!("failed to fetch connect settings for Cloud SQL instance {project}/{instance}")
        })?;

    let prefer_private =
        std::env::var("EVERYD_CLOUDSQL_IP_TYPE").is_ok_and(|v| v.eq_ignore_ascii_case("private"));
    let ip_str = select_instance_ip(&settings.ip_addresses, prefer_private).ok_or_else(|| {
        anyhow::anyhow!("Cloud SQL instance {project}/{instance} has no IP addresses")
    })?;
    let remote_ip: IpAddr = ip_str
        .parse()
        .with_context(|| format!("invalid Cloud SQL IP address `{ip_str}`"))?;

    let ca_pem = settings
        .server_ca_cert
        .as_ref()
        .map(|c| c.cert.as_str())
        .filter(|s| !s.is_empty())
        .context("Cloud SQL connect settings missing server_ca_cert")?;

    let anchors = CertificateDer::pem_slice_iter(ca_pem.as_bytes())
        .map(|res| {
            let cert = res.context("failed to parse Cloud SQL server CA PEM certificate")?;
            let anchor = anchor_from_trusted_cert(&cert)
                .context("failed to convert Cloud SQL server CA into trust anchor")?
                .to_owned();
            Ok(anchor)
        })
        .collect::<Result<Vec<_>>>()?;
    if anchors.is_empty() {
        bail!("Cloud SQL server_ca_cert contained no valid certificates");
    }

    let priv_key = PrivateDecryptingKey::generate(KeySize::Rsa2048)
        .map_err(|_| anyhow::anyhow!("failed to generate ephemeral RSA-2048 keypair"))?;
    let pub_der = AsDer::<PublicKeyX509Der>::as_der(&priv_key.public_key())
        .map_err(|_| anyhow::anyhow!("failed to encode ephemeral RSA public key"))?;
    let priv_der = AsDer::<Pkcs8V1Der>::as_der(&priv_key)
        .map_err(|_| anyhow::anyhow!("failed to encode ephemeral RSA private key"))?;
    let pub_pem = format_pem("PUBLIC KEY", pub_der.as_ref());
    let client_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(priv_der.as_ref().to_vec()));

    let cert_resp = connect_client
        .generate_ephemeral_cert()
        .set_project(project)
        .set_instance(instance)
        .set_public_key(pub_pem)
        .set_access_token(access_token)
        .send()
        .await
        .with_context(|| {
            format!("failed to generate ephemeral cert for Cloud SQL instance {project}/{instance}")
        })?;

    let client_cert_pem = cert_resp
        .ephemeral_cert
        .as_ref()
        .map(|c| c.cert.as_str())
        .filter(|s| !s.is_empty())
        .context("Cloud SQL generate_ephemeral_cert returned empty certificate")?;
    let client_certs = CertificateDer::pem_slice_iter(client_cert_pem.as_bytes())
        .map(|res| res.context("failed to parse Cloud SQL ephemeral client PEM certificate"))
        .collect::<Result<Vec<_>>>()?;
    if client_certs.is_empty() {
        bail!("Cloud SQL ephemeral certificate contained no valid certificates");
    }

    let expected_dns_name =
        if settings.server_ca_mode == CaMode::GoogleManagedCasCa && !settings.dns_name.is_empty() {
            ServerName::try_from(settings.dns_name.clone()).ok()
        } else {
            None
        };
    let sni_name = if settings.dns_name.is_empty() {
        ServerName::try_from("cloudsql.internal".to_string()).expect("valid static DNS name")
    } else {
        ServerName::try_from(settings.dns_name.clone()).unwrap_or_else(|_| {
            ServerName::try_from("cloudsql.internal".to_string()).expect("valid static DNS name")
        })
    };

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = CloudSqlServerVerifier {
        anchors,
        expected_dns_name,
        expected_cn: format!("{project}:{instance}"),
        supported_algs: provider.signature_verification_algorithms,
    };

    let tls_config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("failed to configure rustls protocol versions")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_auth_cert(client_certs, client_key)
        .context("failed to configure Cloud SQL mTLS client certificate")?;
    let connector = TlsConnector::from(Arc::new(tls_config));

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("failed to bind local loopback socket for Cloud SQL mTLS tunnel")?;
    let local_port = listener.local_addr()?.port();

    let task = tokio::spawn(async move {
        loop {
            let Ok((mut local, _)) = listener.accept().await else {
                break;
            };
            let connector = connector.clone();
            let sni_name = sni_name.clone();
            tokio::spawn(async move {
                let remote = match TcpStream::connect((remote_ip, CLOUDSQL_PROXY_PORT)).await {
                    Ok(s) => s,
                    Err(e) => {
                        debug!(error = %e, %remote_ip, "Cloud SQL mTLS tunnel TCP connect failed");
                        return;
                    }
                };
                let mut tls_stream = match connector.connect(sni_name, remote).await {
                    Ok(s) => s,
                    Err(e) => {
                        debug!(error = %e, %remote_ip, "Cloud SQL mTLS tunnel TLS handshake failed");
                        return;
                    }
                };
                let _ = tokio::io::copy_bidirectional(&mut local, &mut tls_stream).await;
            });
        }
    });

    Ok((local_port, Arc::new(CloudSqlTunnel { task })))
}

fn select_instance_ip(
    ips: &[google_cloud_sql_v1::model::IpMapping],
    prefer_private: bool,
) -> Option<&str> {
    let first_choice = if prefer_private {
        SqlIpAddressType::Private
    } else {
        SqlIpAddressType::Primary
    };
    let second_choice = if prefer_private {
        SqlIpAddressType::Primary
    } else {
        SqlIpAddressType::Private
    };

    ips.iter()
        .find(|ip| ip.r#type == first_choice)
        .or_else(|| ips.iter().find(|ip| ip.r#type == second_choice))
        .or_else(|| ips.first())
        .map(|ip| ip.ip_address.as_str())
}

fn format_pem(label: &str, der: &[u8]) -> String {
    let b64 = B64.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

/// Checks whether a raw `ASN.1` DER-encoded X.509 subject `RDNSequence` contains a `CN` (`2.5.4.3`)
/// attribute whose value equals `expected_cn`.
fn subject_contains_cn(mut input: &[u8], expected_cn: &str) -> bool {
    while !input.is_empty() {
        let Some((rdn_tag, mut rdn_val, rest)) = read_der_tlv(input) else {
            return false;
        };
        input = rest;
        if rdn_tag != 0x31 {
            continue;
        }
        while !rdn_val.is_empty() {
            let Some((attr_tag, attr_val, rdn_rest)) = read_der_tlv(rdn_val) else {
                return false;
            };
            rdn_val = rdn_rest;
            if attr_tag != 0x30 {
                continue;
            }
            let Some((oid_tag, oid_val, after_oid)) = read_der_tlv(attr_val) else {
                continue;
            };
            if oid_tag != 0x06 || oid_val != COMMON_NAME_OID {
                continue;
            }
            let Some((_str_tag, str_val, _)) = read_der_tlv(after_oid) else {
                continue;
            };
            if str_val == expected_cn.as_bytes() {
                return true;
            }
        }
    }
    false
}

fn read_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&len_byte, rest) = rest.split_first()?;
    let (len, rest) = if len_byte & 0x80 == 0 {
        (usize::from(len_byte), rest)
    } else {
        let num_bytes = usize::from(len_byte & 0x7f);
        if num_bytes == 0 || num_bytes > std::mem::size_of::<usize>() || rest.len() < num_bytes {
            return None;
        }
        let (len_bytes, tail) = rest.split_at(num_bytes);
        let mut val = 0usize;
        for &b in len_bytes {
            val = (val << 8) | usize::from(b);
        }
        (val, tail)
    };
    if rest.len() < len {
        return None;
    }
    let (content, trailing) = rest.split_at(len);
    Some((tag, content, trailing))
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

#[must_use]
pub fn normalize_cloudsql_iam_user(email: &str) -> String {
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
