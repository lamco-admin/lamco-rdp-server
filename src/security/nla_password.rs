//! NLA (CredSSP) password storage
//!
//! NTLM needs the password itself on the server, so it cannot come from PAM.
//! It is kept in the same secret store as the portal restore token (Secret
//! Service, TPM via systemd-creds, Flatpak secret, or machine-bound encrypted
//! file) instead of in `config.toml`, which holds only the username.

use anyhow::Result;
use zeroize::Zeroizing;

use crate::session::{Tokens, detect_credential_storage, detect_deployment_context};

const STORE_KEY: &str = "nla-password";

async fn store() -> Result<Tokens> {
    let deployment = detect_deployment_context();
    let (method, _, _) = detect_credential_storage(&deployment).await;
    Tokens::new(method).await
}

pub async fn load() -> Result<Option<Zeroizing<String>>> {
    Ok(store()
        .await?
        .load_token(STORE_KEY)
        .await?
        .map(Zeroizing::new))
}

pub async fn save(password: &str) -> Result<()> {
    store().await?.save_token(STORE_KEY, password).await
}

pub async fn clear() -> Result<()> {
    store().await?.delete_token(STORE_KEY).await
}
