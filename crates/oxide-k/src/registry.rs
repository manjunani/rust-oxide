//! # Global State Registry
//!
//! Persistent, kernel-owned storage for module metadata and system-wide
//! configuration.
//!
//! The registry uses SQLite via `sqlx`: in memory ([`StateRegistry::in_memory`])
//! or a plain file ([`StateRegistry::connect`]). With the `encrypted` Cargo
//! feature, [`StateRegistry::open_encrypted`] encrypts configuration *values*.
//!
//! ## Schema
//!
//! * `modules` – one row per registered module.
//! * `config` – key/value store for arbitrary configuration values.
//! * `registry_meta` – created by `open_encrypted` only; holds the random
//!   salt for key derivation.
//!
//! Configuration values are stored as JSON text so callers can persist any
//! `serde::Serialize` type.
//!
//! ## What `open_encrypted` protects, and what it does not
//!
//! Encrypted (AES-256-GCM, fresh random nonce per write):
//!
//! * the **value** of every `config` row written through
//!   [`StateRegistry::set_config`]. Each ciphertext is bound to its config key
//!   name, so a value copied onto another key fails to decrypt.
//!
//! **Not** encrypted, readable by anyone who can read the file:
//!
//! * config **key names** and `updated_at` timestamps;
//! * the whole `modules` table (ids, names, versions, state, descriptions);
//! * the XAI decision log ([`crate::xai`], table `xai_decisions`), including
//!   its `rationale`, `inputs` and `output` columns;
//! * any other table an extension creates through [`StateRegistry::pool`].
//!
//! These stay plain because they are queried, filtered and ordered in SQL;
//! encrypting them means changing those queries and the stored format, which
//! is more than this value-level scheme does. Do not put secrets in module
//! descriptions or XAI records. For whole-file protection use full-disk
//! encryption or an encrypted volume.
//!
//! Also not covered: an attacker with write access to the file can delete
//! rows, roll a value back to an older ciphertext of the *same* key, or
//! destroy the salt (which makes values unreadable, not readable). Opening an
//! encrypted file with plain [`StateRegistry::connect`] and calling
//! `set_config` writes plain text next to the encrypted rows.
//!
//! ## Key derivation and stored format
//!
//! The key string is stretched with **Argon2id** (19 MiB, 2 passes, 1 lane)
//! and a random 16-byte salt stored in `registry_meta`. An empty or
//! whitespace-only key is rejected. Stored values look like
//! `v2:base64url(nonce[12] ++ ciphertext ++ tag[16])`; the associated data is
//! `"oxide-k/registry/config/v2\0" ++ key name`.
//!
//! Releases up to 0.3.x used an unsalted SHA-256 of the key string and no
//! associated data (no `v2:` prefix). Such rows are **not** read
//! transparently: `get_config` returns an error that names
//! [`StateRegistry::migrate_legacy_encryption`], which re-encrypts them in
//! place with the same key string.

#[cfg(feature = "encrypted")]
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Row, SqlitePool};

use crate::error::{KernelError, Result};
use crate::module::{ModuleKind, ModuleMetadata, ModuleState};

// ---------------------------------------------------------------------------
// Optional AES-256-GCM encryption (feature = "encrypted")
// ---------------------------------------------------------------------------

/// Prefix of values written by the current scheme.
#[cfg(feature = "encrypted")]
const V2_PREFIX: &str = "v2:";
/// Domain-separation label that starts the AEAD associated data.
#[cfg(feature = "encrypted")]
const V2_AAD_LABEL: &[u8] = b"oxide-k/registry/config/v2\0";
/// Row in `registry_meta` holding the base64url KDF salt.
#[cfg(feature = "encrypted")]
const SALT_META_KEY: &str = "config_kdf_salt";
#[cfg(feature = "encrypted")]
const SALT_LEN: usize = 16;
#[cfg(feature = "encrypted")]
const NONCE_LEN: usize = 12;

/// Encryption context used by [`StateRegistry::open_encrypted`]. See the
/// [module docs](self) for the scheme.
#[cfg(feature = "encrypted")]
#[derive(Clone)]
struct RegistryCipher {
    /// Argon2id-derived key; used for everything that is written.
    cipher: Arc<aes_gcm::Aes256Gcm>,
    /// Unsalted SHA-256 key of the old scheme; used only by
    /// `migrate_legacy_encryption` to read old rows.
    legacy: Arc<aes_gcm::Aes256Gcm>,
}

/// Why a stored value could not be decrypted.
#[cfg(feature = "encrypted")]
enum DecryptError {
    /// The value has no `v2:` prefix: old scheme, or plain text.
    NotV2,
    /// Wrong key, wrong config key name, or corrupted data.
    Failed(anyhow::Error),
}

#[cfg(feature = "encrypted")]
impl RegistryCipher {
    /// Derive the keys. Argon2id is deliberately slow (tens of milliseconds
    /// in release builds); call this off the async runtime.
    fn derive(key_str: &str, salt: &[u8]) -> anyhow::Result<Self> {
        use aes_gcm::aead::KeyInit;
        use argon2::{Algorithm, Argon2, Params, Version};
        use sha2::{Digest, Sha256};

        // Fixed parameters (OWASP's minimum for Argon2id): they are part of
        // the `v2` format, so changing them needs a new format version.
        let params = Params::new(19 * 1024, 2, 1, Some(32))
            .map_err(|e| anyhow::anyhow!("argon2 params: {e}"))?;
        let mut key = [0u8; 32];
        Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password_into(key_str.as_bytes(), salt, &mut key)
            .map_err(|e| anyhow::anyhow!("argon2: {e}"))?;
        let cipher = aes_gcm::Aes256Gcm::new_from_slice(&key)
            .map_err(|e| anyhow::anyhow!("aes key: {e}"))?;
        key.fill(0);

        let legacy_key = Sha256::digest(key_str.as_bytes());
        let legacy = aes_gcm::Aes256Gcm::new(&legacy_key);
        Ok(Self {
            cipher: Arc::new(cipher),
            legacy: Arc::new(legacy),
        })
    }

    fn aad(config_key: &str) -> Vec<u8> {
        let mut aad = Vec::with_capacity(V2_AAD_LABEL.len() + config_key.len());
        aad.extend_from_slice(V2_AAD_LABEL);
        aad.extend_from_slice(config_key.as_bytes());
        aad
    }

    /// Encrypt `plaintext` so that it only decrypts under `config_key`.
    fn encrypt(&self, config_key: &str, plaintext: &str) -> anyhow::Result<String> {
        use aes_gcm::aead::{Aead, AeadCore, OsRng, Payload};
        use base64ct::{Base64Url, Encoding};

        let nonce = aes_gcm::Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad: &Self::aad(config_key),
                },
            )
            .map_err(|e| anyhow::anyhow!("encrypt: {e}"))?;

        let mut blob = nonce.to_vec();
        blob.extend_from_slice(&ciphertext);
        Ok(format!("{V2_PREFIX}{}", Base64Url::encode_string(&blob)))
    }

    /// Decrypt a `v2:` value stored under `config_key`.
    fn decrypt(&self, config_key: &str, stored: &str) -> std::result::Result<String, DecryptError> {
        use aes_gcm::aead::{Aead, Payload};

        let encoded = stored.strip_prefix(V2_PREFIX).ok_or(DecryptError::NotV2)?;
        let (nonce, ciphertext) = split_blob(encoded).map_err(DecryptError::Failed)?;
        let plaintext = self
            .cipher
            .decrypt(
                aes_gcm::Nonce::from_slice(&nonce),
                Payload {
                    msg: &ciphertext,
                    aad: &Self::aad(config_key),
                },
            )
            .map_err(|_| {
                DecryptError::Failed(anyhow::anyhow!(
                    "authentication failed (wrong key, value moved from another \
                     config key, or corrupted data)"
                ))
            })?;
        String::from_utf8(plaintext).map_err(|e| DecryptError::Failed(anyhow::anyhow!("utf8: {e}")))
    }

    /// Decrypt a value written by the old scheme (SHA-256 key, no associated
    /// data). `None` if it is not such a value or the key does not match.
    fn decrypt_legacy(&self, stored: &str) -> Option<String> {
        use aes_gcm::aead::Aead;

        let (nonce, ciphertext) = split_blob(stored).ok()?;
        let plaintext = self
            .legacy
            .decrypt(aes_gcm::Nonce::from_slice(&nonce), ciphertext.as_slice())
            .ok()?;
        String::from_utf8(plaintext).ok()
    }
}

/// Split `base64url(nonce ++ ciphertext)` into its two parts.
#[cfg(feature = "encrypted")]
fn split_blob(encoded: &str) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    use base64ct::{Base64Url, Encoding};

    let blob = Base64Url::decode_vec(encoded).map_err(|e| anyhow::anyhow!("base64 decode: {e}"))?;
    if blob.len() < NONCE_LEN {
        return Err(anyhow::anyhow!("encrypted blob too short"));
    }
    let (nonce, ciphertext) = blob.split_at(NONCE_LEN);
    Ok((nonce.to_vec(), ciphertext.to_vec()))
}

/// Reject keys that give no protection.
#[cfg(feature = "encrypted")]
fn check_key(key_str: &str) -> Result<()> {
    if key_str.trim().is_empty() {
        return Err(KernelError::Other(anyhow::anyhow!(
            "registry encryption key is empty; refusing to open an encrypted registry \
             with a key anyone can guess"
        )));
    }
    Ok(())
}

/// Result of [`StateRegistry::migrate_legacy_encryption`].
#[cfg(feature = "encrypted")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyMigration {
    /// Number of config rows re-encrypted with the current scheme.
    pub migrated: usize,
    /// Config keys that were left untouched because they are neither in the
    /// current format nor decryptable with this key under the old scheme
    /// (plain-text rows, or rows written with a different key).
    pub skipped: Vec<String>,
}

/// A record stored in the `modules` table.
#[derive(Debug, Clone)]
pub struct ModuleRecord {
    /// Module id.
    pub id: String,
    /// Module name.
    pub name: String,
    /// Module version.
    pub version: String,
    /// Module kind / execution layer.
    pub kind: ModuleKind,
    /// Last reported lifecycle state.
    pub state: ModuleState,
    /// Optional description.
    pub description: Option<String>,
    /// Timestamp of last update.
    pub updated_at: DateTime<Utc>,
}

/// The kernel's persistent registry of module metadata and configuration.
///
/// Internally backed by an `sqlx::SqlitePool`. Cheaply cloneable.
///
/// Config values are optionally encrypted at rest with AES-256-GCM when the
/// registry is opened via [`StateRegistry::open_encrypted`] (requires the
/// `encrypted` Cargo feature). Module metadata and the XAI log are never
/// encrypted; see the [module docs](self).
#[derive(Clone)]
pub struct StateRegistry {
    pool: SqlitePool,
    #[cfg(feature = "encrypted")]
    cipher: Option<RegistryCipher>,
}

impl StateRegistry {
    /// Create a new in-memory registry. Suitable for tests and early
    /// development.
    pub async fn in_memory() -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .in_memory(true)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;

        let registry = Self {
            pool,
            #[cfg(feature = "encrypted")]
            cipher: None,
        };
        registry.migrate().await?;
        Ok(registry)
    }

    /// Connect to an on-disk SQLite database. The file is created if missing.
    pub async fn connect(path: &str) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;

        let registry = Self {
            pool,
            #[cfg(feature = "encrypted")]
            cipher: None,
        };
        registry.migrate().await?;
        Ok(registry)
    }

    /// Open or create an on-disk registry whose config **values** are
    /// encrypted.
    ///
    /// Values are AES-256-GCM ciphertext bound to their config key name; the
    /// key is derived from `key_str` with Argon2id and a random salt stored in
    /// the file. Config key names, module metadata and the XAI log stay plain
    /// text; see the [module docs](self) for the full list.
    ///
    /// On Unix a file created by this call gets mode `0600`; an existing
    /// file's permissions are left alone.
    ///
    /// To read the key from the environment use
    /// [`StateRegistry::key_from_env`] as the `key_str` argument.
    ///
    /// # Errors
    ///
    /// Fails if `key_str` is empty or only whitespace, or on database errors.
    /// A wrong key is not detected here: it shows up as a decrypt error on the
    /// first [`get_config`](Self::get_config).
    ///
    /// *Requires the `encrypted` Cargo feature.*
    #[cfg(feature = "encrypted")]
    pub async fn open_encrypted(path: &str, key_str: &str) -> Result<Self> {
        check_key(key_str)?;

        #[cfg(unix)]
        let existed = std::path::Path::new(path).exists();

        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;

        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
                |e| KernelError::Other(anyhow::anyhow!("set registry file mode 0600: {e}")),
            )?;
        }

        let salt = load_or_create_salt(&pool).await?;
        let key_owned = key_str.to_owned();
        let cipher = tokio::task::spawn_blocking(move || RegistryCipher::derive(&key_owned, &salt))
            .await
            .map_err(|e| KernelError::Other(anyhow::anyhow!("key derivation task: {e}")))?
            .map_err(|e| KernelError::Other(anyhow::anyhow!("key derivation: {e}")))?;

        let registry = Self {
            pool,
            cipher: Some(cipher),
        };
        registry.migrate().await?;
        Ok(registry)
    }

    /// Read the registry encryption key from the `OXIDE_REGISTRY_KEY`
    /// environment variable.
    ///
    /// Returns an error if the variable is not set, is not valid Unicode, or
    /// is empty / only whitespace.
    #[cfg(feature = "encrypted")]
    pub fn key_from_env() -> Result<String> {
        let key = std::env::var("OXIDE_REGISTRY_KEY").map_err(|_| {
            KernelError::Other(anyhow::anyhow!(
                "OXIDE_REGISTRY_KEY env var not set; \
                 set it or call open_encrypted with an explicit key"
            ))
        })?;
        check_key(&key).map_err(|_| {
            KernelError::Other(anyhow::anyhow!(
                "OXIDE_REGISTRY_KEY is set but empty; refusing to use an empty encryption key"
            ))
        })?;
        Ok(key)
    }

    /// Re-encrypt config rows written by the old scheme (unsalted SHA-256
    /// key, value not bound to its key name; releases up to 0.3.x) with the
    /// current one. Run it once after upgrading, on a registry opened with
    /// [`open_encrypted`](Self::open_encrypted) and the **same key string**
    /// as before.
    ///
    /// Rows already in the current format are left alone. Rows that are
    /// neither current nor decryptable with this key under the old scheme are
    /// left alone too and reported in [`LegacyMigration::skipped`]. All
    /// changes happen in one transaction.
    ///
    /// Note that the old scheme did not bind values to key names, so this
    /// cannot tell whether old rows were swapped before the migration.
    ///
    /// # Errors
    ///
    /// Fails if the registry was not opened with `open_encrypted`, or on
    /// database errors.
    #[cfg(feature = "encrypted")]
    pub async fn migrate_legacy_encryption(&self) -> Result<LegacyMigration> {
        let cipher = self.cipher.as_ref().ok_or_else(|| {
            KernelError::Other(anyhow::anyhow!(
                "migrate_legacy_encryption needs a registry opened with open_encrypted"
            ))
        })?;

        let mut report = LegacyMigration::default();
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query("SELECT key, value FROM config ORDER BY key")
            .fetch_all(&mut *tx)
            .await?;
        for row in rows {
            let key: String = row.try_get("key").map_err(KernelError::Registry)?;
            let stored: String = row.try_get("value").map_err(KernelError::Registry)?;
            if stored.starts_with(V2_PREFIX) {
                continue;
            }
            let Some(json) = cipher.decrypt_legacy(&stored) else {
                report.skipped.push(key);
                continue;
            };
            let fresh = cipher
                .encrypt(&key, &json)
                .map_err(|e| KernelError::Other(anyhow::anyhow!("config encrypt: {e}")))?;
            sqlx::query("UPDATE config SET value = ?1 WHERE key = ?2")
                .bind(fresh)
                .bind(&key)
                .execute(&mut *tx)
                .await?;
            report.migrated += 1;
        }
        tx.commit().await?;
        Ok(report)
    }

    /// Read-only access to the underlying `sqlx` pool. Used by the XAI
    /// decision log and other in-kernel extensions that need to manage
    /// additional tables alongside the core registry schema.
    pub fn pool(&self) -> &sqlx::SqlitePool {
        &self.pool
    }

    /// Run the bootstrap schema migration. Idempotent.
    async fn migrate(&self) -> Result<()> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS modules (
                id          TEXT PRIMARY KEY,
                name        TEXT NOT NULL,
                version     TEXT NOT NULL,
                kind        TEXT NOT NULL,
                state       TEXT NOT NULL,
                description TEXT,
                updated_at  TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS config (
                key        TEXT PRIMARY KEY,
                value      TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            "#,
        )
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Module metadata
    // -----------------------------------------------------------------------

    /// Insert or update a module's metadata.
    pub async fn upsert_module(&self, metadata: &ModuleMetadata, state: ModuleState) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let kind = serde_json::to_string(&metadata.kind)?;
        let state_str = serde_json::to_string(&state)?;

        sqlx::query(
            r#"
            INSERT INTO modules (id, name, version, kind, state, description, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(id) DO UPDATE SET
                name        = excluded.name,
                version     = excluded.version,
                kind        = excluded.kind,
                state       = excluded.state,
                description = excluded.description,
                updated_at  = excluded.updated_at
            "#,
        )
        .bind(&metadata.id)
        .bind(&metadata.name)
        .bind(&metadata.version)
        .bind(kind)
        .bind(state_str)
        .bind(metadata.description.as_deref())
        .bind(now)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Update only the state column for a given module.
    pub async fn set_module_state(&self, id: &str, state: ModuleState) -> Result<()> {
        let state_str = serde_json::to_string(&state)?;
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query("UPDATE modules SET state = ?1, updated_at = ?2 WHERE id = ?3")
            .bind(state_str)
            .bind(now)
            .bind(id)
            .execute(&self.pool)
            .await?;

        if res.rows_affected() == 0 {
            return Err(KernelError::UnknownModule(id.to_string()));
        }
        Ok(())
    }

    /// Fetch a single module record by id.
    pub async fn get_module(&self, id: &str) -> Result<Option<ModuleRecord>> {
        let row = sqlx::query(
            "SELECT id, name, version, kind, state, description, updated_at FROM modules WHERE id = ?1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;

        row.map(row_to_module_record).transpose()
    }

    /// List all module records.
    pub async fn list_modules(&self) -> Result<Vec<ModuleRecord>> {
        let rows = sqlx::query(
            "SELECT id, name, version, kind, state, description, updated_at FROM modules ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(row_to_module_record).collect()
    }

    // -----------------------------------------------------------------------
    // Configuration key/value store
    // -----------------------------------------------------------------------

    /// Persist a configuration value. The value is serialized to JSON.
    ///
    /// When the registry was opened via `open_encrypted` the stored value is
    /// AES-256-GCM ciphertext bound to `key`; otherwise it is plain JSON.
    /// The key name itself is always stored in plain text.
    pub async fn set_config<T: Serialize>(&self, key: &str, value: &T) -> Result<()> {
        let json = serde_json::to_string(value)?;

        #[cfg(feature = "encrypted")]
        let stored = if let Some(cipher) = &self.cipher {
            cipher
                .encrypt(key, &json)
                .map_err(|e| KernelError::Other(anyhow::anyhow!("config encrypt: {e}")))?
        } else {
            json
        };

        #[cfg(not(feature = "encrypted"))]
        let stored = json;

        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"
            INSERT INTO config (key, value, updated_at)
            VALUES (?1, ?2, ?3)
            ON CONFLICT(key) DO UPDATE SET
                value      = excluded.value,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(key)
        .bind(stored)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Fetch a configuration value and deserialize it. Returns
    /// [`KernelError::ConfigNotFound`] if the key does not exist.
    ///
    /// Transparently decrypts when the registry is encrypted. Decryption fails
    /// (with [`KernelError::Other`]) if the key is wrong, the stored value was
    /// copied from a different config key, or the value was written by the
    /// old scheme and not yet migrated.
    pub async fn get_config<T: DeserializeOwned>(&self, key: &str) -> Result<T> {
        let row = sqlx::query("SELECT value FROM config WHERE key = ?1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;

        let Some(row) = row else {
            return Err(KernelError::ConfigNotFound(key.to_string()));
        };

        let stored: String = row.try_get("value").map_err(KernelError::Registry)?;

        #[cfg(feature = "encrypted")]
        let json = if let Some(cipher) = &self.cipher {
            match cipher.decrypt(key, &stored) {
                Ok(json) => json,
                Err(DecryptError::NotV2) => {
                    return Err(KernelError::Other(anyhow::anyhow!(
                        "config decrypt: value for `{key}` is not in the current encrypted \
                         format (written by the pre-0.4 scheme, or as plain text); call \
                         StateRegistry::migrate_legacy_encryption() once to re-encrypt old values"
                    )))
                }
                Err(DecryptError::Failed(e)) => {
                    return Err(KernelError::Other(anyhow::anyhow!(
                        "config decrypt for `{key}`: {e}"
                    )))
                }
            }
        } else {
            stored
        };

        #[cfg(not(feature = "encrypted"))]
        let json = stored;

        let parsed: T = serde_json::from_str(&json)?;
        Ok(parsed)
    }

    /// Fetch a configuration value, returning `None` if missing instead of an error.
    pub async fn try_get_config<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        match self.get_config::<T>(key).await {
            Ok(v) => Ok(Some(v)),
            Err(KernelError::ConfigNotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Delete a configuration value. Returns `true` if a row was removed.
    pub async fn delete_config(&self, key: &str) -> Result<bool> {
        let res = sqlx::query("DELETE FROM config WHERE key = ?1")
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }
}

/// Read the KDF salt from `registry_meta`, creating both on first use.
#[cfg(feature = "encrypted")]
async fn load_or_create_salt(pool: &SqlitePool) -> Result<Vec<u8>> {
    use base64ct::{Base64Url, Encoding};
    use rand::RngCore;

    sqlx::query(
        "CREATE TABLE IF NOT EXISTS registry_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    )
    .execute(pool)
    .await?;

    let mut fresh = [0u8; SALT_LEN];
    rand::rngs::OsRng.fill_bytes(&mut fresh);
    // `OR IGNORE` keeps the existing salt, also when two openers race.
    sqlx::query("INSERT OR IGNORE INTO registry_meta (key, value) VALUES (?1, ?2)")
        .bind(SALT_META_KEY)
        .bind(Base64Url::encode_string(&fresh))
        .execute(pool)
        .await?;

    let row = sqlx::query("SELECT value FROM registry_meta WHERE key = ?1")
        .bind(SALT_META_KEY)
        .fetch_one(pool)
        .await?;
    let encoded: String = row.try_get("value").map_err(KernelError::Registry)?;
    let salt = Base64Url::decode_vec(&encoded)
        .map_err(|e| KernelError::Other(anyhow::anyhow!("registry KDF salt is corrupt: {e}")))?;
    if salt.len() != SALT_LEN {
        return Err(KernelError::Other(anyhow::anyhow!(
            "registry KDF salt is corrupt: expected {SALT_LEN} bytes, found {}",
            salt.len()
        )));
    }
    Ok(salt)
}

fn row_to_module_record(row: sqlx::sqlite::SqliteRow) -> Result<ModuleRecord> {
    let kind: String = row.try_get("kind").map_err(KernelError::Registry)?;
    let state: String = row.try_get("state").map_err(KernelError::Registry)?;
    let updated_at: String = row.try_get("updated_at").map_err(KernelError::Registry)?;

    let updated_at = DateTime::parse_from_rfc3339(&updated_at)
        .map_err(|e| KernelError::Other(anyhow::anyhow!("invalid updated_at: {e}")))?
        .with_timezone(&Utc);

    Ok(ModuleRecord {
        id: row.try_get("id").map_err(KernelError::Registry)?,
        name: row.try_get("name").map_err(KernelError::Registry)?,
        version: row.try_get("version").map_err(KernelError::Registry)?,
        kind: serde_json::from_str(&kind)?,
        state: serde_json::from_str(&state)?,
        description: row.try_get("description").map_err(KernelError::Registry)?,
        updated_at,
    })
}

// ---------------------------------------------------------------------------
// Encrypted-registry tests (feature = "encrypted")
// ---------------------------------------------------------------------------

#[cfg(all(test, feature = "encrypted"))]
mod encrypted_tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn encrypted_config_round_trips() {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.path().to_str().unwrap();

        {
            let reg = StateRegistry::open_encrypted(path, "s3cr3t-key")
                .await
                .unwrap();
            reg.set_config("api_token", &"my-super-secret-token")
                .await
                .unwrap();
            let v: String = reg.get_config("api_token").await.unwrap();
            assert_eq!(v, "my-super-secret-token");
        }

        // Reopen — data persists across registry handles.
        let reg2 = StateRegistry::open_encrypted(path, "s3cr3t-key")
            .await
            .unwrap();
        let v2: String = reg2.get_config("api_token").await.unwrap();
        assert_eq!(v2, "my-super-secret-token");
    }

    #[tokio::test]
    async fn encrypted_value_not_readable_as_plain_json() {
        let tmp = NamedTempFile::new().unwrap();
        let reg = StateRegistry::open_encrypted(tmp.path().to_str().unwrap(), "key")
            .await
            .unwrap();
        reg.set_config("secret", &42i32).await.unwrap();

        // Open same file WITHOUT encryption key — raw stored value is ciphertext.
        let plain = StateRegistry::connect(tmp.path().to_str().unwrap())
            .await
            .unwrap();
        // `get_config` treats the blob as raw JSON → deserialization fails.
        let err = plain.get_config::<i32>("secret").await.unwrap_err();
        assert!(
            matches!(err, KernelError::Serde(_)),
            "expected Serde error, got {err}"
        );
    }

    async fn raw_value(reg: &StateRegistry, key: &str) -> String {
        sqlx::query("SELECT value FROM config WHERE key = ?1")
            .bind(key)
            .fetch_one(reg.pool())
            .await
            .unwrap()
            .get("value")
    }

    async fn set_raw_value(reg: &StateRegistry, key: &str, value: &str) {
        sqlx::query("UPDATE config SET value = ?1 WHERE key = ?2")
            .bind(value)
            .bind(key)
            .execute(reg.pool())
            .await
            .unwrap();
    }

    /// What releases up to 0.3.x wrote: SHA-256(key) and no associated data.
    fn legacy_encrypt(key_str: &str, plaintext: &str) -> String {
        use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
        use base64ct::{Base64Url, Encoding};
        use sha2::{Digest, Sha256};

        let cipher = aes_gcm::Aes256Gcm::new(&Sha256::digest(key_str.as_bytes()));
        let nonce = aes_gcm::Aes256Gcm::generate_nonce(&mut OsRng);
        let mut blob = nonce.to_vec();
        blob.extend_from_slice(&cipher.encrypt(&nonce, plaintext.as_bytes()).unwrap());
        Base64Url::encode_string(&blob)
    }

    #[tokio::test]
    async fn empty_key_is_rejected() {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.path().to_str().unwrap();
        for key in ["", "   ", "\n\t"] {
            let err = StateRegistry::open_encrypted(path, key).await.unwrap_err();
            assert!(format!("{err}").contains("empty"), "{key:?}: {err}");
        }
        assert!(check_key("k").is_ok());
    }

    #[tokio::test]
    async fn swapped_ciphertext_fails_to_decrypt() {
        let tmp = NamedTempFile::new().unwrap();
        let reg = StateRegistry::open_encrypted(tmp.path().to_str().unwrap(), "s3cr3t-key")
            .await
            .unwrap();
        reg.set_config("test_api_url", &"https://test.example")
            .await
            .unwrap();
        reg.set_config("prod_api_url", &"https://prod.example")
            .await
            .unwrap();

        // Someone with write access to the file copies one value over another.
        let test_value = raw_value(&reg, "test_api_url").await;
        set_raw_value(&reg, "prod_api_url", &test_value).await;

        let err = reg.get_config::<String>("prod_api_url").await.unwrap_err();
        assert!(format!("{err}").contains("authentication failed"), "{err}");
        // The untouched key still reads.
        let v: String = reg.get_config("test_api_url").await.unwrap();
        assert_eq!(v, "https://test.example");
    }

    #[tokio::test]
    async fn wrong_key_fails_to_decrypt() {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.path().to_str().unwrap();
        let reg = StateRegistry::open_encrypted(path, "right").await.unwrap();
        reg.set_config("k", &1u8).await.unwrap();

        let other = StateRegistry::open_encrypted(path, "wrong").await.unwrap();
        assert!(other.get_config::<u8>("k").await.is_err());
    }

    #[tokio::test]
    async fn salt_is_random_per_file_and_stable_across_opens() {
        async fn salt(reg: &StateRegistry) -> String {
            sqlx::query("SELECT value FROM registry_meta WHERE key = ?1")
                .bind(SALT_META_KEY)
                .fetch_one(reg.pool())
                .await
                .unwrap()
                .get("value")
        }

        let (a, b) = (NamedTempFile::new().unwrap(), NamedTempFile::new().unwrap());
        let reg_a = StateRegistry::open_encrypted(a.path().to_str().unwrap(), "same-key")
            .await
            .unwrap();
        let reg_b = StateRegistry::open_encrypted(b.path().to_str().unwrap(), "same-key")
            .await
            .unwrap();
        let salt_a = salt(&reg_a).await;
        assert_ne!(salt_a, salt(&reg_b).await, "each file gets its own salt");

        // Same key string, different salt => different key: a value moved
        // between files does not decrypt, even under the same config key.
        reg_a.set_config("k", &"v").await.unwrap();
        reg_b.set_config("k", &"other").await.unwrap();
        set_raw_value(&reg_b, "k", &raw_value(&reg_a, "k").await).await;
        assert!(reg_b.get_config::<String>("k").await.is_err());

        let again = StateRegistry::open_encrypted(a.path().to_str().unwrap(), "same-key")
            .await
            .unwrap();
        assert_eq!(salt(&again).await, salt_a);
    }

    #[tokio::test]
    async fn legacy_rows_need_and_survive_migration() {
        let tmp = NamedTempFile::new().unwrap();
        let reg = StateRegistry::open_encrypted(tmp.path().to_str().unwrap(), "old-key")
            .await
            .unwrap();

        // Rows as the old scheme left them, one written with another key, one
        // plain-text row, and one current row.
        reg.set_config("legacy_a", &0u8).await.unwrap();
        reg.set_config("legacy_b", &0u8).await.unwrap();
        reg.set_config("foreign", &0u8).await.unwrap();
        reg.set_config("plain", &0u8).await.unwrap();
        reg.set_config("current", &"now").await.unwrap();
        set_raw_value(&reg, "legacy_a", &legacy_encrypt("old-key", "\"alpha\"")).await;
        set_raw_value(&reg, "legacy_b", &legacy_encrypt("old-key", "42")).await;
        set_raw_value(&reg, "foreign", &legacy_encrypt("another-key", "1")).await;
        set_raw_value(&reg, "plain", "\"plain text\"").await;
        let current_before = raw_value(&reg, "current").await;

        // Not read transparently: a clear error that names the way out.
        let err = reg.get_config::<String>("legacy_a").await.unwrap_err();
        assert!(
            format!("{err}").contains("migrate_legacy_encryption"),
            "{err}"
        );

        let report = reg.migrate_legacy_encryption().await.unwrap();
        assert_eq!(report.migrated, 2);
        assert_eq!(
            report.skipped,
            vec!["foreign".to_string(), "plain".to_string()]
        );

        assert_eq!(reg.get_config::<String>("legacy_a").await.unwrap(), "alpha");
        assert_eq!(reg.get_config::<u32>("legacy_b").await.unwrap(), 42);
        assert!(raw_value(&reg, "legacy_a").await.starts_with(V2_PREFIX));
        assert_eq!(raw_value(&reg, "current").await, current_before);
        assert!(reg.get_config::<u8>("foreign").await.is_err());

        // Idempotent.
        let report = reg.migrate_legacy_encryption().await.unwrap();
        assert_eq!(report.migrated, 0);

        // A plain registry cannot migrate.
        let plain = StateRegistry::in_memory().await.unwrap();
        assert!(plain.migrate_legacy_encryption().await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn new_encrypted_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("registry.db");
        let _reg = StateRegistry::open_encrypted(path.to_str().unwrap(), "key")
            .await
            .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // `key_from_env` reads process-wide state, so every case lives in this one
    // test; nothing else in the crate touches the variable.
    #[test]
    fn key_from_env_rejects_missing_and_empty() {
        std::env::remove_var("OXIDE_REGISTRY_KEY");
        assert!(StateRegistry::key_from_env().is_err());

        std::env::set_var("OXIDE_REGISTRY_KEY", "");
        let err = StateRegistry::key_from_env().unwrap_err();
        assert!(format!("{err}").contains("empty"), "{err}");

        std::env::set_var("OXIDE_REGISTRY_KEY", "  ");
        assert!(StateRegistry::key_from_env().is_err());

        std::env::set_var("OXIDE_REGISTRY_KEY", "real-key");
        assert_eq!(StateRegistry::key_from_env().unwrap(), "real-key");
        std::env::remove_var("OXIDE_REGISTRY_KEY");
    }
}

impl std::fmt::Debug for StateRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateRegistry").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_meta(id: &str) -> ModuleMetadata {
        ModuleMetadata {
            id: id.into(),
            name: format!("Module {id}"),
            version: "0.1.0".into(),
            kind: ModuleKind::Native,
            description: Some("test module".into()),
        }
    }

    #[tokio::test]
    async fn in_memory_registry_runs_migrations() {
        let reg = StateRegistry::in_memory().await.unwrap();
        // After migration the tables should exist and be empty.
        assert!(reg.list_modules().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upsert_and_get_module() {
        let reg = StateRegistry::in_memory().await.unwrap();
        let meta = sample_meta("mirror");
        reg.upsert_module(&meta, ModuleState::Loaded).await.unwrap();

        let rec = reg.get_module("mirror").await.unwrap().expect("record");
        assert_eq!(rec.id, "mirror");
        assert_eq!(rec.kind, ModuleKind::Native);
        assert_eq!(rec.state, ModuleState::Loaded);

        // Upsert promotes state.
        reg.upsert_module(&meta, ModuleState::Running)
            .await
            .unwrap();
        let rec = reg.get_module("mirror").await.unwrap().expect("record");
        assert_eq!(rec.state, ModuleState::Running);
    }

    #[tokio::test]
    async fn set_module_state_updates_only_state() {
        let reg = StateRegistry::in_memory().await.unwrap();
        let meta = sample_meta("compress");
        reg.upsert_module(&meta, ModuleState::Loaded).await.unwrap();

        reg.set_module_state("compress", ModuleState::Running)
            .await
            .unwrap();
        let rec = reg.get_module("compress").await.unwrap().unwrap();
        assert_eq!(rec.state, ModuleState::Running);
        assert_eq!(rec.name, meta.name);
    }

    #[tokio::test]
    async fn set_module_state_unknown_errors() {
        let reg = StateRegistry::in_memory().await.unwrap();
        let err = reg
            .set_module_state("missing", ModuleState::Running)
            .await
            .unwrap_err();
        assert!(matches!(err, KernelError::UnknownModule(_)));
    }

    #[tokio::test]
    async fn config_round_trip() {
        let reg = StateRegistry::in_memory().await.unwrap();
        reg.set_config("max_threads", &8u32).await.unwrap();
        let val: u32 = reg.get_config("max_threads").await.unwrap();
        assert_eq!(val, 8);

        // Overwrite.
        reg.set_config("max_threads", &16u32).await.unwrap();
        let val: u32 = reg.get_config("max_threads").await.unwrap();
        assert_eq!(val, 16);
    }

    #[tokio::test]
    async fn config_missing_returns_not_found() {
        let reg = StateRegistry::in_memory().await.unwrap();
        let err = reg.get_config::<String>("missing").await.unwrap_err();
        assert!(matches!(err, KernelError::ConfigNotFound(_)));

        let opt: Option<String> = reg.try_get_config("missing").await.unwrap();
        assert!(opt.is_none());
    }

    #[tokio::test]
    async fn delete_config_returns_whether_removed() {
        let reg = StateRegistry::in_memory().await.unwrap();
        reg.set_config("key", &"value").await.unwrap();
        assert!(reg.delete_config("key").await.unwrap());
        assert!(!reg.delete_config("key").await.unwrap());
    }

    #[tokio::test]
    async fn config_supports_complex_types() {
        #[derive(Serialize, serde::Deserialize, PartialEq, Debug)]
        struct Endpoint {
            url: String,
            retries: u8,
        }

        let reg = StateRegistry::in_memory().await.unwrap();
        let ep = Endpoint {
            url: "https://example.com".into(),
            retries: 3,
        };
        reg.set_config("endpoint", &ep).await.unwrap();
        let round: Endpoint = reg.get_config("endpoint").await.unwrap();
        assert_eq!(round, ep);
    }
}
