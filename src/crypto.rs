use crate::gcp::GcpAuth;
use aes_gcm::{
    Aes256Gcm,
    aead::{Aead as _, KeyInit as _, Payload},
};
use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroize;

const ENVELOPE_PREFIX: &str = "enc:v1:";
const AAD_KMS: &[u8] = b"everyd:enc:v1:kms:aes-256-gcm";
const AAD_LOCAL: &[u8] = b"everyd:enc:v1:local:aes-256-gcm";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Envelope {
    wrapped_dek: String,
    nonce: String,
    ciphertext: String,
    kms: bool,
}

/// Post-quantum-safe symmetric envelope encryptor (AES-256-GCM with domain-separated AAD) for
/// `sensitive: true` schema fields, wrapping per-field 256-bit DEKs via Google Cloud KMS or a
/// local 32-byte `EVERYD_ENCRYPTION_KEY`.
#[derive(Clone)]
pub enum Encryptor {
    CloudKms { kms_key: String, gcp: GcpAuth },
    LocalKey { master_key: [u8; 32] },
    Disabled,
}

impl Encryptor {
    pub fn from_config(
        kms_key: Option<String>,
        local_key_b64: Option<String>,
        gcp: GcpAuth,
    ) -> Result<Self> {
        if let Some(key_b64) = local_key_b64 {
            let mut raw = B64
                .decode(key_b64.trim())
                .context("EVERYD_ENCRYPTION_KEY must be valid base64")?;
            let master_key: [u8; 32] = raw
                .as_slice()
                .try_into()
                .map_err(|_| anyhow::anyhow!("EVERYD_ENCRYPTION_KEY must decode to 32 bytes"))?;
            raw.zeroize();
            return Ok(Self::LocalKey { master_key });
        }
        if let Some(kms_key) = kms_key {
            return Ok(Self::CloudKms { kms_key, gcp });
        }
        Ok(Self::Disabled)
    }

    /// Preserves already-encrypted sensitive fields from `existing` (or drops them if absent)
    /// so read-only `--propose` runs never touch or overwrite secrets.
    #[must_use]
    pub fn strip_or_preserve_sensitive(
        observed: &Value,
        existing: &Value,
        sensitive_fields: &[String],
    ) -> Value {
        if sensitive_fields.is_empty() {
            return observed.clone();
        }
        let mut out = observed.clone();
        for field in sensitive_fields {
            if let Some(slot) = get_mut_path(&mut out, field) {
                if let Some(prev) = get_path(existing, field)
                    && prev
                        .as_str()
                        .is_some_and(|s| s.starts_with(ENVELOPE_PREFIX))
                {
                    *slot = prev.clone();
                } else {
                    *slot = Value::Null;
                }
            }
        }
        out
    }

    /// Encrypts any fields listed in `sensitive_fields` inside `doc` before storing in PostgreSQL.
    pub async fn encrypt_sensitive(
        &self,
        doc: &Value,
        sensitive_fields: &[String],
    ) -> Result<Value> {
        if sensitive_fields.is_empty() {
            return Ok(doc.clone());
        }
        let mut out = doc.clone();
        for field in sensitive_fields {
            if let Some(slot) = get_mut_path(&mut out, field)
                && !matches!(slot, Value::Null)
                && !slot
                    .as_str()
                    .is_some_and(|s| s.starts_with(ENVELOPE_PREFIX))
            {
                let plaintext = serde_json::to_vec(slot)?;
                let wrapped = self.encrypt_bytes(&plaintext).await?;
                *slot = Value::String(wrapped);
            }
        }
        Ok(out)
    }

    /// Decrypts any envelope-encrypted fields listed in `sensitive_fields` right before operator use.
    pub async fn decrypt_sensitive(
        &self,
        doc: &Value,
        sensitive_fields: &[String],
    ) -> Result<Value> {
        if sensitive_fields.is_empty() {
            return Ok(doc.clone());
        }
        let mut out = doc.clone();
        for field in sensitive_fields {
            if let Some(slot) = get_mut_path(&mut out, field)
                && let Some(encoded) = slot.as_str()
                && encoded.starts_with(ENVELOPE_PREFIX)
            {
                let plaintext = self.decrypt_bytes(encoded).await?;
                *slot = serde_json::from_slice(&plaintext)
                    .context("decrypted sensitive field is not valid JSON")?;
            }
        }
        Ok(out)
    }

    async fn encrypt_bytes(&self, plaintext: &[u8]) -> Result<String> {
        let aad = match self {
            Self::CloudKms { .. } => AAD_KMS,
            Self::LocalKey { .. } => AAD_LOCAL,
            Self::Disabled => {
                bail!(
                    "refusing to persist sensitive field without encryption: set `kmsKey` in everyd.yaml, --kms-key, or EVERYD_ENCRYPTION_KEY"
                );
            }
        };

        let mut dek = [0u8; 32];
        rand::fill(&mut dek);
        let mut nonce_bytes = [0u8; 12];
        rand::fill(&mut nonce_bytes);

        let cipher = Aes256Gcm::new(&dek.into());
        let ciphertext = cipher
            .encrypt(
                &nonce_bytes.into(),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|e| anyhow::anyhow!("AES-256-GCM encryption failed: {e}"))?;

        let (wrapped_dek, kms) = match self {
            Self::CloudKms { kms_key, gcp } => (gcp.kms_encrypt(kms_key, &dek).await?, true),
            Self::LocalKey { master_key } => {
                let mut wrap_nonce = [0u8; 12];
                rand::fill(&mut wrap_nonce);
                let wrap_cipher = Aes256Gcm::new(&(*master_key).into());
                let mut wrapped = wrap_nonce.to_vec();
                let ct = wrap_cipher
                    .encrypt(
                        &wrap_nonce.into(),
                        Payload {
                            msg: dek.as_slice(),
                            aad: AAD_LOCAL,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("local DEK wrap failed: {e}"))?;
                wrapped.extend_from_slice(&ct);
                (B64.encode(wrapped), false)
            }
            Self::Disabled => unreachable!(),
        };

        dek.zeroize();

        let env = Envelope {
            wrapped_dek,
            nonce: B64.encode(nonce_bytes),
            ciphertext: B64.encode(ciphertext),
            kms,
        };
        Ok(format!(
            "{ENVELOPE_PREFIX}{}",
            B64.encode(serde_json::to_vec(&env)?)
        ))
    }

    async fn decrypt_bytes(&self, encoded: &str) -> Result<Vec<u8>> {
        let payload = encoded
            .strip_prefix(ENVELOPE_PREFIX)
            .context("invalid encrypted envelope prefix")?;
        let env: Envelope = serde_json::from_slice(&B64.decode(payload)?)?;

        let (mut dek_vec, aad) = match (self, env.kms) {
            (Self::CloudKms { kms_key, gcp }, true) => {
                (gcp.kms_decrypt(kms_key, &env.wrapped_dek).await?, AAD_KMS)
            }
            (Self::LocalKey { master_key }, false) => {
                let raw = B64.decode(&env.wrapped_dek)?;
                if raw.len() < 13 {
                    bail!("corrupt wrapped DEK");
                }
                let wrap_nonce: [u8; 12] = raw[..12].try_into()?;
                let wrap_cipher = Aes256Gcm::new(&(*master_key).into());
                let dek = wrap_cipher
                    .decrypt(
                        &wrap_nonce.into(),
                        Payload {
                            msg: &raw[12..],
                            aad: AAD_LOCAL,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("local DEK unwrap failed: {e}"))?;
                (dek, AAD_LOCAL)
            }
            _ => bail!("encryptor mode does not match stored envelope key type"),
        };

        let mut dek: [u8; 32] = dek_vec
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid DEK length"))?;
        dek_vec.zeroize();

        let nonce_raw = B64.decode(&env.nonce)?;
        let nonce: [u8; 12] = nonce_raw
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid nonce length"))?;
        let ciphertext = B64.decode(&env.ciphertext)?;

        let cipher = Aes256Gcm::new(&dek.into());
        let plaintext = cipher
            .decrypt(
                &nonce.into(),
                Payload {
                    msg: ciphertext.as_slice(),
                    aad,
                },
            )
            .map_err(|e| anyhow::anyhow!("AES-256-GCM decryption failed: {e}"))?;
        dek.zeroize();
        Ok(plaintext)
    }
}

fn get_path<'a>(doc: &'a Value, dotted: &str) -> Option<&'a Value> {
    let trimmed = dotted
        .strip_prefix("status.")
        .or_else(|| dotted.strip_prefix("spec."))
        .unwrap_or(dotted);
    let mut cursor = doc;
    for seg in trimmed.split('.') {
        cursor = cursor.get(seg)?;
    }
    Some(cursor)
}

fn get_mut_path<'a>(doc: &'a mut Value, dotted: &str) -> Option<&'a mut Value> {
    let trimmed = dotted
        .strip_prefix("status.")
        .or_else(|| dotted.strip_prefix("spec."))
        .unwrap_or(dotted);
    let mut cursor = doc;
    for seg in trimmed.split('.') {
        cursor = cursor.get_mut(seg)?;
    }
    Some(cursor)
}
