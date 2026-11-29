//! Session Token Persistence
//!
//! **Execution Path:** Multiple backends (Secret Service, TPM, Flatpak Secret, Encrypted File)
//! **Status:** Active (v1.0.0+)
//! **Platform:** Universal (adapts to deployment)
//! **Role:** Secure storage and retrieval of Portal restore tokens
//!
//! Handles secure storage and retrieval of portal restore tokens across
//! different credential storage backends with COMPLETE implementations.
//!
//! NO STUBS - All backends fully functional for production use.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

use super::{
    credentials::{CredentialStorageMethod, detect_deployment_context},
    flatpak_secret::{FlatpakSecrets, SecretPortalMode},
    secret_service::AsyncSecretServiceClient,
    tpm_store::AsyncTpmCredentialStore,
};

/// Every name a portal restore token is stored under: The RemoteDesktop strategies share
/// `default`, the libei strategy keeps its own, and a ScreenCast alone (view-only, and wlr-direct's
/// video) keeps `screencast-only`. The NLA password lives in the same store under another key and
/// is deliberately not listed. `--clear-tokens` clears these and only these, so a name missing here
/// survives it (`screencast-only` did, and the next start restored silently, 2026-11-22).
pub const RESTORE_TOKEN_NAMES: [&str; 3] = ["default", "libei-default", "screencast-only"];

/// Token metadata for debugging and validation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenMetadata {
    /// When token was stored
    pub stored_at: String,
    /// Deployment context when stored
    pub deployment: String,
    /// Credential storage method used
    pub storage_method: String,
    /// Encryption type
    pub encryption: String,
}

/// Token Manager handles secure storage of session restore tokens
///
/// PRODUCTION-READY implementations for all backends:
/// - Flatpak Secret Manager (Secret Service or encrypted file)
/// - TPM 2.0 via systemd-creds (hardware-bound)
/// - Secret Service (GNOME Keyring, KWallet, KeePassXC)
/// - Encrypted File (machine-bound AES-256-GCM)
pub struct Tokens {
    storage_method: CredentialStorageMethod,
    storage_path: PathBuf,
    secret_service: Option<AsyncSecretServiceClient>,
    flatpak_manager: Option<FlatpakSecrets>,
    tpm_store: Option<AsyncTpmCredentialStore>,
}

impl Tokens {
    pub async fn new(method: CredentialStorageMethod) -> Result<Self> {
        Self::with_secret_portal(method, SecretPortalMode::Auto).await
    }

    /// Like [`Tokens::new`], with the configured use of the Flatpak's Secret portal.
    pub async fn with_secret_portal(
        method: CredentialStorageMethod,
        secret_portal: SecretPortalMode,
    ) -> Result<Self> {
        info!("Initializing Tokens with method: {}", method);

        let storage_path = if Path::new("/.flatpak-info").exists() {
            let home = std::env::var("HOME").context("HOME not set")?;
            let xdg_data =
                std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));

            PathBuf::from(xdg_data)
                .join("lamco-rdp-server")
                .join("sessions")
        } else {
            dirs::data_local_dir()
                .unwrap_or_else(|| {
                    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".to_string()))
                        .join(".local/share")
                })
                .join("lamco-rdp-server")
                .join("sessions")
        };

        fs::create_dir_all(&storage_path).context("Failed to create session storage directory")?;

        debug!("Token storage path: {:?}", storage_path);

        let secret_service = match method {
            CredentialStorageMethod::GnomeKeyring
            | CredentialStorageMethod::KWallet
            | CredentialStorageMethod::KeePassXC => {
                match AsyncSecretServiceClient::connect().await {
                    Ok(client) => {
                        info!("{} client initialized successfully", method);
                        Some(client)
                    }
                    Err(e) => {
                        warn!("Failed to initialize Secret Service for {}: {}", method, e);
                        warn!("Falling back to encrypted file storage");
                        None
                    }
                }
            }
            _ => None,
        };

        let flatpak_manager = match method {
            CredentialStorageMethod::FlatpakSecretPortal => {
                match FlatpakSecrets::new(secret_portal).await {
                    Ok(manager) => {
                        info!("Flatpak secret manager initialized");
                        Some(manager)
                    }
                    Err(e) => {
                        warn!("Failed to initialize Flatpak secret manager: {}", e);
                        warn!("Falling back to encrypted file storage");
                        None
                    }
                }
            }
            _ => None,
        };

        let tpm_store = match method {
            CredentialStorageMethod::Tpm2 => match AsyncTpmCredentialStore::new().await {
                Ok(store) => {
                    info!("TPM 2.0 credential store initialized");
                    Some(store)
                }
                Err(e) => {
                    warn!("Failed to initialize TPM 2.0 store: {}", e);
                    warn!("Falling back to encrypted file storage");
                    None
                }
            },
            _ => None,
        };

        // The Secret portal's secret can arrive after startup, once the keyring is unlocked. Tokens
        // saved until then use the machine key; re-encrypt them with the portal's key when it comes.
        if let Some(portal) = flatpak_manager
            .as_ref()
            .and_then(FlatpakSecrets::pending_portal_secret)
        {
            let dir = storage_path.clone();
            tokio::spawn(async move {
                let Some(key) = portal.wait_for_key().await else {
                    return;
                };
                info!("The keyring was unlocked: restore tokens now use the Secret portal's key");
                rekey_token_files(&dir, &key);
            });
        }

        Ok(Self {
            storage_method: method,
            storage_path,
            secret_service,
            flatpak_manager,
            tpm_store,
        })
    }

    pub async fn save_token(&self, session_id: &str, token: &str) -> Result<()> {
        info!(
            "Saving restore token for session: {} (method: {})",
            session_id, self.storage_method
        );

        let key = format!("lamco-rdp-session-{session_id}");
        let token_zeroized = Zeroizing::new(token.to_string());

        match self.storage_method {
            CredentialStorageMethod::GnomeKeyring
            | CredentialStorageMethod::KWallet
            | CredentialStorageMethod::KeePassXC => {
                if let Some(ref client) = self.secret_service {
                    let attrs = vec![
                        ("application".to_string(), "lamco-rdp-server".to_string()),
                        ("session_id".to_string(), session_id.to_string()),
                        ("type".to_string(), "portal-restore-token".to_string()),
                    ];

                    match client
                        .store_secret(key, token_zeroized.to_string(), attrs)
                        .await
                    {
                        Ok(()) => info!("Token stored in {} successfully", self.storage_method),
                        Err(e) if crate::session::secret_service::is_locked_error(&e) => {
                            info!(
                                "{} is locked; storing the restore token in the encrypted file",
                                self.storage_method
                            );
                            self.save_token_to_file(session_id, &token_zeroized).await?;
                        }
                        Err(e) => {
                            // A locked keyring can't be written without a prompt nobody
                            // answers. The encrypted file is the fallback load_token reads.
                            warn!(
                                "Couldn't store the token in {}: {e:#}; using the encrypted file",
                                self.storage_method
                            );
                            self.save_token_to_file(session_id, &token_zeroized).await?;
                        }
                    }
                } else {
                    // Fallback to file
                    warn!("Secret Service client not initialized, using encrypted file");
                    self.save_token_to_file(session_id, &token_zeroized).await?;
                }
            }

            CredentialStorageMethod::FlatpakSecretPortal => {
                if let Some(ref manager) = self.flatpak_manager {
                    let stored = manager
                        .store_secret(
                            &key,
                            &token_zeroized,
                            &[("session_id", session_id), ("type", "portal-restore-token")],
                        )
                        .await
                        .context("Failed to store via Flatpak manager")?;

                    if stored {
                        info!("Token stored via Flatpak Secret Service");
                    } else {
                        // Fallback to file
                        self.save_token_to_file(session_id, &token_zeroized).await?;
                    }
                } else {
                    // Fallback to file
                    warn!("Flatpak manager not initialized, using encrypted file");
                    self.save_token_to_file(session_id, &token_zeroized).await?;
                }
            }

            CredentialStorageMethod::Tpm2 => {
                if let Some(ref store) = self.tpm_store {
                    store
                        .store(key, token_zeroized.as_bytes().to_vec())
                        .await
                        .context("Failed to store token in TPM")?;

                    info!("Token stored in TPM 2.0 bound storage successfully");
                } else {
                    // Fallback to file
                    warn!("TPM store not initialized, using encrypted file");
                    self.save_token_to_file(session_id, &token_zeroized).await?;
                }
            }

            CredentialStorageMethod::EncryptedFile => {
                self.save_token_to_file(session_id, &token_zeroized).await?;
            }

            CredentialStorageMethod::None => {
                return Err(anyhow!("No credential storage method configured"));
            }
        }

        self.save_token_metadata(session_id).await?;

        info!("Restore token saved successfully");
        Ok(())
    }

    pub async fn load_token(&self, session_id: &str) -> Result<Option<String>> {
        debug!(
            "Loading restore token for session: {} (method: {})",
            session_id, self.storage_method
        );

        let key = format!("lamco-rdp-session-{session_id}");

        let token = match self.storage_method {
            CredentialStorageMethod::GnomeKeyring
            | CredentialStorageMethod::KWallet
            | CredentialStorageMethod::KeePassXC => {
                if let Some(ref client) = self.secret_service {
                    match client.lookup_secret(key).await {
                        Ok(token) => {
                            info!("Token loaded from {} successfully", self.storage_method);
                            Some(token)
                        }
                        Err(e) if Self::is_not_found_error(&e) => {
                            // A token saved while the keyring was locked is in the file.
                            debug!("Token not found in Secret Service, checking the file");
                            self.load_token_from_file(session_id).await?
                        }
                        Err(e) if crate::session::secret_service::is_locked_error(&e) => {
                            info!(
                                "{} is locked; reading the restore token from the encrypted file",
                                self.storage_method
                            );
                            self.load_token_from_file(session_id).await?
                        }
                        Err(e) => {
                            warn!("Error loading from Secret Service: {}", e);
                            // Try file fallback
                            self.load_token_from_file(session_id).await?
                        }
                    }
                } else {
                    // Fallback to file
                    self.load_token_from_file(session_id).await?
                }
            }

            CredentialStorageMethod::FlatpakSecretPortal => {
                if let Some(ref manager) = self.flatpak_manager {
                    match manager.retrieve_secret(&key).await {
                        Ok(Some(token)) => {
                            info!("Token loaded from Flatpak Secret Service");
                            Some(token)
                        }
                        Ok(None) => {
                            // Fallback to file
                            self.load_token_from_file(session_id).await?
                        }
                        Err(e) => {
                            warn!("Error loading from Flatpak manager: {}", e);
                            self.load_token_from_file(session_id).await?
                        }
                    }
                } else {
                    self.load_token_from_file(session_id).await?
                }
            }

            CredentialStorageMethod::Tpm2 => {
                if let Some(ref store) = self.tpm_store {
                    match store.load(key).await {
                        Ok(bytes) => {
                            let token = String::from_utf8(bytes)
                                .context("TPM credential contains invalid UTF-8")?;
                            info!("Token loaded from TPM 2.0 storage successfully");
                            Some(token)
                        }
                        Err(e) if Self::is_not_found_error(&e) => {
                            debug!("Token not found in TPM storage");
                            None
                        }
                        Err(e) => {
                            warn!("Error loading from TPM: {}", e);
                            // Try file fallback
                            self.load_token_from_file(session_id).await?
                        }
                    }
                } else {
                    self.load_token_from_file(session_id).await?
                }
            }

            CredentialStorageMethod::EncryptedFile => self.load_token_from_file(session_id).await?,

            CredentialStorageMethod::None => None,
        };

        if token.is_some() {
            info!("Restore token loaded successfully");
        } else {
            debug!("No restore token found for session: {}", session_id);
        }

        Ok(token)
    }

    pub async fn delete_token(&self, session_id: &str) -> Result<()> {
        info!("Deleting restore token for session: {}", session_id);

        let key = format!("lamco-rdp-session-{session_id}");

        match self.storage_method {
            CredentialStorageMethod::GnomeKeyring
            | CredentialStorageMethod::KWallet
            | CredentialStorageMethod::KeePassXC => {
                // The file copy goes first, so a keyring that can't be reached (locked,
                // or timed out) doesn't leave a token behind that load_token still finds.
                self.delete_token_file(session_id)?;
                if let Some(ref client) = self.secret_service {
                    client
                        .delete_secret(key)
                        .await
                        .context("Failed to delete from Secret Service")?;
                }
            }

            CredentialStorageMethod::FlatpakSecretPortal => {
                if let Some(ref manager) = self.flatpak_manager {
                    manager
                        .delete_secret(&key)
                        .await
                        .context("Failed to delete from Flatpak manager")?;
                }
                // Also delete file backup if exists
                self.delete_token_file(session_id)?;
            }

            CredentialStorageMethod::Tpm2 => {
                if let Some(ref store) = self.tpm_store {
                    store
                        .delete(key)
                        .await
                        .context("Failed to delete from TPM")?;
                }
                // Also delete file backup if exists
                self.delete_token_file(session_id)?;
            }

            CredentialStorageMethod::EncryptedFile => {
                self.delete_token_file(session_id)?;
            }

            CredentialStorageMethod::None => {
                warn!("No storage method configured");
            }
        }

        info!("Restore token deleted successfully");
        Ok(())
    }

    /// Names from [`RESTORE_TOKEN_NAMES`] whose token is in the encrypted file, which holds it whenever the
    /// configured store couldn't (a locked keyring among them).
    pub fn restore_tokens_in_file(&self) -> Vec<&'static str> {
        RESTORE_TOKEN_NAMES
            .into_iter()
            .filter(|name| self.storage_path.join(format!("{name}.token")).exists())
            .collect()
    }

    /// Names from [`RESTORE_TOKEN_NAMES`] that currently hold a token.
    pub async fn stored_restore_tokens(&self) -> Result<Vec<&'static str>> {
        let mut stored = Vec::new();
        for name in RESTORE_TOKEN_NAMES {
            if self.load_token(name).await?.is_some() {
                stored.push(name);
            }
        }
        Ok(stored)
    }

    /// Deletes every stored portal restore token and returns the names removed.
    pub async fn clear_restore_tokens(&self) -> Result<Vec<&'static str>> {
        let stored = self.stored_restore_tokens().await?;
        for name in &stored {
            self.delete_token(name).await?;
        }
        Ok(stored)
    }

    async fn save_token_to_file(&self, session_id: &str, token: &str) -> Result<()> {
        let encrypted = self.encrypt_token(token)?;
        let path = self.storage_path.join(format!("{session_id}.token"));
        write_token_file(&path, &encrypted)?;
        debug!("Token written to encrypted file: {:?}", path);
        Ok(())
    }

    async fn load_token_from_file(&self, session_id: &str) -> Result<Option<String>> {
        let path = self.storage_path.join(format!("{session_id}.token"));

        if !path.exists() {
            debug!("Token file does not exist: {:?}", path);
            return Ok(None);
        }

        let encrypted = fs::read(&path).context("Failed to read token file")?;
        // A file this start can't decrypt is a missing token, not a failure. The usual cause: an earlier start
        // had the Secret portal's key (the keyring was unlocked) and wrote the file with it, and this start
        // doesn't (the keyring is locked, as automatic login leaves it), so only the machine key is at hand.
        // The file stays: a later start with the portal key reads it, and a new grant replaces it. This was
        // fatal, and the Flatpak didn't start at all (RHEL 10, 2026-11-20).
        let (token, rekey) = match self.decrypt_token(&encrypted) {
            Ok(decrypted) => decrypted,
            Err(e) => {
                warn!(
                    "The stored restore token can't be decrypted this start ({e:#}). It was probably \
                     written with the Secret portal's key while the keyring was unlocked, and the keyring is \
                     locked now. Continuing without it, so the desktop asks for screen-sharing permission again."
                );
                return Ok(None);
            }
        };

        debug!("Token loaded from file: {:?}", path);
        if rekey {
            info!("Re-encrypting the stored restore token with the Secret portal's key");
            if let Err(e) = self.save_token_to_file(session_id, &token).await {
                warn!("Couldn't re-encrypt the stored restore token: {e:#}");
            }
        }
        Ok(Some(token))
    }

    fn delete_token_file(&self, session_id: &str) -> Result<()> {
        let path = self.storage_path.join(format!("{session_id}.token"));
        if path.exists() {
            fs::remove_file(&path).context("Failed to delete token file")?;
        }

        let metadata_path = self.storage_path.join(format!("{session_id}.json"));
        if metadata_path.exists() {
            fs::remove_file(&metadata_path).context("Failed to delete metadata file")?;
        }

        Ok(())
    }

    fn encrypt_token(&self, token: &str) -> Result<Vec<u8>> {
        let result = seal(&self.file_key()?, token.as_bytes())?;
        debug!("Token encrypted ({} bytes)", result.len());
        Ok(result)
    }

    /// The key token files are encrypted with.
    ///
    /// In the Flatpak, with the Secret portal, a key derived from the portal's per-app secret, which the
    /// desktop's keyring holds. Otherwise a key derived from /etc/machine-id. That file is world-readable,
    /// so the machine key only protects a token file copied off the machine without it: against a local
    /// process the protection is the file's 0600 mode. That's why the file is the last resort after TPM 2.0,
    /// the Secret Service and the Secret portal.
    fn file_key(&self) -> Result<[u8; 32]> {
        match self
            .flatpak_manager
            .as_ref()
            .and_then(FlatpakSecrets::portal_derived_key)
        {
            Some(key) => Ok(key),
            None => derive_machine_key(),
        }
    }

    /// Decrypts a token file. Returns the token and whether it was encrypted with the machine key while a
    /// portal key is now in use, so the caller re-encrypts it with the portal key.
    fn decrypt_token(&self, data: &[u8]) -> Result<(String, bool)> {
        let decrypt = |key_bytes: &[u8; 32]| open(key_bytes, data);

        let key_bytes = self.file_key()?;
        let (plaintext, rekey) = match decrypt(&key_bytes) {
            Ok(plaintext) => (plaintext, false),
            Err(e) => {
                // A file written before the portal key was in use (an earlier release, or a desktop whose
                // keyring had no Secret portal then) is still readable with the machine key.
                let machine_key = derive_machine_key()?;
                if machine_key == key_bytes {
                    return Err(e);
                }
                (decrypt(&machine_key)?, true)
            }
        };

        let token = String::from_utf8(plaintext).context("Token contains invalid UTF-8")?;
        Ok((token, rekey))
    }

    async fn save_token_metadata(&self, session_id: &str) -> Result<()> {
        let metadata = TokenMetadata {
            stored_at: chrono::Utc::now().to_rfc3339(),
            deployment: format!("{:?}", detect_deployment_context()),
            storage_method: format!("{}", self.storage_method),
            encryption: match self.storage_method {
                CredentialStorageMethod::Tpm2 => "TPM-Bound".to_string(),
                CredentialStorageMethod::FlatpakSecretPortal => "Host Keyring".to_string(),
                CredentialStorageMethod::GnomeKeyring
                | CredentialStorageMethod::KWallet
                | CredentialStorageMethod::KeePassXC => {
                    "AES-256-GCM (via Secret Service)".to_string()
                }
                CredentialStorageMethod::EncryptedFile => "AES-256-GCM (machine-bound)".to_string(),
                CredentialStorageMethod::None => "None".to_string(),
            },
        };

        let path = self.storage_path.join(format!("{session_id}.json"));
        let json = serde_json::to_string_pretty(&metadata)?;

        fs::write(&path, json).context("Failed to write metadata")?;

        debug!("Token metadata saved: {:?}", path);
        Ok(())
    }

    fn is_not_found_error(error: &anyhow::Error) -> bool {
        let error_str = error.to_string().to_lowercase();
        error_str.contains("not found")
            || error_str.contains("does not exist")
            || error_str.contains("no such")
    }
}

/// AES-256-GCM with a random nonce, stored in front of the ciphertext.
fn seal(key: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>> {
    use aes_gcm::{
        Aes256Gcm, Key, Nonce,
        aead::{Aead, KeyInit, OsRng, rand_core::RngCore},
    };

    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut nonce_bytes);
    let ciphertext = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key))
        .encrypt(Nonce::from_slice(&nonce_bytes), plaintext)
        .map_err(|e| anyhow!("Encryption failed: {e}"))?;
    let mut result = nonce_bytes.to_vec();
    result.extend(ciphertext);
    Ok(result)
}

/// Reverses [`seal`].
fn open(key: &[u8; 32], data: &[u8]) -> Result<Vec<u8>> {
    use aes_gcm::{
        Aes256Gcm, Key, Nonce,
        aead::{Aead, KeyInit},
    };

    if data.len() < 12 {
        return Err(anyhow!("Invalid encrypted data (too short)"));
    }
    Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key))
        .decrypt(Nonce::from_slice(&data[..12]), &data[12..])
        .map_err(|e| anyhow!("Decryption failed: {e}"))
}

fn write_token_file(path: &Path, encrypted: &[u8]) -> Result<()> {
    fs::write(path, encrypted).context("Failed to write token file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .context("Failed to set file permissions")?;
    }
    Ok(())
}

/// Re-encrypts with `portal_key` every token file in `dir` that the machine key opens. Files
/// already under the portal key (or unreadable) are left alone. A save racing this can leave a
/// file under the machine key; the next load reads it with the machine key and re-encrypts it.
fn rekey_token_files(dir: &Path, portal_key: &[u8; 32]) {
    let machine_key = match derive_machine_key() {
        Ok(key) => key,
        Err(e) => {
            warn!("Couldn't derive the machine key to re-encrypt restore tokens: {e:#}");
            return;
        }
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.extension().is_none_or(|ext| ext != "token") {
            continue;
        }
        let Ok(data) = fs::read(&path) else {
            continue;
        };
        let Ok(token) = open(&machine_key, &data) else {
            continue;
        };
        match seal(portal_key, &token).and_then(|sealed| write_token_file(&path, &sealed)) {
            Ok(()) => debug!("Re-encrypted {:?} with the Secret portal's key", path),
            Err(e) => warn!("Couldn't re-encrypt {:?}: {e:#}", path),
        }
    }
}

/// Derive a machine-specific encryption key with comprehensive fallback chain
///
/// Priority:
/// 1. /etc/machine-id (stable, unique per machine)
/// 2. /var/lib/dbus/machine-id (alternate location)
/// 3. hostname (weaker but functional)
/// 4. static salt (weakest - tokens still encrypted but not machine-bound)
fn derive_machine_key() -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();

    // Try machine-id (stable across reboots, unique per machine)
    if let Ok(machine_id) = fs::read_to_string("/etc/machine-id") {
        hasher.update(machine_id.trim().as_bytes());
        debug!("Using /etc/machine-id for key derivation");
    } else if let Ok(machine_id) = fs::read_to_string("/var/lib/dbus/machine-id") {
        // Fallback location on some systems
        hasher.update(machine_id.trim().as_bytes());
        debug!("Using /var/lib/dbus/machine-id for key derivation");
    } else if let Ok(hostname) = hostname::get() {
        // Weaker binding but still useful
        warn!("No machine-id found, using hostname for key derivation");
        warn!("This provides weaker security - tokens not uniquely machine-bound");
        hasher.update(hostname.to_string_lossy().as_bytes());
    } else {
        // Absolute worst case: static salt only
        warn!("No machine-id or hostname available");
        warn!("Using static salt for key derivation - WEAKEST SECURITY");
        warn!("Tokens will be encrypted but NOT machine-bound");
        warn!("Consider setting hostname or creating /etc/machine-id");
        hasher.update(b"lamco-rdp-server-static-fallback-key");
    }

    // Application-specific salt (always present)
    hasher.update(b"lamco-rdp-server-token-encryption-v1");

    let result = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&result);

    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_token_manager_creation() {
        let manager = Tokens::new(CredentialStorageMethod::EncryptedFile)
            .await
            .expect("Tokens creation failed");

        assert_eq!(
            manager.storage_method,
            CredentialStorageMethod::EncryptedFile
        );
        assert!(manager.storage_path.exists());
    }

    #[tokio::test]
    async fn test_token_save_load_roundtrip() {
        let manager = Tokens::new(CredentialStorageMethod::EncryptedFile)
            .await
            .expect("Tokens creation failed");

        let test_token = "test-restore-token-12345-abcdef";
        let session_id = "test-session";

        // Save token
        manager
            .save_token(session_id, test_token)
            .await
            .expect("Failed to save token");

        // Load token
        let loaded = manager
            .load_token(session_id)
            .await
            .expect("Failed to load token");

        assert_eq!(loaded, Some(test_token.to_string()));

        // Cleanup
        manager.delete_token(session_id).await.ok();
    }

    #[tokio::test]
    async fn test_token_not_found() {
        let manager = Tokens::new(CredentialStorageMethod::EncryptedFile)
            .await
            .expect("Tokens creation failed");

        let loaded = manager
            .load_token("nonexistent-session")
            .await
            .expect("Failed to query token");

        assert_eq!(loaded, None);
    }

    #[test]
    fn test_encryption_roundtrip() {
        let manager = Tokens {
            storage_method: CredentialStorageMethod::EncryptedFile,
            storage_path: PathBuf::from("/tmp"),
            secret_service: None,
            flatpak_manager: None,
            tpm_store: None,
        };

        let original = "my-secret-token";
        let encrypted = manager.encrypt_token(original).expect("Encryption failed");
        let (decrypted, rekey) = manager
            .decrypt_token(&encrypted)
            .expect("Decryption failed");

        assert_eq!(original, decrypted);
        assert!(!rekey);
    }

    /// The keyring unlocked after startup: a token saved while the secret was still on its way is
    /// under the machine key, the key in use switches when the secret arrives, and the re-key puts
    /// the file under the portal's key.
    #[tokio::test]
    async fn a_late_portal_secret_rekeys_the_stored_token() {
        let dir = std::env::temp_dir().join(format!("lamco-token-late-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let (secrets, portal) = FlatpakSecrets::with_pending_portal();
        let tokens = Tokens {
            storage_method: CredentialStorageMethod::FlatpakSecretPortal,
            storage_path: dir.clone(),
            secret_service: None,
            flatpak_manager: Some(secrets),
            tpm_store: None,
        };

        tokens
            .save_token_to_file("default", "early-token")
            .await
            .expect("save");
        let path = dir.join("default.token");
        let machine = derive_machine_key().expect("machine key");
        assert!(open(&machine, &std::fs::read(&path).expect("read")).is_ok());

        FlatpakSecrets::deliver(&portal, vec![9u8; 64]);
        let key = portal.wait_for_key().await.expect("key");
        assert_eq!(tokens.file_key().expect("file key"), key);
        rekey_token_files(&dir, &key);

        let data = std::fs::read(&path).expect("read");
        assert!(open(&machine, &data).is_err());
        assert_eq!(
            open(&key, &data).expect("portal key opens it"),
            b"early-token"
        );
        assert_eq!(
            tokens.load_token_from_file("default").await.expect("load"),
            Some("early-token".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A start whose keyring is locked has only the machine key. A token an earlier start wrote with
    /// the Secret portal's key must then read as no token, never as an error: the error stopped the
    /// Flatpak from starting.
    #[tokio::test]
    async fn a_portal_key_file_without_the_portal_is_no_token() {
        let dir = std::env::temp_dir().join(format!("lamco-token-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let unlocked = Tokens {
            storage_method: CredentialStorageMethod::FlatpakSecretPortal,
            storage_path: dir.clone(),
            secret_service: None,
            flatpak_manager: Some(FlatpakSecrets::with_portal_secret(vec![7u8; 64])),
            tpm_store: None,
        };
        let locked = Tokens {
            storage_method: CredentialStorageMethod::EncryptedFile,
            storage_path: dir.clone(),
            secret_service: None,
            flatpak_manager: None,
            tpm_store: None,
        };

        unlocked
            .save_token_to_file("default", "portal-token")
            .await
            .expect("save");
        assert_eq!(
            locked
                .load_token_from_file("default")
                .await
                .expect("no error"),
            None
        );
        // The file is kept for a start that has the portal key again.
        assert_eq!(
            unlocked
                .load_token_from_file("default")
                .await
                .expect("load"),
            Some("portal-token".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_machine_key_file_is_rekeyed_under_the_portal_key() {
        let machine = Tokens {
            storage_method: CredentialStorageMethod::EncryptedFile,
            storage_path: PathBuf::from("/tmp"),
            secret_service: None,
            flatpak_manager: None,
            tpm_store: None,
        };
        let portal = Tokens {
            storage_method: CredentialStorageMethod::FlatpakSecretPortal,
            storage_path: PathBuf::from("/tmp"),
            secret_service: None,
            flatpak_manager: Some(FlatpakSecrets::with_portal_secret(vec![7u8; 64])),
            tpm_store: None,
        };

        // A file from before the portal key: readable, and marked for re-encryption.
        let old = machine
            .encrypt_token("old-token")
            .expect("Encryption failed");
        let (token, rekey) = portal.decrypt_token(&old).expect("Decryption failed");
        assert_eq!(token, "old-token");
        assert!(rekey);

        // A file written under the portal key: the machine key alone can't read it.
        // (Loading such a file without the portal key gives no token rather than an error:
        // a_portal_key_file_without_the_portal_is_no_token below.)
        let new = portal
            .encrypt_token("new-token")
            .expect("Encryption failed");
        assert_eq!(
            portal.decrypt_token(&new).expect("Decryption failed"),
            ("new-token".to_string(), false)
        );
        assert!(machine.decrypt_token(&new).is_err());
    }

    #[test]
    fn test_machine_key_derivation() {
        // Should not panic even if machine-id is missing
        let key1 = derive_machine_key().expect("Failed to derive key");
        let key2 = derive_machine_key().expect("Failed to derive key");

        // Key should be deterministic
        assert_eq!(key1, key2);
        assert_eq!(key1.len(), 32);
    }

    #[tokio::test]
    #[ignore = "Requires Secret Service running"]
    async fn test_secret_service_backend() {
        let manager = Tokens::new(CredentialStorageMethod::GnomeKeyring)
            .await
            .expect("Failed to create manager");

        let test_token = "secret-service-test-token";
        let session_id = "test-ss-session";

        // Save
        manager
            .save_token(session_id, test_token)
            .await
            .expect("Save failed");

        // Load
        let loaded = manager.load_token(session_id).await.expect("Load failed");
        assert_eq!(loaded, Some(test_token.to_string()));

        // Delete
        manager
            .delete_token(session_id)
            .await
            .expect("Delete failed");
    }

    #[tokio::test]
    #[ignore = "Requires TPM 2.0 hardware"]
    async fn test_tpm_backend() {
        let manager = Tokens::new(CredentialStorageMethod::Tpm2)
            .await
            .expect("Failed to create manager");

        let test_token = "tpm-test-token-12345";
        let session_id = "test-tpm-session";

        // Save
        manager
            .save_token(session_id, test_token)
            .await
            .expect("Save failed");

        // Load
        let loaded = manager.load_token(session_id).await.expect("Load failed");
        assert_eq!(loaded, Some(test_token.to_string()));

        // Delete
        manager
            .delete_token(session_id)
            .await
            .expect("Delete failed");
    }
}
