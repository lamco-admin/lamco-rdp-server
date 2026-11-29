//! Flatpak Secret Storage Strategy
//!
//! **Execution Path:** Secret portal → Secret Service D-Bus → encrypted file fallback
//! **Status:** Active (v1.0.0+)
//! **Platform:** Flatpak-only
//! **Role:** Secure credential storage within sandbox constraints
//!
//! Three-level priority chain:
//! 1. Secret portal — sandbox-native, provides a master secret for HKDF key derivation
//! 2. Secret Service D-Bus — requires `--talk-name=org.freedesktop.secrets` permission
//! 3. Encrypted file — always available, uses machine-ID-derived key

use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, anyhow};
use tracing::{debug, info, warn};

use super::secret_service::AsyncSecretServiceClient;
pub use crate::config::SecretPortalMode;

/// Flatpak secret storage with three-level fallback chain
pub struct FlatpakSecrets {
    strategy: FlatpakSecretStrategy,
    /// The Secret portal request still waiting for the keyring, when the portal hadn't answered by the
    /// end of the startup wait. Dropping it stops waiting and closes the request.
    _pending_request: Option<AbortOnDrop>,
}

enum FlatpakSecretStrategy {
    /// Secret portal master secret → HKDF-SHA256 key derivation. The secret may not have arrived yet:
    /// until it does, token files use the machine key.
    PortalDerived(Arc<PortalSecret>),
    /// Using host Secret Service (via sandbox permission)
    SecretService(AsyncSecretServiceClient),
    /// Fallback: encrypted file in app data dir
    EncryptedFileFallback,
}

/// The Secret portal's per-app secret, set once when the portal answers, which can be long after
/// startup: KDE's wallet and a locked GNOME keyring answer only when the user unlocks them.
pub struct PortalSecret {
    secret: OnceLock<Vec<u8>>,
    arrived: tokio::sync::watch::Sender<bool>,
}

impl PortalSecret {
    fn new() -> Self {
        Self {
            secret: OnceLock::new(),
            arrived: tokio::sync::watch::Sender::new(false),
        }
    }

    fn set(&self, secret: Vec<u8>) {
        if self.secret.set(secret).is_ok() {
            self.arrived.send_replace(true);
        }
    }

    fn get(&self) -> Option<&[u8]> {
        self.secret.get().map(Vec::as_slice)
    }

    /// The derived key, once the secret has arrived.
    pub fn key(&self) -> Option<[u8; 32]> {
        self.get().map(FlatpakSecrets::derive_encryption_key)
    }

    /// Waits for the secret. Returns its key, or None when the request ended without one.
    pub async fn wait_for_key(&self) -> Option<[u8; 32]> {
        let mut arrived = self.arrived.subscribe();
        // An error means the sender is gone, which happens only with the FlatpakSecrets.
        arrived.wait_for(|arrived| *arrived).await.ok()?;
        self.key()
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl FlatpakSecrets {
    pub async fn new(mode: SecretPortalMode) -> Result<Self> {
        info!("Initializing Flatpak secret manager (Secret portal: {mode:?})");

        if !std::path::Path::new("/.flatpak-info").exists() {
            return Err(anyhow!("Not running in Flatpak"));
        }

        // Priority 1: Secret portal (sandbox-native, most secure). With a locked keyring the portal
        // shows an unlock dialog and answers only once the user unlocks it: GNOME on any desktop that
        // logs in automatically, and KDE's wallet (ksecretd) whenever kwallet-pam couldn't open it. A
        // server started unattended mustn't wait for that, so startup waits a few seconds, then goes on
        // with the machine key and leaves the request open. When the keyring is unlocked the portal
        // answers, the portal's key takes over, and stored tokens are re-encrypted with it.
        if mode != SecretPortalMode::Never {
            const STARTUP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
            let portal = Arc::new(PortalSecret::new());
            let mut request = tokio::spawn({
                let portal = Arc::clone(&portal);
                async move {
                    match retrieve_portal_secret().await {
                        Ok(secret) => {
                            portal.set(secret);
                            true
                        }
                        Err(e) => {
                            warn!("The Secret portal gave no secret: {e:#}");
                            false
                        }
                    }
                }
            });
            let answered = if mode == SecretPortalMode::Always {
                Some((&mut request).await)
            } else {
                tokio::time::timeout(STARTUP_WAIT, &mut request).await.ok()
            };
            match answered {
                Some(Ok(true)) => {
                    info!("Flatpak: Using Secret portal for key derivation");
                    return Ok(Self {
                        strategy: FlatpakSecretStrategy::PortalDerived(portal),
                        _pending_request: None,
                    });
                }
                Some(_) => debug!("Secret portal unavailable"),
                None => {
                    warn!(
                        "The Secret portal hasn't answered within {} s, probably because the keyring or \
                         wallet is locked and waiting for its password. Starting with the machine key; the \
                         server switches to the portal's key when the keyring is unlocked. Set \
                         security.secret_portal = \"never\" to stop asking, or \"always\" to wait at startup.",
                        STARTUP_WAIT.as_secs()
                    );
                    return Ok(Self {
                        strategy: FlatpakSecretStrategy::PortalDerived(portal),
                        _pending_request: Some(AbortOnDrop(request.abort_handle())),
                    });
                }
            }
        }

        // Priority 2: Secret Service D-Bus (may work with sandbox permission)
        match AsyncSecretServiceClient::connect().await {
            Ok(client) => {
                info!("Flatpak: Using host Secret Service");
                return Ok(Self {
                    strategy: FlatpakSecretStrategy::SecretService(client),
                    _pending_request: None,
                });
            }
            Err(e) => {
                warn!("Flatpak: Cannot access host Secret Service: {}", e);
            }
        }

        // Priority 3: Encrypted file with machine-ID key (last resort)
        info!("Flatpak: Using encrypted file storage fallback");
        Ok(Self {
            strategy: FlatpakSecretStrategy::EncryptedFileFallback,
            _pending_request: None,
        })
    }

    /// The portal secret still on its way, if the portal hadn't answered at startup.
    pub fn pending_portal_secret(&self) -> Option<Arc<PortalSecret>> {
        match &self.strategy {
            FlatpakSecretStrategy::PortalDerived(portal) if portal.get().is_none() => {
                Some(Arc::clone(portal))
            }
            _ => None,
        }
    }

    /// Derive a 256-bit encryption key from the portal master secret.
    ///
    /// Uses HKDF-SHA256 with a domain-specific info string to ensure
    /// the derived key is unique to our token encryption use case.
    #[expect(
        clippy::expect_used,
        reason = "32 bytes is always valid for HKDF-SHA256"
    )]
    fn derive_encryption_key(master_secret: &[u8]) -> [u8; 32] {
        use hkdf::Hkdf;
        use sha2::Sha256;

        let hk = Hkdf::<Sha256>::new(None, master_secret);
        let mut key = [0u8; 32];
        hk.expand(b"lamco-rdp-server-token-encryption", &mut key)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        key
    }

    #[cfg(test)]
    pub(crate) fn with_portal_secret(master_secret: Vec<u8>) -> Self {
        let portal = PortalSecret::new();
        portal.set(master_secret);
        Self {
            strategy: FlatpakSecretStrategy::PortalDerived(Arc::new(portal)),
            _pending_request: None,
        }
    }

    /// A portal strategy whose secret hasn't arrived, and the handle that delivers it.
    #[cfg(test)]
    pub(crate) fn with_pending_portal() -> (Self, Arc<PortalSecret>) {
        let portal = Arc::new(PortalSecret::new());
        (
            Self {
                strategy: FlatpakSecretStrategy::PortalDerived(Arc::clone(&portal)),
                _pending_request: None,
            },
            portal,
        )
    }

    #[cfg(test)]
    pub(crate) fn deliver(portal: &PortalSecret, master_secret: Vec<u8>) {
        portal.set(master_secret);
    }

    pub fn uses_secret_service(&self) -> bool {
        matches!(self.strategy, FlatpakSecretStrategy::SecretService(_))
    }

    pub fn uses_portal(&self) -> bool {
        matches!(self.strategy, FlatpakSecretStrategy::PortalDerived(_))
    }

    /// Store a secret
    ///
    /// Returns Ok(true) if stored via Secret Service, Ok(false) if fallback needed
    pub async fn store_secret(
        &self,
        key: &str,
        value: &str,
        attributes: &[(&str, &str)],
    ) -> Result<bool> {
        match &self.strategy {
            FlatpakSecretStrategy::PortalDerived(_) => {
                // Portal provides a master secret for local encryption, not key-value storage.
                // Caller should use encrypted file backend with our derived key.
                debug!("Flatpak: Portal-derived strategy, caller should use file backend");
                Ok(false)
            }
            FlatpakSecretStrategy::SecretService(client) => {
                let attrs: Vec<(String, String)> = attributes
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect();

                client
                    .store_secret(key.to_string(), value.to_string(), attrs)
                    .await
                    .context("Failed to store secret via Secret Service")?;

                debug!("Flatpak: Stored secret via host Secret Service");
                Ok(true)
            }
            FlatpakSecretStrategy::EncryptedFileFallback => {
                debug!("Flatpak: Secret Service unavailable, caller should use file fallback");
                Ok(false)
            }
        }
    }

    /// Retrieve a secret
    ///
    /// Returns Ok(Some(secret)) if found via Secret Service, Ok(None) if fallback needed
    pub async fn retrieve_secret(&self, key: &str) -> Result<Option<String>> {
        match &self.strategy {
            FlatpakSecretStrategy::PortalDerived(_) => {
                debug!("Flatpak: Portal-derived strategy, caller should use file backend");
                Ok(None)
            }
            FlatpakSecretStrategy::SecretService(client) => {
                match client.lookup_secret(key.to_string()).await {
                    Ok(secret) => {
                        debug!("Flatpak: Retrieved secret via host Secret Service");
                        Ok(Some(secret))
                    }
                    Err(e) if Self::is_not_found(&e) => {
                        debug!("Flatpak: Secret not found in host keyring");
                        Ok(None)
                    }
                    Err(e) => Err(e).context("Failed to retrieve secret from Secret Service"),
                }
            }
            FlatpakSecretStrategy::EncryptedFileFallback => {
                debug!("Flatpak: Secret Service unavailable, caller should use file fallback");
                Ok(None)
            }
        }
    }

    pub async fn delete_secret(&self, key: &str) -> Result<bool> {
        match &self.strategy {
            FlatpakSecretStrategy::PortalDerived(_) => {
                debug!("Flatpak: Portal-derived strategy, caller should use file backend");
                Ok(false)
            }
            FlatpakSecretStrategy::SecretService(client) => {
                client
                    .delete_secret(key.to_string())
                    .await
                    .context("Failed to delete secret from Secret Service")?;

                debug!("Flatpak: Deleted secret from host Secret Service");
                Ok(true)
            }
            FlatpakSecretStrategy::EncryptedFileFallback => {
                debug!("Flatpak: Secret Service unavailable, caller should use file fallback");
                Ok(false)
            }
        }
    }

    /// Get the portal-derived encryption key, if available.
    ///
    /// When the Secret portal is used, this returns a 256-bit key derived via
    /// HKDF-SHA256 from the portal's master secret. This key is more secure
    /// than the machine-ID-based fallback because it's sandbox-native and
    /// per-application.
    pub fn portal_derived_key(&self) -> Option<[u8; 32]> {
        match &self.strategy {
            FlatpakSecretStrategy::PortalDerived(portal) => portal.key(),
            _ => None,
        }
    }

    fn is_not_found(error: &anyhow::Error) -> bool {
        let error_str = error.to_string().to_lowercase();
        error_str.contains("not found")
            || error_str.contains("does not exist")
            || error_str.contains("no such")
    }
}

/// Asks the Secret portal for this app's secret (org.freedesktop.portal.Secret.RetrieveSecret).
///
/// The portal writes the secret to a socket we pass it and answers on a Request object. This
/// subscribes to the answer before asking, so it can't be missed, checks the answer's response code
/// (the user can dismiss the unlock dialog), and reads the socket without a blocking thread. If the
/// caller stops waiting, the request is closed, which takes the portal's dialog away.
async fn retrieve_portal_secret() -> Result<Vec<u8>> {
    use std::collections::HashMap;

    use futures_util::StreamExt;
    use tokio::io::AsyncReadExt;

    let connection = zbus::Connection::session()
        .await
        .context("Couldn't connect to the session bus")?;
    let sender = connection
        .unique_name()
        .ok_or_else(|| anyhow!("The session bus gave no unique name"))?
        .trim_start_matches(':')
        .replace('.', "_");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    let handle_token = format!("lamco_secret_{}_{nanos}", std::process::id());
    let expected_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}");

    let request = request_proxy(&connection, expected_path.clone()).await?;
    let mut responses = request
        .receive_signal("Response")
        .await
        .context("Couldn't subscribe to the Secret portal's answer")?;

    let (ours, theirs) = std::os::unix::net::UnixStream::pair()
        .context("Couldn't create the socket for the secret")?;
    let secret_portal = zbus::Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Secret",
    )
    .await
    .context("Couldn't reach the Secret portal")?;
    let mut options: HashMap<&str, zbus::Variant<'_>> = HashMap::new();
    options.insert("handle_token", zbus::Variant::from(handle_token.as_str()));
    let handle: zbus::OwnedObjectPath = secret_portal
        .call("RetrieveSecret", &(zbus::Fd::from(&theirs), options))
        .await
        .context("RetrieveSecret failed")?;
    // The portal holds its own copy of the socket now; ours must go, or reading never ends.
    drop(theirs);

    // A portal older than handle tokens (xdg-desktop-portal before 0.9) picks its own path.
    if handle.as_str() != expected_path {
        debug!("The Secret portal answers on {} instead", handle.as_str());
        let request = request_proxy(&connection, handle.as_str().to_string()).await?;
        responses = request.receive_signal("Response").await?;
    }
    let mut close_guard = CloseRequestOnDrop {
        connection: connection.clone(),
        path: Some(handle.as_str().to_string()),
    };

    let answer = responses
        .next()
        .await
        .ok_or_else(|| anyhow!("The Secret portal's request ended without an answer"))?;
    close_guard.path = None;
    let (code, _results): (u32, HashMap<String, zbus::OwnedVariant>) = answer
        .body()
        .deserialize()
        .context("Unreadable answer from the Secret portal")?;
    match code {
        0 => {}
        1 => return Err(anyhow!("the keyring's unlock dialog was dismissed")),
        _ => return Err(anyhow!("the Secret portal refused (response {code})")),
    }

    ours.set_nonblocking(true)?;
    let mut ours = tokio::net::UnixStream::from_std(ours)?;
    let mut secret = Vec::with_capacity(64);
    ours.read_to_end(&mut secret)
        .await
        .context("Couldn't read the secret from the Secret portal")?;
    if secret.is_empty() {
        return Err(anyhow!("the Secret portal returned an empty secret"));
    }
    debug!("Secret portal: received {} bytes", secret.len());
    Ok(secret)
}

async fn request_proxy(
    connection: &zbus::Connection,
    path: String,
) -> Result<zbus::Proxy<'static>> {
    zbus::Proxy::new(
        connection,
        "org.freedesktop.portal.Desktop",
        path,
        "org.freedesktop.portal.Request",
    )
    .await
    .context("Couldn't watch the Secret portal's request")
}

/// Closes a portal request that is still open when the wait for it is abandoned.
struct CloseRequestOnDrop {
    connection: zbus::Connection,
    path: Option<String>,
}

impl Drop for CloseRequestOnDrop {
    fn drop(&mut self) {
        let Some(path) = self.path.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let connection = self.connection.clone();
        runtime.spawn(async move {
            if let Ok(request) = request_proxy(&connection, path).await {
                let _ = request.call_noreply("Close", &()).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "Requires Flatpak environment"]
    async fn test_flatpak_secret_manager() {
        match FlatpakSecrets::new(SecretPortalMode::Auto).await {
            Ok(manager) => {
                println!("Flatpak secret manager created");
                println!("Uses Secret Service: {}", manager.uses_secret_service());
            }
            Err(e) => {
                println!("Not in Flatpak or init failed: {e}");
            }
        }
    }
}
