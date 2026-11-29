//! Authentication module using PAM
//!
//! Provides user authentication against system accounts using PAM
//! (Pluggable Authentication Modules). Implements IronRDP's
//! `CredentialValidator` trait for inline validation during the
//! RDP handshake.
//!
//! Uses the `nonstick` crate for PAM bindings, which provides type-safe
//! wrappers around libpam without requiring build-time bindgen/libclang.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::Result;
use ironrdp_server::{
    CredentialDecision, CredentialValidationError, CredentialValidator, Credentials,
};
#[cfg(feature = "pam-auth")]
use nonstick::{AuthnFlags, ConversationAdapter, Transaction, TransactionBuilder};
use tracing::{debug, error, info, warn};
use zeroize::Zeroize;

/// PAM conversation handler that provides pre-set credentials.
///
/// Returns the username for visible prompts and the password for the first
/// masked prompt only. A second masked prompt is some other factor (a
/// one-time code, a PIN): answering it with the password would hand the
/// password to that module, so the conversation fails instead.
#[cfg(feature = "pam-auth")]
struct PasswordConvo {
    username: String,
    password: String,
    password_given: std::sync::atomic::AtomicBool,
}

#[cfg(feature = "pam-auth")]
impl PasswordConvo {
    fn new(username: &str, password: &str) -> Self {
        Self {
            username: username.to_string(),
            password: password.to_string(),
            password_given: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[cfg(feature = "pam-auth")]
impl ConversationAdapter for PasswordConvo {
    fn prompt(
        &self,
        _request: impl AsRef<std::ffi::OsStr>,
    ) -> nonstick::Result<std::ffi::OsString> {
        Ok(std::ffi::OsString::from(&self.username))
    }

    fn masked_prompt(
        &self,
        request: impl AsRef<std::ffi::OsStr>,
    ) -> nonstick::Result<std::ffi::OsString> {
        if self
            .password_given
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            warn!(
                "PAM asked for a second secret ({:?}); the RDP client sent only a password",
                request.as_ref()
            );
            return Err(nonstick::ErrorCode::ConversationError);
        }
        Ok(std::ffi::OsString::from(&self.password))
    }

    fn error_msg(&self, message: impl AsRef<std::ffi::OsStr>) {
        warn!("PAM error: {:?}", message.as_ref());
    }

    fn info_msg(&self, message: impl AsRef<std::ffi::OsStr>) {
        info!("PAM info: {:?}", message.as_ref());
    }
}

/// Authentication method
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethod {
    /// PAM authentication
    Pam,
    /// No authentication (development only)
    None,
}

impl AuthMethod {
    /// Parse authentication method from string
    #[expect(
        clippy::should_implement_trait,
        reason = "infallible parse — FromStr requires Result"
    )]
    pub fn from_str(s: &str) -> Self {
        match s.to_lowercase().as_str() {
            "pam" => Self::Pam,
            "none" => Self::None,
            _ => {
                warn!("Unknown auth method '{}', defaulting to 'none'", s);
                Self::None
            }
        }
    }
}

/// Failed sign-ins in one scope (one client address, or one account).
struct FailureCount {
    failures: u32,
    last_attempt: Instant,
}

/// How long failures are remembered after the last one.
const FAILURE_MEMORY: Duration = Duration::from_mins(15);

/// Failed sign-ins since the last successful one, across every address and
/// account, after which sign-in stays disabled until the server restarts.
const DISABLE_AFTER_FAILURES: u32 = 50;

/// Why a sign-in may not be tried right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Throttle {
    /// Locked out for this long (the address or the account).
    Wait(Duration),
    /// Too many failures in total; only a restart re-enables sign-in.
    Disabled,
}

/// Counts failed sign-ins per client address and per account, each on the
/// same lockout ladder, plus a total since the last success that disables
/// sign-in altogether. The per-account count catches guessing spread over
/// many addresses.
struct RateLimiter {
    state: Mutex<LimiterState>,
}

#[derive(Default)]
struct LimiterState {
    by_ip: HashMap<IpAddr, FailureCount>,
    by_account: HashMap<String, FailureCount>,
    total_since_success: u32,
    disabled: bool,
}

impl RateLimiter {
    fn new() -> Self {
        Self {
            state: Mutex::new(LimiterState::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LimiterState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The lockout a number of failures earns.
    fn lockout(failures: u32) -> Option<Duration> {
        match failures {
            0..=3 => None,
            4 => Some(Duration::from_secs(5)),
            5 => Some(Duration::from_secs(15)),
            6..=9 => Some(Duration::from_mins(1)),
            10..=14 => Some(Duration::from_mins(5)),
            _ => Some(Duration::from_mins(15)),
        }
    }

    fn remaining(count: Option<&FailureCount>) -> Option<Duration> {
        let count = count?;
        Self::lockout(count.failures)?.checked_sub(count.last_attempt.elapsed())
    }

    /// `None` when a sign-in from `ip` as `account` may be tried now.
    fn check(&self, ip: IpAddr, account: &str) -> Option<Throttle> {
        let state = self.lock();
        if state.disabled {
            return Some(Throttle::Disabled);
        }
        let by_ip = Self::remaining(state.by_ip.get(&ip));
        let by_account = Self::remaining(state.by_account.get(account));
        by_ip.max(by_account).map(Throttle::Wait)
    }

    /// Count a failure. Returns the total when this one disabled sign-in.
    fn record_failure(&self, ip: IpAddr, account: &str) -> Option<u32> {
        let now = Instant::now();
        let fresh = || FailureCount {
            failures: 0,
            last_attempt: now,
        };
        let mut state = self.lock();
        let by_ip = state.by_ip.entry(ip).or_insert_with(fresh);
        by_ip.failures += 1;
        by_ip.last_attempt = now;
        let by_account = state
            .by_account
            .entry(account.to_string())
            .or_insert_with(fresh);
        by_account.failures += 1;
        by_account.last_attempt = now;
        state.total_since_success += 1;
        if state.total_since_success >= DISABLE_AFTER_FAILURES && !state.disabled {
            state.disabled = true;
            return Some(state.total_since_success);
        }
        None
    }

    /// A successful sign-in clears the address, the account and the total.
    fn clear(&self, ip: IpAddr, account: &str) {
        let mut state = self.lock();
        state.by_ip.remove(&ip);
        state.by_account.remove(account);
        state.total_since_success = 0;
    }

    fn prune_stale(&self) {
        let mut state = self.lock();
        state
            .by_ip
            .retain(|_, count| count.last_attempt.elapsed() < FAILURE_MEMORY);
        state
            .by_account
            .retain(|_, count| count.last_attempt.elapsed() < FAILURE_MEMORY);
    }
}

/// Interactive PAM conversation for the login screen: the user name and the
/// password come from the form, and anything else PAM asks (a one-time code,
/// a new password after expiry) is put on the screen and answered there.
#[cfg(feature = "pam-auth")]
struct LoginScreenConvo {
    username: String,
    password: zeroize::Zeroizing<String>,
    password_given: std::sync::atomic::AtomicBool,
    prompts: crate::login::LoginPrompts,
}

#[cfg(feature = "pam-auth")]
impl ConversationAdapter for LoginScreenConvo {
    fn prompt(&self, request: impl AsRef<std::ffi::OsStr>) -> nonstick::Result<std::ffi::OsString> {
        let request = request.as_ref().to_string_lossy();
        let lower = request.to_lowercase();
        if lower.contains("login") || lower.contains("user") {
            return Ok(std::ffi::OsString::from(&self.username));
        }
        self.prompts
            .ask(&request, true)
            .map(|answer| std::ffi::OsString::from(answer.as_str()))
            .ok_or(nonstick::ErrorCode::ConversationError)
    }

    fn masked_prompt(
        &self,
        request: impl AsRef<std::ffi::OsStr>,
    ) -> nonstick::Result<std::ffi::OsString> {
        if !self
            .password_given
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(std::ffi::OsString::from(self.password.as_str()));
        }
        self.prompts
            .ask(&request.as_ref().to_string_lossy(), false)
            .map(|answer| std::ffi::OsString::from(answer.as_str()))
            .ok_or(nonstick::ErrorCode::ConversationError)
    }

    fn error_msg(&self, message: impl AsRef<std::ffi::OsStr>) {
        warn!("PAM error: {:?}", message.as_ref());
        self.prompts.error(&message.as_ref().to_string_lossy());
    }

    fn info_msg(&self, message: impl AsRef<std::ffi::OsStr>) {
        info!("PAM info: {:?}", message.as_ref());
        self.prompts.info(&message.as_ref().to_string_lossy());
    }
}

/// Result of one sign-in attempt at the login screen.
#[derive(Debug)]
pub enum LoginOutcome {
    Accepted,
    Rejected,
    RateLimited(Duration),
    /// Too many failed sign-ins; disabled until the server restarts.
    Disabled,
    /// PAM itself could not run.
    Unavailable,
}

/// Shown when sign-in has been disabled by repeated failures.
pub const SIGN_IN_DISABLED: &str =
    "Sign-in is disabled after too many failed attempts. Restart the server to allow it again.";

/// What PAM authentication needs, shared by the Client Info validator and
/// the login screen so both count toward the same per-IP rate limit.
///
/// Only the account the server runs as may log in: this server shares that
/// user's live desktop. On a host whose PAM stack also consults a directory
/// (sssd, winbind, LDAP), any directory user with a valid password would
/// otherwise get it.
pub struct PamAccess {
    service_name: String,
    /// Login name of the desktop owner; `None` if it could not be looked up,
    /// in which case every login is refused.
    owner: Option<String>,
    rate_limiter: RateLimiter,
    /// Where the "sign-in disabled" notice goes (the D-Bus relay the GUI
    /// listens on).
    events: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<crate::dbus::ServerEvent>>,
}

impl PamAccess {
    fn throttle(&self, peer_ip: IpAddr, username: &str) -> Option<Throttle> {
        self.rate_limiter.check(peer_ip, account_name(username))
    }

    fn note_failure(&self, peer_ip: IpAddr, username: &str) {
        let Some(total) = self
            .rate_limiter
            .record_failure(peer_ip, account_name(username))
        else {
            return;
        };
        error!(
            "{total} failed sign-ins since the last successful one (latest from {peer_ip}); \
             sign-in is disabled until the server is restarted"
        );
        if let Some(events) = self.events.get() {
            let _ = events.send(crate::dbus::ServerEvent::LoginDisabled { failures: total });
        }
    }

    fn note_success(&self, peer_ip: IpAddr, username: &str) {
        self.rate_limiter.clear(peer_ip, account_name(username));
    }

    fn is_owner(&self, username: &str) -> bool {
        self.owner.as_deref() == Some(account_name(username))
    }

    /// Run PAM for a sign-in typed at the login screen. Extra prompts are
    /// shown on the screen through `prompts`.
    pub async fn authenticate_at_login_screen(
        &self,
        peer_ip: IpAddr,
        username: String,
        password: zeroize::Zeroizing<String>,
        prompts: crate::login::LoginPrompts,
    ) -> LoginOutcome {
        match self.throttle(peer_ip, &username) {
            Some(Throttle::Wait(remaining)) => return LoginOutcome::RateLimited(remaining),
            Some(Throttle::Disabled) => return LoginOutcome::Disabled,
            None => {}
        }
        if validate_username(&username).is_err() || !self.is_owner(&username) {
            warn!(
                "Login screen: refusing '{}' from {}: only the desktop owner ({}) may log in",
                username,
                peer_ip,
                self.owner.as_deref().unwrap_or("unknown")
            );
            self.note_failure(peer_ip, &username);
            return LoginOutcome::Rejected;
        }

        let service_name = self.service_name.clone();
        let account = account_name(&username).to_string();
        let result = tokio::task::spawn_blocking(move || {
            Self::run_login_screen_pam(&service_name, account, password, prompts)
        })
        .await;

        match result {
            Ok(Ok(true)) => {
                self.note_success(peer_ip, &username);
                LoginOutcome::Accepted
            }
            Ok(Ok(false)) => {
                self.note_failure(peer_ip, &username);
                LoginOutcome::Rejected
            }
            Ok(Err(e)) => {
                warn!("Login screen: PAM could not run: {e:#}");
                LoginOutcome::Unavailable
            }
            Err(e) => {
                warn!("Login screen: PAM task failed: {e}");
                LoginOutcome::Unavailable
            }
        }
    }

    #[cfg(feature = "pam-auth")]
    fn run_login_screen_pam(
        service_name: &str,
        account: String,
        password: zeroize::Zeroizing<String>,
        prompts: crate::login::LoginPrompts,
    ) -> Result<bool> {
        let convo = LoginScreenConvo {
            username: account.clone(),
            password,
            password_given: std::sync::atomic::AtomicBool::new(false),
            prompts,
        };
        let mut txn = TransactionBuilder::new_with_service(service_name)
            .username(account.as_str())
            .build(convo.into_conversation())
            .map_err(|e| anyhow::anyhow!("Failed to start PAM transaction: {e}"))?;

        if let Err(e) = txn.authenticate(AuthnFlags::DISALLOW_NULL_AUTHTOK) {
            warn!("PAM: login screen authentication failed for '{account}': {e}");
            return Ok(false);
        }
        if let Err(e) = txn.account_management(AuthnFlags::empty()) {
            warn!("PAM: account check failed for '{account}': {e}");
            return Ok(false);
        }
        info!("PAM: user '{account}' signed in at the login screen");
        Ok(true)
    }

    #[cfg(not(feature = "pam-auth"))]
    fn run_login_screen_pam(
        _service_name: &str,
        _account: String,
        _password: zeroize::Zeroizing<String>,
        _prompts: crate::login::LoginPrompts,
    ) -> Result<bool> {
        anyhow::bail!("built without the pam-auth feature")
    }
}

/// PAM credential validator implementing IronRDP's `CredentialValidator` trait.
///
/// Validates the credentials a client sends in its Client Info PDU against
/// system accounts via PAM, with per-IP rate limiting and exponential
/// backoff. When the client sent no password, or one PAM rejects, the
/// connection is handed to the login screen instead of being refused, as long
/// as one can be drawn.
pub struct PamValidator {
    access: std::sync::Arc<PamAccess>,
    /// IP of the currently connecting client (set before each connection)
    peer_ip: Mutex<Option<IpAddr>>,
}

impl PamValidator {
    pub fn new(service_name: Option<String>) -> Self {
        let service_name = service_name.unwrap_or_else(|| "lamco-rdp-server".to_string());
        let owner = session_owner();
        match &owner {
            Some(owner) => info!(
                "PAM validator initialized (service: {service_name}, only '{owner}' may log in)"
            ),
            None => warn!(
                "PAM validator: could not look up the account this server runs as; \
                 every login will be refused"
            ),
        }

        Self {
            access: std::sync::Arc::new(PamAccess {
                service_name,
                owner,
                rate_limiter: RateLimiter::new(),
                events: std::sync::OnceLock::new(),
            }),
            peer_ip: Mutex::new(None),
        }
    }

    /// Where to report that repeated failures have disabled sign-in.
    pub fn set_event_sender(
        &self,
        events: tokio::sync::mpsc::UnboundedSender<crate::dbus::ServerEvent>,
    ) {
        let _ = self.access.events.set(events);
    }

    /// The shared PAM state, for the login screen.
    pub fn access(&self) -> std::sync::Arc<PamAccess> {
        std::sync::Arc::clone(&self.access)
    }

    /// Set the peer IP for the current connection attempt.
    /// Call this before each `run_connection` so rate limiting tracks the right IP.
    pub fn set_peer_ip(&self, ip: IpAddr) {
        *self
            .peer_ip
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ip);
    }

    /// Periodically prune stale rate limit entries (call from a timer or between connections)
    pub fn prune_stale_entries(&self) {
        self.access.rate_limiter.prune_stale();
    }

    // Associated fn (not a method): runs inside `spawn_blocking`, which needs
    // owned captures rather than a borrow of the validator.
    #[cfg(feature = "pam-auth")]
    fn do_pam_auth(service_name: &str, username: &str, password: &str) -> Result<bool> {
        let convo = PasswordConvo::new(username, password);

        let mut txn = TransactionBuilder::new_with_service(service_name)
            .username(username)
            .build(convo.into_conversation())
            .map_err(|e| anyhow::anyhow!("Failed to start PAM transaction: {e}"))?;

        if let Err(e) = txn.authenticate(AuthnFlags::DISALLOW_NULL_AUTHTOK) {
            warn!("PAM: authentication failed for '{}': {}", username, e);
            return Ok(false);
        }

        info!("PAM: user '{}' authenticated successfully", username);

        // Verify the account is valid (not expired, not locked)
        if let Err(e) = txn.account_management(AuthnFlags::empty()) {
            warn!("PAM: account check failed for '{}': {}", username, e);
            return Ok(false);
        }

        // pam_end is called when `txn` drops (LibPamTransaction::drop)
        Ok(true)
    }

    #[cfg(not(feature = "pam-auth"))]
    fn do_pam_auth(_service_name: &str, username: &str, _password: &str) -> Result<bool> {
        warn!(
            "PAM authentication requested but pam-auth feature not enabled (user: '{}')",
            username
        );
        Ok(false)
    }

    /// Hand the connection to the login screen; falls back to refusing it
    /// when no login screen can be drawn.
    fn login_screen(username: &str, peer_ip: IpAddr, message: Option<&str>) -> CredentialDecision {
        if crate::login::gate().present(username, peer_ip, message.map(str::to_string)) {
            CredentialDecision::Accept
        } else {
            CredentialDecision::Reject
        }
    }
}

#[async_trait::async_trait]
impl CredentialValidator for PamValidator {
    async fn validate(
        &self,
        credentials: &Credentials,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        let username = credentials.username.clone();

        let peer_ip = self
            .peer_ip
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unwrap_or(IpAddr::from([0, 0, 0, 0]));

        match self.access.throttle(peer_ip, &username) {
            Some(Throttle::Wait(remaining)) => {
                warn!(
                    "Rate limited: {} ({}s remaining) for user '{}'",
                    peer_ip,
                    remaining.as_secs(),
                    username
                );
                return Ok(CredentialDecision::Reject);
            }
            Some(Throttle::Disabled) => {
                warn!("Sign-in from {peer_ip} refused: disabled after too many failures");
                let prefill = if validate_username(&username).is_ok() {
                    username.as_str()
                } else {
                    ""
                };
                return Ok(Self::login_screen(prefill, peer_ip, Some(SIGN_IN_DISABLED)));
            }
            None => {}
        }

        debug!(
            "Client Info credentials: username_len={} password_len={} domain={:?}",
            username.len(),
            credentials.password.len(),
            credentials.domain.as_deref()
        );

        // Without NLA, mstsc sends a password only when it is saved for this
        // server; otherwise it expects the server's own logon screen.
        let username_ok = validate_username(&username).is_ok();
        if !username_ok || credentials.password.is_empty() {
            let prefill = if username_ok { username.as_str() } else { "" };
            let decision = Self::login_screen(prefill, peer_ip, None);
            if decision == CredentialDecision::Reject {
                warn!(
                    "Client sent no usable credentials and no login screen can be shown; \
                     refusing the connection"
                );
            }
            return Ok(decision);
        }

        if !self.access.is_owner(&username) {
            warn!(
                "Refusing login as '{}' from {}: only the desktop owner ({}) may log in",
                username,
                peer_ip,
                self.access.owner.as_deref().unwrap_or("unknown")
            );
            self.access.note_failure(peer_ip, &username);
            return Ok(Self::login_screen(
                &username,
                peer_ip,
                Some("Sign-in failed"),
            ));
        }
        let account = account_name(&username).to_string();

        // libpam blocks (and pam_unix forks unix_chkpwd); keep it off the async
        // runtime. The rate-limiter mutex is taken before and after the await,
        // never held across it.
        let service_name = self.access.service_name.clone();
        let mut password = credentials.password.clone();
        let result = tokio::task::spawn_blocking(move || {
            let outcome = Self::do_pam_auth(&service_name, &account, &password);
            password.zeroize();
            outcome
        })
        .await
        .map_err(CredentialValidationError::new)?;

        match result {
            Ok(true) => {
                self.access.note_success(peer_ip, &username);
                crate::login::gate().admit();
                Ok(CredentialDecision::Accept)
            }
            Ok(false) => {
                self.access.note_failure(peer_ip, &username);
                Ok(Self::login_screen(
                    &username,
                    peer_ip,
                    Some("The saved password was not accepted"),
                ))
            }
            Err(e) => {
                // PAM transaction setup failed — the auth stack itself is
                // broken, not the credentials.
                self.access.note_failure(peer_ip, &username);
                Err(CredentialValidationError::new(std::io::Error::other(e)))
            }
        }
    }
}

/// User authenticator (legacy interface, kept for Security subsystem)
pub struct UserAuthenticator {
    method: AuthMethod,
    #[cfg_attr(
        not(feature = "pam-auth"),
        expect(dead_code, reason = "used only with pam-auth feature")
    )]
    service_name: String,
}

impl UserAuthenticator {
    /// Create new authenticator
    pub fn new(method: AuthMethod, service_name: Option<String>) -> Self {
        let service_name = service_name.unwrap_or_else(|| "lamco-rdp-server".to_string());

        info!(
            "Initializing authenticator: {:?}, service: {}",
            method, service_name
        );

        Self {
            method,
            service_name,
        }
    }

    /// Authenticate user with password
    pub fn authenticate(&self, username: &str, password: &str) -> Result<bool> {
        match self.method {
            AuthMethod::Pam => self.authenticate_pam(username, password),
            AuthMethod::None => {
                warn!("Authentication disabled (development mode)");
                Ok(true)
            }
        }
    }

    /// Authenticate using PAM
    #[cfg(feature = "pam-auth")]
    fn authenticate_pam(&self, username: &str, password: &str) -> Result<bool> {
        info!("Authenticating user '{}' via PAM", username);

        let convo = PasswordConvo::new(username, password);

        let mut txn = TransactionBuilder::new_with_service(&self.service_name)
            .username(username)
            .build(convo.into_conversation())
            .map_err(|e| anyhow::anyhow!("Failed to start PAM transaction: {e}"))?;

        if let Err(e) = txn.authenticate(AuthnFlags::DISALLOW_NULL_AUTHTOK) {
            warn!("Authentication failed for user '{}': {}", username, e);
            return Ok(false);
        }

        info!("User '{}' authenticated successfully", username);

        if let Err(e) = txn.account_management(AuthnFlags::empty()) {
            warn!("Account check failed for user '{}': {}", username, e);
            return Ok(false);
        }

        Ok(true)
    }

    /// Authenticate using PAM (stub when PAM is not enabled)
    #[cfg(not(feature = "pam-auth"))]
    fn authenticate_pam(&self, username: &str, _password: &str) -> Result<bool> {
        warn!(
            "PAM authentication requested but feature not enabled for user '{}'",
            username
        );
        Ok(false)
    }
}

/// Validate username format (prevent injection attacks)
pub fn validate_username(username: &str) -> Result<()> {
    if username.is_empty() {
        anyhow::bail!("Username cannot be empty");
    }

    if username.len() > 32 {
        anyhow::bail!("Username too long (max 32 characters)");
    }

    // Allow dots for domain\user format (RDP clients send "domain\user" or "user@domain")
    if !username
        .chars()
        .all(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '\\' || c == '@')
    {
        anyhow::bail!("Username contains invalid characters");
    }

    Ok(())
}

/// Login name of the user this server runs as.
fn session_owner() -> Option<String> {
    nix::unistd::User::from_uid(nix::unistd::Uid::current())
        .ok()
        .flatten()
        .map(|user| user.name)
}

/// The account part of an RDP username: clients send `DOMAIN\user` or
/// `user@domain` as well as a bare name.
fn account_name(username: &str) -> &str {
    let without_domain = username.rsplit('\\').next().unwrap_or(username);
    without_domain.split('@').next().unwrap_or(without_domain)
}

/// Session token for authenticated sessions
#[derive(Debug, Clone)]
pub struct SessionToken {
    token: String,
    username: String,
    created_at: std::time::SystemTime,
}

impl SessionToken {
    /// Create new session token
    pub fn new(username: String) -> Self {
        use uuid::Uuid;

        let token = Uuid::new_v4().to_string();
        let created_at = std::time::SystemTime::now();

        info!("Created session token for user '{}'", username);

        Self {
            token,
            username,
            created_at,
        }
    }

    /// Get token string
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Get username
    pub fn username(&self) -> &str {
        &self.username
    }

    /// Check if token is expired
    pub fn is_expired(&self, max_age: std::time::Duration) -> bool {
        match self.created_at.elapsed() {
            Ok(elapsed) => elapsed > max_age,
            Err(_) => true, // Clock went backwards, consider expired
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_name_drops_the_domain_part() {
        assert_eq!(account_name("greg"), "greg");
        assert_eq!(account_name("DEBWAY\\greg"), "greg");
        assert_eq!(account_name("greg@corp.example"), "greg");
    }

    fn validator_for(owner: Option<&str>) -> PamValidator {
        PamValidator {
            access: std::sync::Arc::new(PamAccess {
                service_name: "lamco-rdp-server".to_string(),
                owner: owner.map(str::to_string),
                rate_limiter: RateLimiter::new(),
                events: std::sync::OnceLock::new(),
            }),
            peer_ip: Mutex::new(None),
        }
    }

    // No login screen is set up here, so what would go to it is refused.
    #[tokio::test]
    async fn only_the_desktop_owner_may_log_in() {
        let validator = validator_for(Some("alice"));
        let other_user = Credentials {
            username: "CORP\\bob".to_string(),
            password: "correct horse".to_string(),
            domain: None,
        };
        assert!(matches!(
            validator.validate(&other_user).await,
            Ok(CredentialDecision::Reject)
        ));

        let unknown_owner = validator_for(None);
        let owner = Credentials {
            username: "alice".to_string(),
            password: "correct horse".to_string(),
            domain: None,
        };
        assert!(matches!(
            unknown_owner.validate(&owner).await,
            Ok(CredentialDecision::Reject)
        ));
    }

    #[test]
    fn test_auth_method_from_str() {
        assert_eq!(AuthMethod::from_str("pam"), AuthMethod::Pam);
        assert_eq!(AuthMethod::from_str("none"), AuthMethod::None);
        assert_eq!(AuthMethod::from_str("invalid"), AuthMethod::None);
    }

    #[test]
    fn test_validate_username() {
        assert!(validate_username("validuser").is_ok());
        assert!(validate_username("user_123").is_ok());
        assert!(validate_username("user-name").is_ok());
        assert!(validate_username("user.name").is_ok());
        assert!(validate_username("DOMAIN\\user").is_ok());
        assert!(validate_username("user@domain.com").is_ok());

        assert!(validate_username("").is_err());
        assert!(validate_username(&"a".repeat(33)).is_err());
        assert!(validate_username("invalid;user").is_err());
        assert!(validate_username("user$(cmd)").is_err());
    }

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, last])
    }

    #[test]
    fn lockouts_climb_the_ladder() {
        assert_eq!(RateLimiter::lockout(3), None);
        assert_eq!(RateLimiter::lockout(4), Some(Duration::from_secs(5)));
        assert_eq!(RateLimiter::lockout(5), Some(Duration::from_secs(15)));
        assert_eq!(RateLimiter::lockout(9), Some(Duration::from_mins(1)));
        assert_eq!(RateLimiter::lockout(10), Some(Duration::from_mins(5)));
        assert_eq!(RateLimiter::lockout(14), Some(Duration::from_mins(5)));
        assert_eq!(RateLimiter::lockout(15), Some(Duration::from_mins(15)));
        assert_eq!(RateLimiter::lockout(49), Some(Duration::from_mins(15)));
    }

    #[test]
    fn an_address_is_locked_out_and_a_success_clears_it() {
        let limiter = RateLimiter::new();
        for _ in 0..3 {
            limiter.record_failure(ip(1), "greg");
        }
        assert_eq!(limiter.check(ip(1), "greg"), None);
        limiter.record_failure(ip(1), "greg");
        assert!(matches!(
            limiter.check(ip(1), "greg"),
            Some(Throttle::Wait(_))
        ));
        // Another address is only held back by the account's own count.
        assert!(matches!(
            limiter.check(ip(2), "greg"),
            Some(Throttle::Wait(_))
        ));
        assert_eq!(limiter.check(ip(2), "alice"), None);
        limiter.clear(ip(1), "greg");
        assert_eq!(limiter.check(ip(1), "greg"), None);
    }

    #[test]
    fn guessing_spread_over_addresses_is_caught_per_account() {
        let limiter = RateLimiter::new();
        for n in 0..10u8 {
            limiter.record_failure(ip(n), "greg");
        }
        // No single address has more than one failure, but the account has ten.
        assert!(matches!(
            limiter.check(ip(200), "greg"),
            Some(Throttle::Wait(d)) if d > Duration::from_mins(4)
        ));
    }

    #[test]
    fn fifty_failures_disable_sign_in_until_restart() {
        let limiter = RateLimiter::new();
        let mut disabled_at = None;
        for n in 0..60u32 {
            if let Some(total) = limiter.record_failure(ip((n % 200) as u8), "greg") {
                disabled_at.get_or_insert((n + 1, total));
            }
        }
        assert_eq!(disabled_at, Some((50, 50)));
        assert_eq!(limiter.check(ip(250), "someone"), Some(Throttle::Disabled));
        // A success cannot re-enable it; only a new process (a restart) does.
        limiter.clear(ip(250), "someone");
        assert_eq!(limiter.check(ip(250), "someone"), Some(Throttle::Disabled));
    }

    #[test]
    fn a_success_resets_the_total_toward_disabling() {
        let limiter = RateLimiter::new();
        for n in 0..49u8 {
            limiter.record_failure(ip(n), &format!("user{n}"));
        }
        limiter.clear(ip(0), "user0");
        assert_eq!(limiter.record_failure(ip(1), "user1"), None);
    }

    #[test]
    fn test_session_token_creation() {
        let token = SessionToken::new("testuser".to_string());
        assert_eq!(token.username(), "testuser");
        assert!(!token.token().is_empty());
        assert!(!token.is_expired(std::time::Duration::from_hours(1)));
    }

    #[test]
    fn test_none_auth() {
        let auth = UserAuthenticator::new(AuthMethod::None, None);
        assert!(auth.authenticate("anyuser", "anypass").unwrap());
    }

    #[test]
    fn test_pam_validator_creation() {
        let validator = PamValidator::new(None);
        validator.set_peer_ip("127.0.0.1".parse().unwrap());
        // Can't test actual PAM validation without system accounts,
        // but construction and rate limiter should work
        validator.prune_stale_entries();
    }
}
