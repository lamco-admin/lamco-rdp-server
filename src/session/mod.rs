//! Session Persistence & Unattended Access
//!
//! This module implements multi-strategy session persistence to enable
//! unattended operation across different desktop environments.
//!
//! # Overview
//!
//! Session persistence solves the fundamental challenge of Wayland's security model:
//! explicit user consent for screen capture. Without persistence, every server
//! restart requires manual permission dialog interaction.
//!
//! # Architecture
//!
//! ```text
//! SessionStrategySelector
//!   ├─> Portal + Token Strategy (universal, portal v4+)
//!   ├─> Mutter Direct API (GNOME only, no dialog)
//!   ├─> libei/EIS (wlroots via Portal, Flatpak-compatible)
//!   ├─> wlr-direct (wlroots native, no Flatpak)
//!   └─> ScreenCast-only (view-only, config or fallback)
//!
//! Tokens
//!   ├─> Flatpak Secret Portal (Flatpak deployment)
//!   ├─> TPM 2.0 (systemd + TPM hardware)
//!   ├─> Secret Service (GNOME Keyring, KWallet, KeePassXC)
//!   └─> Encrypted File (universal fallback)
//! ```
//!
//! # Usage
//!
//! ```rust,ignore
//! use lamco_rdp_server::session::*;
//!
//! // Detect deployment and select strategy
//! let deployment = detect_deployment_context();
//! let (storage_method, _, _) = detect_credential_storage(&deployment).await?;
//!
//! // Create token manager
//! let token_manager = Tokens::new(storage_method).await?;
//!
//! // Try to load existing token
//! let restore_token = token_manager.load_token("default").await?;
//!
//! // Use token in portal config
//! let portal_config = PortalConfig {
//!     persist_mode: PersistMode::ExplicitlyRevoked,
//!     restore_token,
//!     ..Default::default()
//! };
//!
//! // After session start, save new token
//! if let Some(new_token) = session_result_token {
//!     token_manager.save_token("default", &new_token).await?;
//! }
//! ```
//!
//! # Deployment Constraints
//!
//! Different deployment methods constrain available strategies:
//!
//! - **Flatpak:** Portal + Token ONLY (sandboxing blocks direct access)
//! - **Native:** All strategies available
//! - **systemd user:** All strategies available
//! - **systemd system:** Portal + Token only (D-Bus session complexity)
//!
//! See: docs/architecture/SESSION-PERSISTENCE-ARCHITECTURE.md

pub mod credentials;
pub mod desktop_lock;
pub mod factory;
pub mod flatpak_secret;
pub mod inhibit;
pub mod late;
pub mod portal_identity;
pub mod secret_service;
pub mod strategy;
pub mod token_manager;
pub mod tpm_store;

pub mod strategies {
    #[cfg(feature = "libei")]
    pub mod eis_common;
    #[cfg(feature = "libei")]
    pub mod eis_stream;
    pub mod mutter_direct;
    pub mod portal_token;
    pub mod screencast_only;
    pub mod selector;

    #[cfg(feature = "wayland")]
    pub mod wlr_direct;

    #[cfg(feature = "portal-generic")]
    pub mod portal_generic;

    #[cfg(feature = "portal-generic")]
    pub mod uinput_pointer;

    #[cfg(feature = "libei")]
    pub mod libei;

    #[cfg(feature = "libei")]
    pub use libei::{LibeiSessionHandleImpl, LibeiStrategy};
    pub use mutter_direct::MutterDirectStrategy;
    #[cfg(feature = "portal-generic")]
    pub use portal_generic::{PortalGenericSessionHandle, PortalGenericStrategy};
    pub use portal_token::{PortalSessionHandleImpl, PortalTokenStrategy};
    pub use screencast_only::{ScreenCastOnlySessionHandle, ScreenCastOnlyStrategy};
    pub use selector::SessionStrategySelector;
    #[cfg(feature = "wayland")]
    pub use wlr_direct::{WlrDirectStrategy, WlrSessionHandleImpl};
}

pub use credentials::{
    CredentialStorageMethod, DeploymentContext, EncryptionType, detect_credential_storage,
    detect_deployment_context,
};
pub use factory::{
    InitQuirk, InitQuirkRegistry, PortalSessionFactory, SessionCreationError,
    SessionCreationFailure, SessionCreationState, SessionFactory, SessionFactoryCapabilities,
    SessionStrategyType,
};
pub use flatpak_secret::FlatpakSecrets;
pub use late::LateSession;
pub use secret_service::AsyncSecretServiceClient;
pub use strategies::SessionStrategySelector;
pub use strategy::{PipeWireAccess, SessionConfig, SessionHandle, SessionStrategy, SessionType};
pub use token_manager::{RESTORE_TOKEN_NAMES, Tokens};
pub use tpm_store::AsyncTpmCredentialStore;
