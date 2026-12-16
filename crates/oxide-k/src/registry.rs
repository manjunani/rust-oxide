//! # Global State Registry
//!
//! Persistent, kernel-owned storage for module metadata and system-wide
//! configuration.
//!
//! The registry uses SQLite via `sqlx`: in memory ([`StateRegistry::in_memory`])
//! or a plain file ([`StateRegistry::connect`]). With the `encrypted` Cargo
//! feature, [`StateRegistry::open_encrypted`] encrypts configuration values,
//! module metadata and the XAI decision log.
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
//!   name, so a value copied onto another key fails to decrypt;
//! * in the `modules` table: `name`, `version`, `kind`, `state` and
//!   `description`;
//! * in the XAI decision log ([`crate::xai`], table `xai_decisions`):
//!   `action`, `rationale`, `inputs` and `output`.
//!
//! Each module and XAI column is bound to its row id and column name, so a
//! value moved to another row or column fails to decrypt.
//!
//! **Not** encrypted, readable by anyone who can read the file:
//!
//! * config **key names**, module **ids**, all `updated_at` timestamps;
//! * XAI `id`, `timestamp`, `actor` and `confidence`;
//! * module and XAI rows written as plain text before 0.4 (or through a plain
//!   [`StateRegistry::connect`]) until they are sealed. On an encrypted
//!   registry such plain values are **refused** on read (they carry no
//!   authentication, so they could be forged); run
//!   [`StateRegistry::migrate_plain_rows`] once to seal them;
//! * any other table an extension creates through [`StateRegistry::pool`].
//!
//! The plain columns are the ones looked up, filtered or ordered in SQL. For
//! whole-file protection use full-disk encryption or an encrypted volume.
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

    /// Associated data for a sealed column of a `modules` or `xai_decisions`
    /// row: `"oxide-k/registry/<domain>/v2\0" ++ row id ++ "\0" ++ column`.
    fn field_aad(domain: &str, row_id: &str, column: &str) -> Vec<u8> {
        let mut aad = format!("oxide-k/registry/{domain}/v2\0").into_bytes();
        aad.extend_from_slice(row_id.as_bytes());
        aad.push(0);
        aad.extend_from_slice(column.as_bytes());
        aad
    }

    /// Encrypt `plaintext` so that it only decrypts under `config_key`.
    fn encrypt(&self, config_key: &str, plaintext: &str) -> anyhow::Result<String> {
        self.encrypt_with_aad(&Self::aad(config_key), plaintext)
    }

    /// Encrypt `plaintext` bound to `aad`, in the `v2:` format.
    fn encrypt_with_aad(&self, aad: &[u8], plaintext: &str) -> anyhow::Result<String> {
        use aes_gcm::aead::{Aead, AeadCore, OsRng, Payload};
        use base64ct::{Base64Url, Encoding};

        let nonce = aes_gcm::Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext.as_bytes(),
                    aad,
                },
            )
            .map_err(|e| anyhow::anyhow!("encrypt: {e}"))?;

        let mut blob = nonce.to_vec();
        blob.extend_from_slice(&ciphertext);
        Ok(format!("{V2_PREFIX}{}", Base64Url::encode_string(&blob)))
    }

    /// Decrypt a `v2:` value stored under `config_key`.
    fn decrypt(&self, config_key: &str, stored: &str) -> std::result::Result<String, DecryptError> {
        self.decrypt_with_aad(&Self::aad(config_key), stored)
    }

    /// Decrypt a `v2:` value bound to `aad`.
    fn decrypt_with_aad(
        &self,
        aad: &[u8],
        stored: &str,
    ) -> std::result::Result<String, DecryptError> {
        use aes_gcm::aead::{Aead, Payload};

        let encoded = stored.strip_prefix(V2_PREFIX).ok_or(DecryptError::NotV2)?;
        let (nonce, ciphertext) = split_blob(encoded).map_err(DecryptError::Failed)?;
        let plaintext = self
            .cipher
            .decrypt(
                aes_gcm::Nonce::from_slice(&nonce),
                Payload {
                    msg: &ciphertext,
                    aad,
                },
            )
            .map_err(|_| {
                DecryptError::Failed(anyhow::anyhow!(
                    "authentication failed (wrong key, value moved from another \
                     key or row, or corrupted data)"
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

/// Result of [`StateRegistry::migrate_plain_rows`].
#[cfg(feature = "encrypted")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlainRowMigration {
    /// Number of `modules` rows in which at least one column was sealed.
    pub modules: usize,
    /// Number of `xai_decisions` rows in which at least one column was sealed.
    pub xai_decisions: usize,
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
/// Config values, module metadata and the XAI log are optionally encrypted at
/// rest with AES-256-GCM when the registry is opened via
/// [`StateRegistry::open_encrypted`] (requires the `encrypted` Cargo feature);
/// ids, key names and timestamps stay plain. See the [module docs](self).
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
        // In-memory SQLite dies with its connection: keep exactly one alive
        // forever (sqlx would otherwise reap it after idle_timeout/max_lifetime).
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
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

    /// Open or create an on-disk registry whose config values, module
    /// metadata and XAI log are encrypted.
    ///
    /// Values are AES-256-GCM ciphertext bound to their config key name (or
    /// row id and column); the key is derived from `key_str` with Argon2id
    /// and a random salt stored in the file. Config key names, module ids,
    /// XAI actors and timestamps stay plain text; see the
    /// [module docs](self) for the full list.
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

    /// Seal plain-text `modules` and `xai_decisions` columns (rows written
    /// before 0.4, or through a plain [`connect`](Self::connect)) with the
    /// current scheme. Run it once after upgrading, on a registry opened with
    /// [`open_encrypted`](Self::open_encrypted).
    ///
    /// On an encrypted registry these columns are read only in the `v2:`
    /// format; a plain value is refused because it is not authenticated.
    /// This call takes the plain values as they are now, so run it before
    /// anyone you do not trust could have written to the file: it cannot
    /// tell a genuine old row from a forged one.
    ///
    /// Columns already in the current format are left alone; the
    /// `xai_decisions` table is skipped if it does not exist. All changes
    /// happen in one transaction, and a second call changes nothing.
    ///
    /// # Errors
    ///
    /// Fails if the registry was not opened with `open_encrypted`, or on
    /// database errors.
    #[cfg(feature = "encrypted")]
    pub async fn migrate_plain_rows(&self) -> Result<PlainRowMigration> {
        if self.cipher.is_none() {
            return Err(KernelError::Other(anyhow::anyhow!(
                "migrate_plain_rows needs a registry opened with open_encrypted"
            )));
        }

        let mut report = PlainRowMigration::default();
        let mut tx = self.pool.begin().await?;

        const MODULE_COLS: [&str; 5] = ["name", "version", "kind", "state", "description"];
        const XAI_COLS: [&str; 4] = ["action", "rationale", "inputs", "output"];
        let xai_exists: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'xai_decisions'",
        )
        .fetch_optional(&mut *tx)
        .await?;

        let mut tables: Vec<(&str, &str, &[&str])> = vec![("modules", "module", &MODULE_COLS)];
        if xai_exists.is_some() {
            tables.push(("xai_decisions", "xai", &XAI_COLS));
        }

        for (table, domain, columns) in tables {
            // Table and column names are the constants above, never input.
            let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT id, {} FROM {table} ORDER BY id",
                columns.join(", ")
            )))
            .fetch_all(&mut *tx)
            .await?;
            for row in rows {
                let id: String = row.try_get("id").map_err(KernelError::Registry)?;
                let mut changed = false;
                for &column in columns {
                    let stored: Option<String> =
                        row.try_get(column).map_err(KernelError::Registry)?;
                    let Some(stored) = stored else { continue };
                    if stored.starts_with(V2_PREFIX) {
                        continue;
                    }
                    let sealed = self.seal(domain, &id, column, stored)?;
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "UPDATE {table} SET {column} = ?1 WHERE id = ?2"
                    )))
                    .bind(sealed)
                    .bind(&id)
                    .execute(&mut *tx)
                    .await?;
                    changed = true;
                }
                if changed {
                    match domain {
                        "module" => report.modules += 1,
                        _ => report.xai_decisions += 1,
                    }
                }
            }
        }
        tx.commit().await?;
        Ok(report)
    }

    /// Whether this registry encrypts at rest (opened with
    /// `open_encrypted`).
    pub fn is_encrypted(&self) -> bool {
        #[cfg(feature = "encrypted")]
        {
            self.cipher.is_some()
        }
        #[cfg(not(feature = "encrypted"))]
        {
            false
        }
    }

    /// Encrypt one column value of a `domain` table row (`"module"`,
    /// `"xai"`), bound to the row id and column name, when the registry is
    /// encrypted; otherwise return it unchanged.
    #[cfg_attr(not(feature = "encrypted"), allow(unused_variables))]
    pub(crate) fn seal(
        &self,
        domain: &str,
        row_id: &str,
        column: &str,
        plaintext: String,
    ) -> Result<String> {
        #[cfg(feature = "encrypted")]
        if let Some(cipher) = &self.cipher {
            let aad = RegistryCipher::field_aad(domain, row_id, column);
            return cipher.encrypt_with_aad(&aad, &plaintext).map_err(|e| {
                KernelError::Other(anyhow::anyhow!("{domain} {column} encrypt: {e}"))
            });
        }
        Ok(plaintext)
    }

    /// Reverse of [`Self::seal`]. On an encrypted registry a value without the
    /// `v2:` prefix is refused: it carries no authentication, so accepting it
    /// would let anyone with write access to the file forge a module state or
    /// an XAI rationale. Rows written as plain text before 0.4 (or through a
    /// plain `connect`) must be sealed once with
    /// [`migrate_plain_rows`](Self::migrate_plain_rows).
    #[cfg_attr(not(feature = "encrypted"), allow(unused_variables))]
    pub(crate) fn unseal(
        &self,
        domain: &str,
        row_id: &str,
        column: &str,
        stored: String,
    ) -> Result<String> {
        #[cfg(feature = "encrypted")]
        if let Some(cipher) = &self.cipher {
            let aad = RegistryCipher::field_aad(domain, row_id, column);
            return match cipher.decrypt_with_aad(&aad, &stored) {
                Ok(plain) => Ok(plain),
                Err(DecryptError::NotV2) => Err(KernelError::Other(anyhow::anyhow!(
                    "{domain} {column} for `{row_id}` is not in the current encrypted format \
                     (plain text, unauthenticated); call \
                     StateRegistry::migrate_plain_rows() once to seal rows written before 0.4"
                ))),
                Err(DecryptError::Failed(e)) => Err(KernelError::Other(anyhow::anyhow!(
                    "{domain} {column} decrypt for `{row_id}`: {e}"
                ))),
            };
        }
        Ok(stored)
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
        let id = metadata.id.as_str();
        let name = self.seal("module", id, "name", metadata.name.clone())?;
        let version = self.seal("module", id, "version", metadata.version.clone())?;
        let kind = self.seal("module", id, "kind", serde_json::to_string(&metadata.kind)?)?;
        let state_str = self.seal("module", id, "state", serde_json::to_string(&state)?)?;
        let description = metadata
            .description
            .clone()
            .map(|d| self.seal("module", id, "description", d))
            .transpose()?;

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
        .bind(id)
        .bind(name)
        .bind(version)
        .bind(kind)
        .bind(state_str)
        .bind(description)
        .bind(now)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Update only the state column for a given module.
    pub async fn set_module_state(&self, id: &str, state: ModuleState) -> Result<()> {
        let state_str = self.seal("module", id, "state", serde_json::to_string(&state)?)?;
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

        row.map(|r| self.row_to_module_record(r)).transpose()
    }

    /// List all module records.
    pub async fn list_modules(&self) -> Result<Vec<ModuleRecord>> {
        let rows = sqlx::query(
            "SELECT id, name, version, kind, state, description, updated_at FROM modules ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter()
            .map(|r| self.row_to_module_record(r))
            .collect()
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

    /// Decode a `modules` row, decrypting the sealed columns.
    fn row_to_module_record(&self, row: sqlx::sqlite::SqliteRow) -> Result<ModuleRecord> {
        let id: String = row.try_get("id").map_err(KernelError::Registry)?;
        let column = |name: &str| -> Result<String> {
            let stored: String = row.try_get(name).map_err(KernelError::Registry)?;
            self.unseal("module", &id, name, stored)
        };
        let kind = column("kind")?;
        let state = column("state")?;
        let name = column("name")?;
        let version = column("version")?;
        let description: Option<String> =
            row.try_get("description").map_err(KernelError::Registry)?;
        let description = description
            .map(|d| self.unseal("module", &id, "description", d))
            .transpose()?;
        let updated_at: String = row.try_get("updated_at").map_err(KernelError::Registry)?;
        let updated_at = DateTime::parse_from_rfc3339(&updated_at)
            .map_err(|e| KernelError::Other(anyhow::anyhow!("invalid updated_at: {e}")))?
            .with_timezone(&Utc);

        Ok(ModuleRecord {
            kind: serde_json::from_str(&kind)?,
            state: serde_json::from_str(&state)?,
            name,
            version,
            description,
            updated_at,
            id,
        })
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
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS registry_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    )
    .execute(pool)
    .await?;

    let mut fresh = [0u8; SALT_LEN];
    getrandom::fill(&mut fresh)
        .map_err(|e| KernelError::Other(anyhow::anyhow!("OS random source failed: {e}")))?;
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

    /// S-22: module metadata and the XAI log are encrypted at rest on an
    /// encrypted registry: the secrets are absent from the raw columns and
    /// from the database file, and read back intact.
    #[tokio::test]
    async fn module_metadata_and_xai_log_are_encrypted_at_rest() {
        use crate::xai::{Decision, DecisionLog};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reg.db");
        let path = path.to_str().unwrap();
        let meta = ModuleMetadata {
            id: "vault".into(),
            name: "Vault NAME-SECRET".into(),
            version: "9.9.9-VERSION-SECRET".into(),
            kind: ModuleKind::Native,
            description: Some("DESCRIPTION-SECRET".into()),
        };
        let decision = Decision::new("healer", "ACTION-SECRET", "RATIONALE-SECRET")
            .with_inputs(serde_json::json!({"k": "INPUTS-SECRET"}))
            .with_output(serde_json::json!({"k": "OUTPUT-SECRET"}));
        {
            let reg = StateRegistry::open_encrypted(path, "s3cr3t-key")
                .await
                .unwrap();
            assert!(reg.is_encrypted());
            reg.upsert_module(&meta, ModuleState::Loaded).await.unwrap();
            reg.set_module_state("vault", ModuleState::Running)
                .await
                .unwrap();
            let log = DecisionLog::open(&reg).await.unwrap();
            log.log(&decision).await.unwrap();

            // Raw columns are ciphertext.
            let row = sqlx::query("SELECT name, version, kind, state, description FROM modules")
                .fetch_one(reg.pool())
                .await
                .unwrap();
            for col in ["name", "version", "kind", "state", "description"] {
                let v: String = row.get(col);
                assert!(v.starts_with("v2:"), "modules.{col} is plain: {v}");
            }
            let row = sqlx::query("SELECT action, rationale, inputs, output FROM xai_decisions")
                .fetch_one(reg.pool())
                .await
                .unwrap();
            for col in ["action", "rationale", "inputs", "output"] {
                let v: String = row.get(col);
                assert!(v.starts_with("v2:"), "xai_decisions.{col} is plain: {v}");
            }
            reg.pool().close().await;
        }

        // No secret appears anywhere in the file (or a leftover journal).
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let bytes = std::fs::read(entry.unwrap().path()).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains("-SECRET"), "plain text found on disk");
        }

        // Reopened with the key, everything reads back.
        let reg = StateRegistry::open_encrypted(path, "s3cr3t-key")
            .await
            .unwrap();
        let rec = reg.get_module("vault").await.unwrap().unwrap();
        assert_eq!(rec.name, meta.name);
        assert_eq!(rec.version, meta.version);
        assert_eq!(rec.description, meta.description);
        assert_eq!(rec.state, ModuleState::Running);
        assert_eq!(reg.list_modules().await.unwrap().len(), 1);
        let log = DecisionLog::open(&reg).await.unwrap();
        let got = &log.by_actor("healer").await.unwrap()[0];
        assert_eq!(got.action, "ACTION-SECRET");
        assert_eq!(got.rationale, "RATIONALE-SECRET");
        assert_eq!(got.inputs["k"], "INPUTS-SECRET");
        assert_eq!(got.output["k"], "OUTPUT-SECRET");
        reg.pool().close().await;

        // A wrong key cannot read them.
        let wrong = StateRegistry::open_encrypted(path, "other-key")
            .await
            .unwrap();
        assert!(wrong.get_module("vault").await.is_err());
        let log = DecisionLog::open(&wrong).await.unwrap();
        assert!(log.recent(10).await.is_err());
    }

    /// A sealed column moved to another row does not decrypt.
    #[tokio::test]
    async fn sealed_module_column_is_bound_to_its_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.db");
        let reg = StateRegistry::open_encrypted(path.to_str().unwrap(), "k")
            .await
            .unwrap();
        for id in ["a", "b"] {
            let meta = ModuleMetadata {
                id: id.into(),
                name: format!("name-{id}"),
                version: "1".into(),
                kind: ModuleKind::Native,
                description: None,
            };
            reg.upsert_module(&meta, ModuleState::Loaded).await.unwrap();
        }
        sqlx::query(
            "UPDATE modules SET name = (SELECT name FROM modules WHERE id = 'a') WHERE id = 'b'",
        )
        .execute(reg.pool())
        .await
        .unwrap();
        assert!(reg.get_module("a").await.is_ok());
        assert!(reg.get_module("b").await.is_err());
    }

    /// A plain (unauthenticated) value written into a sealed column of an
    /// encrypted registry is refused, not taken as authentic.
    #[tokio::test]
    async fn forged_plain_column_is_refused() {
        use crate::xai::{Decision, DecisionLog};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.db");
        let reg = StateRegistry::open_encrypted(path.to_str().unwrap(), "k")
            .await
            .unwrap();
        let meta = ModuleMetadata {
            id: "m".into(),
            name: "m".into(),
            version: "1".into(),
            kind: ModuleKind::Native,
            description: None,
        };
        reg.upsert_module(&meta, ModuleState::Loaded).await.unwrap();
        let log = DecisionLog::open(&reg).await.unwrap();
        log.log(&Decision::new("healer", "act", "real reason"))
            .await
            .unwrap();

        sqlx::query("UPDATE modules SET state = '\"Running\"' WHERE id = 'm'")
            .execute(reg.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE xai_decisions SET rationale = 'forged reason'")
            .execute(reg.pool())
            .await
            .unwrap();

        let err = reg.get_module("m").await.unwrap_err();
        assert!(format!("{err}").contains("migrate_plain_rows"), "{err}");
        let err = log.recent(10).await.unwrap_err();
        assert!(format!("{err}").contains("not in the current"), "{err}");
    }

    /// Plain rows from before 0.4 are sealed by `migrate_plain_rows` and then
    /// read back; a second run changes nothing.
    #[tokio::test]
    async fn plain_rows_are_sealed_by_migration() {
        use crate::xai::{Decision, DecisionLog};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.db");
        let path = path.to_str().unwrap();
        let decision =
            Decision::new("healer", "heal", "old reason").with_inputs(serde_json::json!({"a": 1}));
        {
            // Written as plain text, as before 0.4.
            let plain = StateRegistry::connect(path).await.unwrap();
            let meta = ModuleMetadata {
                id: "old".into(),
                name: "Old".into(),
                version: "0.3.0".into(),
                kind: ModuleKind::Native,
                description: Some("legacy".into()),
            };
            plain
                .upsert_module(&meta, ModuleState::Running)
                .await
                .unwrap();
            let no_desc = ModuleMetadata {
                id: "nodesc".into(),
                description: None,
                ..meta
            };
            plain
                .upsert_module(&no_desc, ModuleState::Loaded)
                .await
                .unwrap();
            DecisionLog::open(&plain)
                .await
                .unwrap()
                .log(&decision)
                .await
                .unwrap();
            plain.pool().close().await;
        }

        let reg = StateRegistry::open_encrypted(path, "k").await.unwrap();
        assert!(reg.get_module("old").await.is_err());
        // Plain registries cannot migrate.
        let mem = StateRegistry::in_memory().await.unwrap();
        assert!(mem.migrate_plain_rows().await.is_err());

        let report = reg.migrate_plain_rows().await.unwrap();
        assert_eq!(
            report,
            PlainRowMigration {
                modules: 2,
                xai_decisions: 1
            }
        );

        let rec = reg.get_module("old").await.unwrap().unwrap();
        assert_eq!(rec.name, "Old");
        assert_eq!(rec.description.as_deref(), Some("legacy"));
        assert_eq!(rec.state, ModuleState::Running);
        assert_eq!(
            reg.get_module("nodesc").await.unwrap().unwrap().description,
            None
        );
        let got = DecisionLog::open(&reg)
            .await
            .unwrap()
            .recent(10)
            .await
            .unwrap();
        assert_eq!(got[0].rationale, "old reason");
        assert_eq!(got[0].inputs["a"], 1);
        let raw: String = sqlx::query_scalar("SELECT rationale FROM xai_decisions")
            .fetch_one(reg.pool())
            .await
            .unwrap();
        assert!(raw.starts_with(V2_PREFIX));

        let again = reg.migrate_plain_rows().await.unwrap();
        assert_eq!(again, PlainRowMigration::default());
    }

    /// Without an `xai_decisions` table the migration still works.
    #[tokio::test]
    async fn plain_row_migration_without_xai_table() {
        let tmp = NamedTempFile::new().unwrap();
        let reg = StateRegistry::open_encrypted(tmp.path().to_str().unwrap(), "k")
            .await
            .unwrap();
        assert_eq!(
            reg.migrate_plain_rows().await.unwrap(),
            PlainRowMigration::default()
        );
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
    async fn in_memory_pool_never_reaps_its_only_connection() {
        // An in-memory SQLite database lives only as long as its connection.
        // sqlx defaults (min 0, idle_timeout 10 min, max_lifetime 30 min)
        // would silently drop it, and with it every table and row.
        let s = StateRegistry::in_memory().await.unwrap();
        let opts = s.pool.options();
        assert_eq!(opts.get_max_connections(), 1);
        assert_eq!(opts.get_min_connections(), 1);
        assert_eq!(opts.get_idle_timeout(), None);
        assert_eq!(opts.get_max_lifetime(), None);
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
