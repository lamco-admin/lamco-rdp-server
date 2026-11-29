//! Secret Service Backend (GNOME Keyring, KWallet, KeePassXC)
//!
//! Implements secure token storage using the org.freedesktop.secrets D-Bus API.
//! This works with GNOME Keyring, KDE Wallet, and KeePassXC.
//!
//! PRODUCTION-READY implementation using secret-service v5.x async API.

use std::{
    collections::HashMap,
    future::Future,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use secret_service::{EncryptionType, SecretService};
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

/// How long one Secret Service call may take before the server stops waiting.
///
/// Unlocking a locked collection or item shows the keyring's own prompt, and the
/// call returns when someone answers it. On an autologin desktop the login
/// keyring is never unlocked and nobody sees the prompt, so without a bound the
/// server sat at "Looking up secret" and never got as far as asking for a screen.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Connect to Secret Service with DH encryption, falling back to Plain.
/// KWallet's Secret Service shim doesn't always support DH key exchange.
async fn connect_secret_service() -> Result<SecretService<'static>> {
    match SecretService::connect(EncryptionType::Dh).await {
        Ok(s) => Ok(s),
        Err(dh_err) => {
            debug!(
                "Secret Service DH connection failed: {}, trying Plain",
                dh_err
            );
            SecretService::connect(EncryptionType::Plain)
                .await
                .context("Failed to connect to Secret Service (tried DH and Plain)")
        }
    }
}

/// Whether `collection` is gnome-keyring's "session" collection.
/// It is always unlocked and lives in memory only, so a token stored there is gone at the next login.
fn is_transient(collection: &secret_service::Collection<'_>) -> bool {
    collection
        .collection_path
        .as_str()
        .ends_with("/collection/session")
}

/// The text every error for a locked keyring carries, so callers can tell it from a failure.
const KEYRING_LOCKED: &str = "the keyring is locked";

/// Whether `error` says the keyring is locked, which callers handle by using another store.
pub fn is_locked_error(error: &anyhow::Error) -> bool {
    error.to_string().contains(KEYRING_LOCKED)
}

/// Get an unlocked collection: the default one, or any other that is unlocked (KWallet doesn't always expose a
/// "default" collection, since it uses named wallets such as "kdewallet").
///
/// A locked keyring is never unlocked from here.
/// Unlocking raises the keyring's own password prompt on the session's display, which on an autologin desktop
/// nobody is there to answer, so the call would only hang until [`CALL_TIMEOUT`].
async fn get_usable_collection<'a>(
    service: &'a SecretService<'a>,
) -> Result<secret_service::Collection<'a>> {
    if let Ok(collection) = service.get_default_collection().await
        && !collection.is_locked().await.unwrap_or(true)
    {
        return Ok(collection);
    }

    if let Ok(collections) = service.get_all_collections().await {
        for collection in collections {
            if is_transient(&collection) {
                continue;
            }
            if !collection.is_locked().await.unwrap_or(true) {
                debug!("Using non-default unlocked collection");
                return Ok(collection);
            }
        }
    }

    Err(anyhow!(
        "no unlocked Secret Service collection: {KEYRING_LOCKED}"
    ))
}

/// Async Secret Service client wrapper
///
/// Provides secure token storage via org.freedesktop.secrets D-Bus interface.
/// Compatible with GNOME Keyring, KWallet (via Secret Service), and KeePassXC.
pub struct AsyncSecretServiceClient {
    // secret-service v5.x is already async with tokio, so there's no connection to keep.
    /// Set once a call has timed out. Later calls fail at once, so a locked keyring
    /// costs one wait per start and not one per token operation.
    gave_up: AtomicBool,
}

impl AsyncSecretServiceClient {
    pub async fn connect() -> Result<Self> {
        debug!("Connecting to Secret Service (org.freedesktop.secrets)...");

        let _service = connect_secret_service().await?;

        info!("Connected to Secret Service successfully");

        Ok(Self {
            gave_up: AtomicBool::new(false),
        })
    }

    /// Run one Secret Service call, giving up after [`CALL_TIMEOUT`].
    async fn bounded<T>(&self, what: &str, call: impl Future<Output = Result<T>>) -> Result<T> {
        self.bounded_for(CALL_TIMEOUT, what, call).await
    }

    async fn bounded_for<T>(
        &self,
        limit: Duration,
        what: &str,
        call: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        if self.gave_up.load(Ordering::Acquire) {
            return Err(anyhow!(
                "Secret Service isn't answering (a call timed out earlier): {what} skipped"
            ));
        }
        match tokio::time::timeout(limit, call).await {
            Ok(result) => result,
            Err(_) => {
                self.gave_up.store(true, Ordering::Release);
                warn!(
                    "Secret Service didn't answer within {}s while {what}; the keyring is probably \
                     locked and waiting for an unlock prompt. Continuing without it",
                    limit.as_secs()
                );
                Err(anyhow!(
                    "Secret Service didn't answer within {}s ({what})",
                    limit.as_secs()
                ))
            }
        }
    }

    pub async fn store_secret(
        &self,
        key: String,
        secret: String,
        attributes: Vec<(String, String)>,
    ) -> Result<()> {
        self.bounded("storing a secret", store_secret(key, secret, attributes))
            .await
    }

    pub async fn lookup_secret(&self, key: String) -> Result<String> {
        self.bounded("looking up a secret", lookup_secret(key))
            .await
    }

    pub async fn delete_secret(&self, key: String) -> Result<()> {
        self.bounded("deleting a secret", delete_secret(key)).await
    }
}

async fn store_secret(
    key: String,
    secret: String,
    attributes: Vec<(String, String)>,
) -> Result<()> {
    info!("Storing secret in Secret Service: {}", key);

    let service = connect_secret_service().await?;
    let collection = get_usable_collection(&service).await?;

    let mut attrs = HashMap::new();
    attrs.insert("application", "lamco-rdp-server");
    attrs.insert("key", key.as_str());

    for (k, v) in &attributes {
        attrs.insert(k.as_str(), v.as_str());
    }

    let label = format!("lamco-rdp-server: {key}");

    let secret_bytes = Zeroizing::new(secret.as_bytes().to_vec());

    collection
        .create_item(
            &label,
            attrs,
            secret_bytes.as_ref(),
            true, // Replace if exists
            "text/plain",
        )
        .await
        .context("Failed to create Secret Service item")?;

    info!("Secret stored successfully in Secret Service");

    Ok(())
}

async fn lookup_secret(key: String) -> Result<String> {
    debug!("Looking up secret in Secret Service: {}", key);

    let service = connect_secret_service().await?;

    let mut search_attrs = HashMap::new();
    search_attrs.insert("application", "lamco-rdp-server");
    search_attrs.insert("key", key.as_str());

    let items = service
        .search_items(search_attrs)
        .await
        .context("Failed to search Secret Service")?;

    if items.unlocked.is_empty() && items.locked.is_empty() {
        return Err(anyhow!("Secret not found: {key}"));
    }

    if !items.unlocked.is_empty() {
        let item = &items.unlocked[0];
        let secret_bytes = item
            .get_secret()
            .await
            .context("Failed to retrieve secret value")?;

        let secret =
            String::from_utf8(secret_bytes.clone()).context("Secret contains invalid UTF-8")?;

        debug!("Secret retrieved successfully from unlocked item");
        return Ok(secret);
    }

    // The secret is there but locked away; see `get_usable_collection` for why it isn't unlocked here.
    Err(anyhow!("secret {key} found, but {KEYRING_LOCKED}"))
}

async fn delete_secret(key: String) -> Result<()> {
    info!("Deleting secret from Secret Service: {}", key);

    let service = connect_secret_service().await?;

    let mut search_attrs = HashMap::new();
    search_attrs.insert("application", "lamco-rdp-server");
    search_attrs.insert("key", key.as_str());

    let items = service
        .search_items(search_attrs)
        .await
        .context("Failed to search Secret Service")?;

    for item in items.unlocked.iter().chain(items.locked.iter()) {
        item.delete()
            .await
            .context("Failed to delete secret item")?;
    }

    if !items.unlocked.is_empty() || !items.locked.is_empty() {
        info!("Secret deleted successfully");
    } else {
        debug!("Secret not found (already deleted)");
    }

    Ok(())
}

/// Check if Secret Service is available and unlocked (blocking version for sync contexts)
pub fn check_secret_service_unlocked() -> bool {
    // This is called from blocking context, use runtime handle
    let handle = tokio::runtime::Handle::try_current();

    match handle {
        Ok(h) => h.block_on(async { check_unlocked_async().await }),
        Err(_) => {
            // No runtime, can't check async
            false
        }
    }
}

/// Check if any Secret Service collection is unlocked.
/// Tries DH encryption first, falls back to Plain. KWallet's Secret Service
/// shim doesn't always support DH key exchange, and may not have a "default"
/// collection (KWallet uses named wallets like "kdewallet" instead).
async fn check_unlocked_async() -> bool {
    // Try DH first (more secure), fall back to Plain (needed for some KWallet versions)
    let service = match SecretService::connect(EncryptionType::Dh).await {
        Ok(s) => s,
        Err(_) => match SecretService::connect(EncryptionType::Plain).await {
            Ok(s) => {
                debug!("Secret Service: DH failed, connected with Plain encryption");
                s
            }
            Err(e) => {
                debug!("Secret Service connection failed: {}", e);
                return false;
            }
        },
    };

    // Try default collection first
    if let Ok(collection) = service.get_default_collection().await
        && let Ok(locked) = collection.is_locked().await
        && !locked
    {
        return true;
    }

    // KWallet may not expose a "default" collection. Check all collections
    // for at least one unlocked wallet.
    if let Ok(collections) = service.get_all_collections().await {
        for collection in &collections {
            if is_transient(collection) {
                continue;
            }
            if let Ok(locked) = collection.is_locked().await
                && !locked
            {
                debug!("Secret Service: found unlocked collection (non-default)");
                return true;
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> AsyncSecretServiceClient {
        AsyncSecretServiceClient {
            gave_up: AtomicBool::new(false),
        }
    }

    #[tokio::test]
    async fn a_call_stuck_on_an_unlock_prompt_is_given_up_on() {
        let client = client();

        let stuck: Result<()> = client
            .bounded_for(
                Duration::from_millis(20),
                "looking up a secret",
                std::future::pending(),
            )
            .await;
        let message = format!("{:#}", stuck.unwrap_err());
        assert!(message.contains("didn't answer"), "{message}");
        assert!(client.gave_up.load(Ordering::Acquire));

        // Later calls don't wait the limit out again, whatever they would have done.
        let started = std::time::Instant::now();
        let later: Result<()> = client
            .bounded_for(
                Duration::from_secs(30),
                "storing a secret",
                std::future::pending(),
            )
            .await;
        assert!(format!("{:#}", later.unwrap_err()).contains("isn't answering"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_call_that_answers_in_time_passes_through() {
        let client = client();

        let answered = client
            .bounded_for(Duration::from_secs(5), "looking up a secret", async {
                Ok("token".to_string())
            })
            .await;
        assert_eq!(answered.unwrap(), "token");
        assert!(!client.gave_up.load(Ordering::Acquire));
    }

    #[tokio::test]
    #[ignore = "Requires Secret Service running"]
    async fn test_secret_service_connection() {
        let result = AsyncSecretServiceClient::connect().await;
        match result {
            Ok(_client) => {
                println!("Secret Service connected successfully");
            }
            Err(e) => {
                println!("Secret Service not available: {e}");
            }
        }
    }

    #[tokio::test]
    #[ignore = "Requires Secret Service running"]
    async fn test_secret_roundtrip() {
        let client = AsyncSecretServiceClient::connect()
            .await
            .expect("Secret Service not available");

        let key = "test-token-roundtrip".to_string();
        let secret = "test-secret-value-12345".to_string();

        // Store
        client
            .store_secret(
                key.clone(),
                secret.clone(),
                vec![("test".to_string(), "true".to_string())],
            )
            .await
            .expect("Failed to store");

        // Retrieve
        let retrieved = client
            .lookup_secret(key.clone())
            .await
            .expect("Failed to retrieve");
        assert_eq!(retrieved, secret);

        // Delete
        client.delete_secret(key).await.expect("Failed to delete");
    }
}
