//! Encrypts journal values with AWS KMS envelope encryption.
//!
//! Journal values (handler input and output, state, `ctx.run` results, call parameters, awakeable,
//! signal and promise values) go through a [`JournalValueCodec`]. This one encrypts each value
//! with AES-256-GCM under a data encryption key (DEK), which is itself encrypted ("wrapped") by a
//! KMS key. Keys, names, headers, error messages and empty handler input stay in plain text.
//!
//! Values use the RTv1 format of the TypeScript
//! [journal-encryption](https://github.com/restatedev/journal-encryption) library, so they can be
//! read by it and its decryption service, and the other way round:
//!
//! ```text
//! offset  length  field
//! 0       5       prefix "RTv1\0"
//! 5       2       N = length of the wrapped DEK, big-endian u16
//! 7       N       wrapped DEK (KMS GenerateDataKey CiphertextBlob)
//! 7+N     12      AES-GCM IV, random per value
//! 19+N    M       AES-256-GCM ciphertext
//! 19+N+M  16      AES-GCM auth tag
//! ```
//!
//! Like the TypeScript library, one DEK encrypts many values and is replaced after 50M of them, in
//! the background. Unwrapped DEKs are cached, so KMS Decrypt runs once per DEK.
//!
//! `KMS_KEY_ID` is a symmetric KMS key ID, ARN or alias. AWS region and credentials come from the
//! default AWS providers. Both the service and the client need `kms:GenerateDataKey` and
//! `kms:Decrypt` on the key: the codec creates a DEK at startup, even to only read.
//!
//! `restate kv get SecretNotes alice` shows that the stored note starts with `RTv1`.

use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Nonce};
use aws_sdk_kms::error::DisplayErrorContext;
use aws_sdk_kms::primitives::Blob;
use aws_sdk_kms::types::DataKeySpec;
use bytes::{BufMut, Bytes, BytesMut};
use restate_sdk::codec::JournalValueCodec;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::OnceCell;

const PREFIX: &[u8] = b"RTv1\0";
const IV_LENGTH: usize = 12;
const ROTATE_AFTER: u64 = 50_000_000;
const ROTATION_RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum KmsCodecError {
    #[error("{0}")]
    Format(&'static str),
    #[error("failed to encrypt journal value")]
    Encrypt,
    #[error("failed to decrypt journal value")]
    Decrypt,
    #[error("KMS: {0}")]
    Kms(String),
}

// Same messages as StoredCipherText.fromBytes in the TypeScript library.
const INVALID_PREFIX: KmsCodecError = KmsCodecError::Format("Invalid stored ciphertext prefix");
const INVALID_LENGTH: KmsCodecError = KmsCodecError::Format("Invalid stored ciphertext length");

/// Journal value codec writing RTv1 values, with KMS envelope encryption.
pub struct KmsCodec(Arc<Inner>);

struct Inner {
    kms: aws_sdk_kms::Client,
    key_id: String,
    encrypting: Mutex<EncryptingState>,
    // Wrapped DEK => unwrapped DEK. Concurrent decodes of one DEK share a single KMS call, and a
    // failed call removes the entry, so the next decode calls KMS again.
    decrypting: Mutex<HashMap<Bytes, Arc<OnceCell<Aes256Gcm>>>>,
}

struct EncryptingState {
    dek: Arc<Dek>,
    count: u64,
    rotating: bool,
    // After a failed rotation, the next one waits until then, so KMS isn't called on every encode.
    next_rotation: Instant,
}

/// A DEK, unwrapped and as wrapped by KMS.
struct Dek {
    cipher: Aes256Gcm,
    wrapped: Bytes,
}

impl KmsCodec {
    /// Creates the codec and its first DEK.
    pub async fn new(kms: aws_sdk_kms::Client, key_id: String) -> Result<Self, KmsCodecError> {
        let dek = generate_dek(&kms, &key_id).await?;
        let inner = Inner {
            kms,
            key_id,
            encrypting: Mutex::new(EncryptingState {
                dek: dek.clone(),
                count: 0,
                rotating: false,
                next_rotation: Instant::now(),
            }),
            decrypting: Mutex::default(),
        };
        inner.cache(&dek);
        Ok(Self(Arc::new(inner)))
    }
}

impl Inner {
    /// Caches a DEK this process generated, so its values decode without KMS.
    fn cache(&self, dek: &Dek) {
        let cell = OnceCell::new_with(Some(dek.cipher.clone()));
        let mut decrypting = self.decrypting.lock().unwrap();
        decrypting.insert(dek.wrapped.clone(), Arc::new(cell));
    }

    /// Replaces the encrypting DEK. Until it's done, encodes keep using the old one.
    async fn rotate(self: Arc<Self>) {
        let dek = generate_dek(&self.kms, &self.key_id).await;
        if let Ok(dek) = &dek {
            self.cache(dek);
        }
        let mut state = self.encrypting.lock().unwrap();
        state.rotating = false;
        match dek {
            Ok(dek) => {
                state.dek = dek;
                state.count = 0;
            }
            // The TypeScript library exits the process here. This keeps the old DEK, and tries
            // again after a delay.
            Err(e) => {
                state.next_rotation = Instant::now() + ROTATION_RETRY_DELAY;
                tracing::error!("Failed to rotate DEK, still using the old one: {e}");
            }
        }
    }

    /// The unwrapped DEK, from the cache or from KMS Decrypt. A failed Decrypt is dropped from the
    /// cache, so made-up wrapped DEKs don't fill it.
    async fn decrypting_cipher(&self, wrapped: &[u8]) -> Result<Aes256Gcm, KmsCodecError> {
        let cell = {
            let mut decrypting = self.decrypting.lock().unwrap();
            let entry = decrypting.entry(Bytes::copy_from_slice(wrapped));
            entry.or_default().clone()
        };
        let cipher = cell
            .get_or_try_init(|| async {
                let output = self
                    .kms
                    .decrypt()
                    .ciphertext_blob(Blob::new(wrapped))
                    .send()
                    .await
                    .map_err(kms_error)?;
                tracing::info!("Loaded decrypting DEK");
                aes_key(output.plaintext())
            })
            .await;
        match cipher {
            Ok(cipher) => Ok(cipher.clone()),
            Err(e) => {
                let mut decrypting = self.decrypting.lock().unwrap();
                if decrypting
                    .get(wrapped)
                    .is_some_and(|c| Arc::ptr_eq(c, &cell) && !c.initialized())
                {
                    decrypting.remove(wrapped);
                }
                Err(e)
            }
        }
    }
}

impl JournalValueCodec for KmsCodec {
    type Error = KmsCodecError;

    fn encode(&self, value: Bytes) -> Result<Bytes, KmsCodecError> {
        let dek = {
            let mut state = self.0.encrypting.lock().unwrap();
            state.count += 1;
            if state.count > ROTATE_AFTER
                && !state.rotating
                && Instant::now() >= state.next_rotation
            {
                state.rotating = true;
                tokio::spawn(self.0.clone().rotate());
            }
            state.dek.clone()
        };

        let iv = Aes256Gcm::generate_nonce(&mut OsRng);
        // The ciphertext is followed by the auth tag, as RTv1 stores them.
        let ciphertext = (dek.cipher)
            .encrypt(&iv, value.as_ref())
            .map_err(|_| KmsCodecError::Encrypt)?;

        let length = PREFIX.len() + 2 + dek.wrapped.len() + IV_LENGTH + ciphertext.len();
        let mut out = BytesMut::with_capacity(length);
        out.put_slice(PREFIX);
        out.put_u16(dek.wrapped.len() as u16);
        out.put_slice(&dek.wrapped);
        out.put_slice(&iv);
        out.put_slice(&ciphertext);
        Ok(out.freeze())
    }

    async fn decode(&self, value: Bytes) -> Result<Bytes, KmsCodecError> {
        let rest = value.strip_prefix(PREFIX).ok_or(INVALID_PREFIX)?;
        let (length, rest) = rest.split_first_chunk::<2>().ok_or(INVALID_LENGTH)?;
        let wrapped_length = u16::from_be_bytes(*length) as usize;
        let (wrapped, rest) = rest
            .split_at_checked(wrapped_length)
            .ok_or(INVALID_LENGTH)?;
        let (iv, ciphertext) = rest
            .split_first_chunk::<IV_LENGTH>()
            .ok_or(INVALID_LENGTH)?;

        let cipher = self.0.decrypting_cipher(wrapped).await?;
        cipher
            .decrypt(&Nonce::from(*iv), ciphertext)
            .map(Bytes::from)
            .map_err(|_| KmsCodecError::Decrypt)
    }
}

/// Generates a DEK with KMS.
async fn generate_dek(kms: &aws_sdk_kms::Client, key_id: &str) -> Result<Arc<Dek>, KmsCodecError> {
    let output = kms
        .generate_data_key()
        .key_id(key_id)
        .key_spec(DataKeySpec::Aes256)
        .send()
        .await
        .map_err(kms_error)?;
    let wrapped = output
        .ciphertext_blob()
        .ok_or(KmsCodecError::Kms("missing wrapped DEK".into()))?;
    if wrapped.as_ref().len() > u16::MAX as usize {
        return Err(KmsCodecError::Kms(
            "wrapped DEK is too long for RTv1".into(),
        ));
    }
    tracing::info!("Created encrypting DEK with KMS key '{key_id}'");
    Ok(Arc::new(Dek {
        cipher: aes_key(output.plaintext())?,
        wrapped: Bytes::copy_from_slice(wrapped.as_ref()),
    }))
}

fn aes_key(plaintext: Option<&Blob>) -> Result<Aes256Gcm, KmsCodecError> {
    let plaintext = plaintext.ok_or(KmsCodecError::Kms("missing DEK plaintext".into()))?;
    Aes256Gcm::new_from_slice(plaintext.as_ref())
        .map_err(|_| KmsCodecError::Kms("DEK is not 32 bytes".into()))
}

fn kms_error(err: impl std::error::Error) -> KmsCodecError {
    KmsCodecError::Kms(DisplayErrorContext(err).to_string())
}
