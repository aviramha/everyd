use crate::gcp::GcpAuth;
use aes_gcm::{
    Aes256Gcm,
    aead::{Aead as _, KeyInit as _, Payload},
};
use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use hkdf::Hkdf;
use ml_kem::{
    Ciphertext, Decapsulate as _, DecapsulationKey, Encapsulate as _, EncapsulationKey, Kem as _,
    KeyExport as _, MlKem1024, array::Array,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Sha384;
use zeroize::Zeroize;

const ENVELOPE_PREFIX: &str = "enc:pqc1:";
const AAD_MLKEM: &[u8] = b"everyd:enc:pqc1:ml-kem-1024:aes-256-gcm";
const AAD_KMS: &[u8] = b"everyd:enc:pqc1:kms:aes-256-gcm";
const HKDF_INFO: &[u8] = b"everyd:dek:ml-kem-1024:aes-256-gcm";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "alg", rename_all = "kebab-case")]
enum Envelope {
    /// Post-quantum FIPS 203 ML-KEM-1024 + HKDF-SHA-384 + AES-256-GCM (NIST Category 5).
    MlKem1024Aes256Gcm {
        kem_ct: String,
        salt: String,
        nonce: String,
        ciphertext: String,
    },
    /// Google Cloud KMS wrapped 256-bit DEK + AES-256-GCM.
    CloudKmsAes256Gcm {
        wrapped_dek: String,
        nonce: String,
        ciphertext: String,
    },
}

pub struct PqcKeypair {
    pub public_key_b64: String,
    pub secret_seed_b64: String,
}

/// Generates a fresh FIPS 203 ML-KEM-1024 keypair (64-byte seed + 1568-byte encapsulation key).
#[must_use]
pub fn generate_pqc_keypair() -> PqcKeypair {
    let (dk, ek) = MlKem1024::generate_keypair();
    let mut seed = dk.to_bytes();
    let secret_seed_b64 = B64.encode(seed.as_slice());
    seed.zeroize();
    let public_key_b64 = B64.encode(ek.to_bytes().as_slice());
    PqcKeypair {
        public_key_b64,
        secret_seed_b64,
    }
}

/// Post-quantum envelope encryptor for `sensitive: true` schema fields.
///
/// Supports:
/// - **ML-KEM-1024 + HKDF-SHA-384 + AES-256-GCM** (NIST FIPS 203 Category 5). Allows split CI keys:
///   `--propose` only needs the public encapsulation key (`pqcPublicKey` / `EVERYD_PQC_PUBLIC_KEY`),
///   while `--apply` holds the decapsulation seed (`EVERYD_PQC_SECRET_KEY`).
/// - **Google Cloud KMS + AES-256-GCM** (`kmsKey` / `EVERYD_KMS_KEY`).
#[derive(Clone)]
pub enum Encryptor {
    MlKem1024 {
        encapsulation_key: Box<EncapsulationKey<MlKem1024>>,
        decapsulation_key: Option<Box<DecapsulationKey<MlKem1024>>>,
    },
    CloudKms {
        kms_key: String,
        gcp: GcpAuth,
    },
    Disabled,
}

impl Encryptor {
    pub fn from_config(
        pqc_public_key_b64: Option<String>,
        pqc_secret_seed_b64: Option<String>,
        kms_key: Option<String>,
        gcp: GcpAuth,
    ) -> Result<Self> {
        if let Some(seed_b64) = pqc_secret_seed_b64 {
            let mut raw = B64
                .decode(seed_b64.trim())
                .context("EVERYD_PQC_SECRET_KEY must be valid base64")?;
            let seed = Array::try_from(raw.as_slice()).map_err(|_| {
                anyhow::anyhow!("EVERYD_PQC_SECRET_KEY must decode to a 64-byte FIPS 203 seed")
            })?;
            raw.zeroize();
            let dk = DecapsulationKey::<MlKem1024>::from_seed(seed);
            let ek = dk.encapsulation_key().clone();
            return Ok(Self::MlKem1024 {
                encapsulation_key: Box::new(ek),
                decapsulation_key: Some(Box::new(dk)),
            });
        }

        if let Some(pub_b64) = pqc_public_key_b64 {
            let raw = B64
                .decode(pub_b64.trim())
                .context("pqcPublicKey / EVERYD_PQC_PUBLIC_KEY must be valid base64")?;
            let key_arr = Array::try_from(raw.as_slice())
                .map_err(|_| anyhow::anyhow!("ML-KEM-1024 public key must decode to 1568 bytes"))?;
            let ek = EncapsulationKey::<MlKem1024>::new(&key_arr)
                .map_err(|_| anyhow::anyhow!("invalid ML-KEM-1024 encapsulation key"))?;
            return Ok(Self::MlKem1024 {
                encapsulation_key: Box::new(ek),
                decapsulation_key: None,
            });
        }

        if let Some(kms_key) = kms_key {
            return Ok(Self::CloudKms { kms_key, gcp });
        }

        Ok(Self::Disabled)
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
        let mut nonce_bytes = [0u8; 12];
        rand::fill(&mut nonce_bytes);

        let envelope = match self {
            Self::MlKem1024 {
                encapsulation_key, ..
            } => {
                let (kem_ct, mut shared_secret) = encapsulation_key.encapsulate();
                let mut salt = [0u8; 32];
                rand::fill(&mut salt);

                let mut dek = derive_dek(&salt, shared_secret.as_slice())?;
                shared_secret.zeroize();

                let cipher = Aes256Gcm::new(&dek.into());
                let ciphertext = cipher
                    .encrypt(
                        &nonce_bytes.into(),
                        Payload {
                            msg: plaintext,
                            aad: AAD_MLKEM,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("AES-256-GCM encryption failed: {e}"))?;
                dek.zeroize();

                Envelope::MlKem1024Aes256Gcm {
                    kem_ct: B64.encode(kem_ct.as_slice()),
                    salt: B64.encode(salt),
                    nonce: B64.encode(nonce_bytes),
                    ciphertext: B64.encode(ciphertext),
                }
            }
            Self::CloudKms { kms_key, gcp } => {
                let mut dek = [0u8; 32];
                rand::fill(&mut dek);
                let cipher = Aes256Gcm::new(&dek.into());
                let ciphertext = cipher
                    .encrypt(
                        &nonce_bytes.into(),
                        Payload {
                            msg: plaintext,
                            aad: AAD_KMS,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("AES-256-GCM encryption failed: {e}"))?;
                let wrapped_dek = gcp.kms_encrypt(kms_key, &dek).await?;
                dek.zeroize();

                Envelope::CloudKmsAes256Gcm {
                    wrapped_dek,
                    nonce: B64.encode(nonce_bytes),
                    ciphertext: B64.encode(ciphertext),
                }
            }
            Self::Disabled => {
                bail!(
                    "refusing to persist sensitive field without encryption: configure `pqcPublicKey`/`EVERYD_PQC_SECRET_KEY` or `kmsKey`"
                );
            }
        };

        Ok(format!(
            "{ENVELOPE_PREFIX}{}",
            B64.encode(serde_json::to_vec(&envelope)?)
        ))
    }

    async fn decrypt_bytes(&self, encoded: &str) -> Result<Vec<u8>> {
        let payload = encoded
            .strip_prefix(ENVELOPE_PREFIX)
            .context("invalid encrypted envelope prefix")?;
        let envelope: Envelope = serde_json::from_slice(&B64.decode(payload)?)?;

        match (self, envelope) {
            (
                Self::MlKem1024 {
                    decapsulation_key: Some(dk),
                    ..
                },
                Envelope::MlKem1024Aes256Gcm {
                    kem_ct,
                    salt,
                    nonce,
                    ciphertext,
                },
            ) => {
                let ct_raw = B64.decode(&kem_ct)?;
                let ct_arr: Ciphertext<MlKem1024> = Array::try_from(ct_raw.as_slice())
                    .map_err(|_| anyhow::anyhow!("invalid ML-KEM-1024 ciphertext length"))?;
                let mut shared_secret = dk.decapsulate(&ct_arr);

                let salt_raw = B64.decode(&salt)?;
                let mut dek = derive_dek(&salt_raw, shared_secret.as_slice())?;
                shared_secret.zeroize();

                let nonce_bytes = decode_nonce(&nonce)?;
                let ciphertext_bytes = B64.decode(&ciphertext)?;
                let cipher = Aes256Gcm::new(&dek.into());
                let plaintext = cipher
                    .decrypt(
                        &nonce_bytes.into(),
                        Payload {
                            msg: ciphertext_bytes.as_slice(),
                            aad: AAD_MLKEM,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("AES-256-GCM decryption failed: {e}"))?;
                dek.zeroize();
                Ok(plaintext)
            }
            (
                Self::MlKem1024 {
                    decapsulation_key: None,
                    ..
                },
                Envelope::MlKem1024Aes256Gcm { .. },
            ) => {
                bail!(
                    "cannot decrypt ML-KEM-1024 field with public key only; set EVERYD_PQC_SECRET_KEY"
                )
            }
            (
                Self::CloudKms { kms_key, gcp },
                Envelope::CloudKmsAes256Gcm {
                    wrapped_dek,
                    nonce,
                    ciphertext,
                },
            ) => {
                let mut dek_vec = gcp.kms_decrypt(kms_key, &wrapped_dek).await?;
                let mut dek: [u8; 32] = dek_vec
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("invalid DEK length returned by Cloud KMS"))?;
                dek_vec.zeroize();

                let nonce_bytes = decode_nonce(&nonce)?;
                let ciphertext_bytes = B64.decode(&ciphertext)?;
                let cipher = Aes256Gcm::new(&dek.into());
                let plaintext = cipher
                    .decrypt(
                        &nonce_bytes.into(),
                        Payload {
                            msg: ciphertext_bytes.as_slice(),
                            aad: AAD_KMS,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("AES-256-GCM decryption failed: {e}"))?;
                dek.zeroize();
                Ok(plaintext)
            }
            _ => bail!("encryptor configuration does not match stored envelope algorithm"),
        }
    }
}

fn derive_dek(salt: &[u8], shared_secret: &[u8]) -> Result<[u8; 32]> {
    let hk = Hkdf::<Sha384>::new(Some(salt), shared_secret);
    let mut dek = [0u8; 32];
    hk.expand(HKDF_INFO, &mut dek)
        .map_err(|_| anyhow::anyhow!("HKDF-SHA-384 key derivation failed"))?;
    Ok(dek)
}

fn decode_nonce(nonce_b64: &str) -> Result<[u8; 12]> {
    let raw = B64.decode(nonce_b64)?;
    raw.try_into()
        .map_err(|_| anyhow::anyhow!("invalid AES-GCM nonce length"))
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
