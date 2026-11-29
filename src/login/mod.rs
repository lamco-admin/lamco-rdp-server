//! Server-drawn login screen for PAM authentication.
//!
//! Without NLA, mstsc and most clients send no password in the Client Info
//! PDU; they expect the server to show its own logon screen (MS-RDPBCGR
//! 3.3.5.10.1, and what xrdp does). With `auth_method = "pam"` a connection
//! whose credentials are missing or rejected is accepted into a *pending*
//! state instead of being refused: the client sees a login form drawn by the
//! server, and nothing of the desktop until PAM accepts the desktop owner.
//!
//! The [`LoginGate`] is the single switch every subsystem consults. While it
//! is not open:
//! - the display loop sends the login form instead of desktop frames and
//!   never replays a cached desktop frame;
//! - keyboard and mouse input go to the form, never to the compositor;
//! - cursor updates, client resizes, clipboard, audio and microphone data
//!   are held back.
//!
//! Nothing is stored: the password lives in the form until PAM has run and
//! is zeroized with it.
//!
//! With `auth_method = "none"` no login form is ever shown.
//!
//! The gate also stays closed while there is no desktop to show: A server that starts before
//! the desktop has granted its session listens at once, and a client that signs in meanwhile sees
//! a [`Notice`] saying what the server waits for, drawn the way the form is, until the desktop's
//! capture is attached. Everything the gate holds back stays held back until then.

pub mod keys;
pub mod render;

use std::{
    net::IpAddr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

use ironrdp_pdu::{input::fast_path::SynchronizeFlags, rdp::session_info::ServerAutoReconnect};
use ironrdp_server::{
    AutoReconnectCookieHandle, KeyboardEvent, MouseButton, MouseEvent, RdpServerHandle, ServerEvent,
};
use tokio::sync::{mpsc::UnboundedSender, watch};
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

use self::{
    keys::{KeyAction, KeyTranslator},
    render::{Layout, Tone, View},
};
use crate::security::PamAccess;

/// A pending login gives up after this long without success.
const LOGIN_TIMEOUT: Duration = Duration::from_mins(3);
/// Failed attempts allowed on one connection before it is closed.
const MAX_ATTEMPTS: u32 = 5;
/// How long a PAM prompt (a one-time code, a new password) waits for input.
const PROMPT_TIMEOUT: Duration = Duration::from_mins(2);

pub fn gate() -> &'static LoginGate {
    static GATE: OnceLock<LoginGate> = OnceLock::new();
    GATE.get_or_init(LoginGate::new)
}

/// What the server needs to run logins, set once when PAM is configured.
struct LoginSetup {
    pam: Arc<PamAccess>,
    quit: UnboundedSender<ServerEvent>,
    host: String,
}

/// What a client that has signed in sees while there is no desktop to show it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub lines: Vec<String>,
}

pub struct LoginGate {
    open: watch::Sender<bool>,
    /// Whether the current connection may see what the server has: Its login succeeded, or
    /// none is required.
    admitted: AtomicBool,
    /// Shown to an admitted client instead of the desktop while the desktop isn't there.
    notice: Mutex<Option<Notice>>,
    setup: OnceLock<LoginSetup>,
    fingerprint: OnceLock<String>,
    /// Identifies the live connection, so late results from an earlier
    /// connection's PAM run cannot open the gate for a later one.
    connection: AtomicU64,
    keyboard_layout: AtomicU32,
    /// The client's Caps Lock and Num Lock state from its latest
    /// Synchronize event. mstsc sends it once, right after connecting, which
    /// can be before the form exists; a form built without it typed keypad
    /// digits as navigation keys, which produce no character.
    lock_keys: Mutex<Option<SynchronizeFlags>>,
    form: Mutex<Option<LoginForm>>,
    generation: AtomicU64,
    required: AtomicBool,
    /// Whether the server passes client input to anything. A view-only server
    /// has no input path, so a login form could be drawn but never filled in.
    accepts_input: AtomicBool,
    /// Sends auto-reconnect cookies to the connected client. The server
    /// issues none on its own (`with_auto_reconnect_on_request`): a client
    /// on the login screen given one could reconnect with it and skip the
    /// login, so a cookie goes out only once the gate has admitted.
    reconnect_issuer: Mutex<Option<AutoReconnectCookieHandle>>,
    /// The connection last sent a cookie, so admitting twice sends one.
    reconnect_issued_for: AtomicU64,
    /// Tells the connected client its user has logged on (MS-RDPBCGR 3.3.5.10.1). The server
    /// sends no notification on its own (`with_logon_notification_on_request`), since a client
    /// on the login screen hasn't logged on; it goes out when the gate admits, like the cookie.
    logon_notifier: Mutex<Option<RdpServerHandle>>,
    /// The connection last told of its logon, so admitting twice tells it once.
    logon_notified_for: AtomicU64,
}

/// Session id in the auto-reconnect cookie; this server has one session.
const AUTO_RECONNECT_LOGON_ID: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Username,
    Secret,
}

enum Stage {
    /// Typing user name and password.
    Entry,
    /// PAM is running.
    Checking,
    /// PAM asked something beyond the password; the answer goes back on
    /// `reply`.
    Prompt {
        label: String,
        echo: bool,
        reply: std::sync::mpsc::SyncSender<Option<Zeroizing<String>>>,
    },
}

struct LoginForm {
    connection: u64,
    peer_ip: IpAddr,
    username: String,
    secret: Zeroizing<String>,
    focus: Focus,
    stage: Stage,
    message: Option<(Tone, String)>,
    attempts: u32,
    keys: KeyTranslator,
    layout: Layout,
}

impl LoginGate {
    fn new() -> Self {
        let (open, _) = watch::channel(true);
        Self {
            open,
            admitted: AtomicBool::new(true),
            notice: Mutex::new(None),
            setup: OnceLock::new(),
            fingerprint: OnceLock::new(),
            connection: AtomicU64::new(0),
            keyboard_layout: AtomicU32::new(0x0409),
            lock_keys: Mutex::new(None),
            form: Mutex::new(None),
            generation: AtomicU64::new(1),
            required: AtomicBool::new(false),
            accepts_input: AtomicBool::new(true),
            reconnect_issuer: Mutex::new(None),
            reconnect_issued_for: AtomicU64::new(u64::MAX),
            logon_notifier: Mutex::new(None),
            logon_notified_for: AtomicU64::new(u64::MAX),
        }
    }

    /// Where admitted connections get their auto-reconnect cookie; set each
    /// time the RDP server is built.
    pub fn set_auto_reconnect_issuer(&self, issuer: AutoReconnectCookieHandle) {
        *self
            .reconnect_issuer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(issuer);
    }

    /// Where admitted connections are told of their logon; set each time the RDP server is built.
    pub fn set_logon_notifier(&self, notifier: RdpServerHandle) {
        *self
            .logon_notifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(notifier);
    }

    /// Tell the admitted connection's client that its user has logged on, once.
    fn notify_logon(&self) {
        let connection = self.connection.load(Ordering::SeqCst);
        if self.logon_notified_for.swap(connection, Ordering::SeqCst) == connection {
            return;
        }
        let notifier = self
            .logon_notifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(notifier) = notifier
            && notifier.logon_completed().is_err()
        {
            debug!("Server gone; no logon notification sent");
        }
    }

    /// The connection's client info arrived. A client that came back with
    /// a verified auto-reconnect cookie proved itself with the cookie it was
    /// given after logging in, and the server has already sent it a new
    /// one; any other connection the gate already admits (no login
    /// required, or saved credentials) gets its cookie now.
    pub fn connection_identified(&self, auto_reconnect: bool) {
        if auto_reconnect {
            self.reconnect_issued_for
                .store(self.connection.load(Ordering::SeqCst), Ordering::SeqCst);
            if self.is_admitted() {
                self.notify_logon();
            } else {
                info!("Auto-reconnect cookie verified: skipping the login screen");
                self.admit();
            }
            return;
        }
        // A cookie and the logon notification follow admission, not the desktop: A client that
        // has signed in and waits for the desktop can reconnect without signing in again.
        if self.is_admitted() {
            self.issue_auto_reconnect_cookie();
            self.notify_logon();
        }
    }

    /// Send the admitted connection a fresh auto-reconnect cookie, once.
    fn issue_auto_reconnect_cookie(&self) {
        let connection = self.connection.load(Ordering::SeqCst);
        if self.reconnect_issued_for.swap(connection, Ordering::SeqCst) == connection {
            return;
        }
        let issuer = self
            .reconnect_issuer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(issuer) = issuer else {
            return;
        };
        let mut random_bits = [0u8; 16];
        if let Err(e) = std::fs::File::open("/dev/urandom")
            .and_then(|mut urandom| std::io::Read::read_exact(&mut urandom, &mut random_bits))
        {
            warn!("No auto-reconnect cookie for this connection: /dev/urandom: {e}");
            return;
        }
        let cookie = ServerAutoReconnect {
            logon_id: AUTO_RECONNECT_LOGON_ID,
            random_bits,
        };
        if issuer.set(Some(cookie)).is_err() {
            debug!("Server gone; no auto-reconnect cookie sent");
        }
    }

    /// Whether the desktop may be shown and driven right now: The client is admitted and there
    /// is a desktop to show.
    pub fn is_open(&self) -> bool {
        *self.open.borrow()
    }

    /// Whether the current connection has signed in, or needs no sign-in.
    pub fn is_admitted(&self) -> bool {
        self.admitted.load(Ordering::SeqCst)
    }

    /// Show `notice` to admitted clients instead of the desktop, until [`Self::show_desktop`].
    pub fn show_notice(&self, notice: Notice) {
        let mut current = self.lock_notice();
        if current.as_ref() == Some(&notice) {
            return;
        }
        info!(title = %notice.title, "Showing a notice in place of the desktop");
        *current = Some(notice);
        drop(current);
        self.refresh_open();
        self.bump();
    }

    /// The desktop is there: Admitted clients see it from now on.
    pub fn show_desktop(&self) {
        if self.lock_notice().take().is_some() {
            info!("The desktop is ready: showing it in place of the notice");
        }
        self.refresh_open();
        self.bump();
    }

    /// Whether a login form is up for the current connection.
    pub fn has_form(&self) -> bool {
        self.lock_form().is_some()
    }

    /// Whether the desktop can be shown at all (no notice stands in for it).
    pub fn desktop_ready(&self) -> bool {
        self.lock_notice().is_none()
    }

    fn refresh_open(&self) {
        let open = self.is_admitted() && self.desktop_ready();
        self.open.send_if_modified(|current| {
            let changed = *current != open;
            *current = open;
            changed
        });
    }

    /// Notified whenever the gate opens or closes.
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.open.subscribe()
    }

    /// Switch to PAM mode: from now on each connection starts closed and
    /// only a successful login opens it.
    pub fn require_login(&self, pam: Arc<PamAccess>, quit: UnboundedSender<ServerEvent>) {
        let host = host_name().to_string();
        if self.setup.set(LoginSetup { pam, quit, host }).is_err() {
            return;
        }
        self.required.store(true, Ordering::SeqCst);
        self.close();
    }

    /// Records whether this server forwards client input at all. When it
    /// doesn't (view-only), no login screen is offered, so a client that
    /// arrives without saved credentials is refused instead of left facing a
    /// form it can't type into.
    pub fn set_accepts_input(&self, accepts: bool) {
        self.accepts_input.store(accepts, Ordering::SeqCst);
    }

    pub fn set_certificate_fingerprint(&self, fingerprint: String) {
        let _ = self.fingerprint.set(fingerprint);
    }

    /// A new transport connection was accepted.
    pub fn connection_started(&self) {
        self.connection.fetch_add(1, Ordering::SeqCst);
        *self
            .lock_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.close();
    }

    /// The connection ended; the next one starts closed again.
    pub fn connection_ended(&self) {
        self.connection.fetch_add(1, Ordering::SeqCst);
        self.close();
    }

    fn close(&self) {
        if !self.required.load(Ordering::SeqCst) {
            return;
        }
        *self.lock_form() = None;
        self.admitted.store(false, Ordering::SeqCst);
        self.refresh_open();
    }

    /// The client's credentials were accepted: open for this connection.
    pub(crate) fn admit(&self) {
        *self.lock_form() = None;
        self.admitted.store(true, Ordering::SeqCst);
        self.refresh_open();
        if self.desktop_ready() {
            info!("Login accepted: showing the desktop");
        } else {
            info!("Login accepted: the desktop isn't ready, so the client sees why");
            self.bump();
        }
        self.issue_auto_reconnect_cookie();
        self.notify_logon();
    }

    /// Show the login form to the current connection. Returns false when no
    /// form can be drawn (no font), so the caller refuses the connection.
    pub(crate) fn present(&self, username: &str, peer_ip: IpAddr, message: Option<String>) -> bool {
        let Some(setup) = self.setup.get() else {
            return false;
        };
        if render::fonts().is_none() {
            return false;
        }
        if !self.accepts_input.load(Ordering::SeqCst) {
            warn!(
                "No login screen for {peer_ip}: this server is view-only (no input path), \
                 so the form could not be filled in. The client must send saved credentials \
                 (or an NLA login), or the server needs an input path"
            );
            return false;
        }
        let connection = self.connection.load(Ordering::SeqCst);
        let layout = keys::xkb_layout_for_klid(self.keyboard_layout.load(Ordering::SeqCst));
        *self.lock_form() = Some(LoginForm {
            connection,
            peer_ip,
            username: username.to_string(),
            secret: Zeroizing::new(String::new()),
            focus: if username.is_empty() {
                Focus::Username
            } else {
                Focus::Secret
            },
            stage: Stage::Entry,
            message: message.map(|m| (Tone::Error, m)),
            attempts: 0,
            keys: self.key_translator(layout),
            layout: Layout::default(),
        });
        self.admitted.store(false, Ordering::SeqCst);
        self.refresh_open();
        self.bump();
        info!("Login screen shown to {peer_ip}");

        let quit = setup.quit.clone();
        tokio::spawn(async move {
            tokio::time::sleep(LOGIN_TIMEOUT).await;
            let gate = gate();
            let still_waiting = gate
                .lock_form()
                .as_ref()
                .is_some_and(|form| form.connection == connection);
            if still_waiting {
                warn!("Login screen timed out for {peer_ip}; closing the connection");
                let _ = quit.send(ServerEvent::Quit("login timed out".to_string()));
            }
        });
        true
    }

    /// The client's keyboard layout, from its connection info.
    pub fn set_keyboard_layout(&self, klid: u32) {
        self.keyboard_layout.store(klid, Ordering::SeqCst);
        if let Some(form) = self.lock_form().as_mut() {
            form.keys = self.key_translator(keys::xkb_layout_for_klid(klid));
        }
    }

    fn key_translator(&self, layout: &str) -> KeyTranslator {
        let mut translator = KeyTranslator::new(layout);
        let lock_keys = *self
            .lock_keys
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(flags) = lock_keys {
            translator.translate(&KeyboardEvent::Synchronize(flags));
        }
        translator
    }

    /// A key from the client while the gate is closed.
    pub fn keyboard(&self, event: &KeyboardEvent) {
        if let KeyboardEvent::Synchronize(flags) = *event {
            *self
                .lock_keys
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(flags);
        }
        let mut guard = self.lock_form();
        let Some(form) = guard.as_mut() else {
            return;
        };
        let Some(action) = form.keys.translate(event) else {
            return;
        };
        let mut submit = false;
        match (&form.stage, action) {
            (Stage::Checking, _) => return,
            (_, KeyAction::Text(text)) => match form.focus {
                Focus::Username if matches!(form.stage, Stage::Entry) => {
                    form.username.push_str(&text);
                }
                _ => form.secret.push_str(&text),
            },
            (_, KeyAction::Backspace) => match form.focus {
                Focus::Username if matches!(form.stage, Stage::Entry) => {
                    form.username.pop();
                }
                _ => {
                    form.secret.pop();
                }
            },
            (Stage::Entry, KeyAction::NextField | KeyAction::PreviousField) => {
                form.focus = match form.focus {
                    Focus::Username => Focus::Secret,
                    Focus::Secret => Focus::Username,
                };
            }
            (Stage::Prompt { .. }, KeyAction::NextField | KeyAction::PreviousField) => return,
            (_, KeyAction::Submit) => submit = true,
            (Stage::Prompt { reply, .. }, KeyAction::Cancel) => {
                let _ = reply.try_send(None);
                form.stage = Stage::Checking;
            }
            (Stage::Entry, KeyAction::Cancel) => {
                form.secret.zeroize_clear();
                form.message = None;
            }
        }
        if submit {
            self.submit(form);
        }
        drop(guard);
        self.bump();
    }

    /// Mouse input while the gate is closed: clicks focus a field or press
    /// the button; nothing reaches the desktop.
    pub fn mouse(&self, event: &MouseEvent) {
        let MouseEvent::Button {
            x,
            y,
            button: MouseButton::Left,
            pressed: true,
        } = *event
        else {
            return;
        };
        let (x, y) = (i32::from(x), i32::from(y));
        let mut guard = self.lock_form();
        let Some(form) = guard.as_mut() else {
            return;
        };
        if !matches!(form.stage, Stage::Entry) {
            if form.layout.button.contains(x, y) && matches!(form.stage, Stage::Prompt { .. }) {
                self.submit(form);
                drop(guard);
                self.bump();
            }
            return;
        }
        if form.layout.username_box.contains(x, y) {
            form.focus = Focus::Username;
        } else if form.layout.secret_box.contains(x, y) {
            form.focus = Focus::Secret;
        } else if form.layout.button.contains(x, y) {
            self.submit(form);
        } else {
            return;
        }
        drop(guard);
        self.bump();
    }

    fn submit(&self, form: &mut LoginForm) {
        match std::mem::replace(&mut form.stage, Stage::Checking) {
            Stage::Prompt { reply, .. } => {
                let answer = std::mem::take(&mut *form.secret);
                let _ = reply.try_send(Some(Zeroizing::new(answer)));
            }
            Stage::Checking => {}
            Stage::Entry => {
                if form.username.trim().is_empty() {
                    form.stage = Stage::Entry;
                    form.focus = Focus::Username;
                    form.message = Some((Tone::Error, "Enter your user name".to_string()));
                    return;
                }
                form.message = None;
                let username = form.username.trim().to_string();
                let password = Zeroizing::new(std::mem::take(&mut *form.secret));
                self.start_pam(form.connection, form.peer_ip, username, password);
            }
        }
    }

    fn start_pam(
        &self,
        connection: u64,
        peer_ip: IpAddr,
        username: String,
        password: Zeroizing<String>,
    ) {
        let Some(setup) = self.setup.get() else {
            return;
        };
        let pam = Arc::clone(&setup.pam);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!("Login screen: no async runtime to run PAM on");
            return;
        };
        runtime.spawn(async move {
            let prompts = LoginPrompts { connection };
            let outcome = pam
                .authenticate_at_login_screen(peer_ip, username, password, prompts)
                .await;
            gate().finish_attempt(connection, outcome);
        });
    }

    fn finish_attempt(&self, connection: u64, outcome: crate::security::LoginOutcome) {
        use crate::security::LoginOutcome;

        let mut guard = self.lock_form();
        let Some(form) = guard.as_mut().filter(|form| form.connection == connection) else {
            return;
        };
        match outcome {
            LoginOutcome::Accepted => {
                drop(guard);
                self.admit();
                return;
            }
            LoginOutcome::RateLimited(wait) => {
                form.message = Some((
                    Tone::Error,
                    format!(
                        "Too many attempts. Try again in {} s",
                        wait.as_secs().max(1)
                    ),
                ));
            }
            LoginOutcome::Rejected => {
                form.attempts += 1;
                form.message = Some((Tone::Error, "Sign-in failed".to_string()));
                if form.attempts >= MAX_ATTEMPTS {
                    warn!(
                        "Login screen: {} failed attempts from {}; closing the connection",
                        form.attempts, form.peer_ip
                    );
                    if let Some(setup) = self.setup.get() {
                        let _ = setup
                            .quit
                            .send(ServerEvent::Quit("too many failed logins".to_string()));
                    }
                }
            }
            LoginOutcome::Disabled => {
                form.message = Some((
                    Tone::Error,
                    crate::security::auth::SIGN_IN_DISABLED.to_string(),
                ));
            }
            LoginOutcome::Unavailable => {
                form.message = Some((
                    Tone::Error,
                    "Sign-in is not working on the server; see its log".to_string(),
                ));
            }
        }
        form.stage = Stage::Entry;
        form.focus = Focus::Secret;
        form.secret.zeroize_clear();
        drop(guard);
        self.bump();
    }

    /// Called from PAM's conversation thread: show `label` and wait for the
    /// user's answer, or `None` if they cancel, leave or time out.
    fn ask(&self, connection: u64, label: &str, echo: bool) -> Option<Zeroizing<String>> {
        let (reply, answer) = std::sync::mpsc::sync_channel(1);
        {
            let mut guard = self.lock_form();
            let form = guard
                .as_mut()
                .filter(|form| form.connection == connection)?;
            form.stage = Stage::Prompt {
                label: label.trim().trim_end_matches(':').to_string(),
                echo,
                reply,
            };
            form.focus = Focus::Secret;
            form.secret.zeroize_clear();
        }
        self.bump();
        answer.recv_timeout(PROMPT_TIMEOUT).ok().flatten()
    }

    fn tell(&self, connection: u64, message: &str, tone: Tone) {
        let mut guard = self.lock_form();
        if let Some(form) = guard.as_mut().filter(|form| form.connection == connection) {
            form.message = Some((tone, message.trim().to_string()));
        }
        drop(guard);
        self.bump();
    }

    /// The login form, or for an admitted client the notice standing in for the desktop, as a
    /// BGRx frame, when it changed since `seen` (a generation the caller keeps). `None` when
    /// unchanged or there is nothing to draw.
    pub fn frame(&self, width: u32, height: u32, seen: &mut u64) -> Option<Vec<u8>> {
        let generation = self.generation.load(Ordering::SeqCst);
        if generation == *seen {
            return None;
        }
        let fonts = render::fonts()?;
        let mut guard = self.lock_form();
        let Some(form) = guard.as_mut() else {
            drop(guard);
            if !self.is_admitted() {
                return None;
            }
            let notice = self.lock_notice().clone()?;
            *seen = generation;
            let view = render::NoticeView {
                host: host_name(),
                title: &notice.title,
                lines: &notice.lines,
                fingerprint: self.fingerprint.get().map(String::as_str),
            };
            return Some(render::render_notice(fonts, &view, width, height));
        };
        *seen = generation;

        let (secret_label, secret_masked, busy) = match &form.stage {
            Stage::Entry => ("Password", true, false),
            Stage::Checking => ("Password", true, true),
            Stage::Prompt { label, echo, .. } => (label.as_str(), !echo, false),
        };
        let view = View {
            host: self.setup.get().map_or("", |setup| setup.host.as_str()),
            username: &form.username,
            username_editable: matches!(form.stage, Stage::Entry),
            secret_label,
            secret: &form.secret,
            secret_masked,
            focus_secret: form.focus == Focus::Secret,
            busy,
            message: form
                .message
                .as_ref()
                .map(|(tone, text)| (*tone, text.as_str())),
            fingerprint: self.fingerprint.get().map(String::as_str),
        };
        let (pixels, layout) = render::render(fonts, &view, width, height);
        form.layout = layout;
        Some(pixels)
    }

    fn bump(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    fn lock_notice(&self) -> std::sync::MutexGuard<'_, Option<Notice>> {
        self.notice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_form(&self) -> std::sync::MutexGuard<'_, Option<LoginForm>> {
        self.form
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// This computer's name, as the login form and the notices show it.
pub fn host_name() -> &'static str {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/hostname").map_or_else(
            |_| "this computer".to_string(),
            |name| name.trim().to_string(),
        )
    })
}

/// Carries PAM's questions and messages to the login form of one connection.
pub struct LoginPrompts {
    connection: u64,
}

impl LoginPrompts {
    pub fn ask(&self, label: &str, echo: bool) -> Option<Zeroizing<String>> {
        debug!("PAM prompt shown on the login screen");
        gate().ask(self.connection, label, echo)
    }

    pub fn info(&self, message: &str) {
        gate().tell(self.connection, message, Tone::Info);
    }

    pub fn error(&self, message: &str) {
        gate().tell(self.connection, message, Tone::Error);
    }
}

trait ZeroizeClear {
    fn zeroize_clear(&mut self);
}

impl ZeroizeClear for Zeroizing<String> {
    fn zeroize_clear(&mut self) {
        // Zeroizing<String> wipes on drop; replacing it drops the old value.
        *self = Zeroizing::new(String::new());
    }
}
