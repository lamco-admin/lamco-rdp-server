//! lamco-rdp-server - Wayland Remote Desktop Server
//!
//! Entry point for the server binary.

use anyhow::Result;
use clap::Parser;
use lamco_rdp_server::{config::Config, server::LamcoRdpServer};
use tracing::{error, info, warn};
use tracing_subscriber::{Layer as _, layer::SubscriberExt, util::SubscriberInitExt};

/// Command-line arguments for lamco-rdp-server
#[derive(Parser, Debug)]
#[command(name = "lamco-rdp-server")]
#[command(
    version,
    long_version = concat!(
        env!("CARGO_PKG_VERSION"),
        "\nCommit ",
        env!("LAMCO_BUILD_COMMIT"),
        ", uncommitted changes: ",
        env!("LAMCO_BUILD_DIRTY"),
        "\nDescribe ",
        env!("LAMCO_BUILD_DESCRIBE"),
        "\nBuilt ",
        env!("LAMCO_BUILD_TIME"),
    ),
    about = "Wayland Remote Desktop Server",
    long_about = None
)]
pub struct Args {
    /// Configuration file path
    #[arg(short, long)]
    pub config: Option<String>,

    /// Listen address
    #[arg(short, long, env = "LAMCO_RDP_LISTEN_ADDR")]
    pub listen: Option<String>,

    /// Listen port (overrides config.toml only when explicitly set)
    #[arg(short, long, env = "LAMCO_RDP_PORT")]
    pub port: Option<u16>,

    /// Verbose logging (can be specified multiple times)
    #[arg(short, long, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Log format (json|pretty|compact)
    #[arg(long, default_value = "pretty")]
    pub log_format: String,

    /// Write logs to file (in addition to stdout)
    #[arg(long)]
    pub log_file: Option<String>,

    /// Grant permission for session persistence and exit (one-time setup)
    ///
    /// Triggers the portal permission dialog, obtains a restore token,
    /// and stores it for future unattended operation. Useful for initial
    /// setup on headless systems via SSH X11 forwarding.
    #[arg(long)]
    pub grant_permission: bool,

    /// Clear all stored session tokens
    #[arg(long)]
    pub clear_tokens: bool,

    /// Store the NLA (CredSSP) password in the secret store and exit
    ///
    /// Reads the password from the terminal without echo, or from stdin when
    /// it is not a terminal. The username stays in
    /// [security].credssp_credentials in config.toml.
    #[arg(long)]
    pub set_nla_password: bool,

    /// Remove the stored NLA password and exit
    #[arg(long)]
    pub clear_nla_password: bool,

    /// Show session persistence status and exit
    ///
    /// Displays whether restore tokens are available, what deployment
    /// context is detected, and what credential storage method is in use.
    #[arg(long)]
    pub persistence_status: bool,

    /// Show detected compositor and portal capabilities and exit
    ///
    /// Useful for debugging detection issues and understanding what
    /// session strategies are available.
    #[arg(long)]
    pub show_capabilities: bool,

    /// Output format for --show-capabilities (text|json)
    ///
    /// Default is human-readable text. Use json for machine parsing,
    /// especially for integration with the GUI.
    #[arg(long, default_value = "text")]
    pub format: String,

    /// Run diagnostics and exit
    ///
    /// Tests deployment detection, portal connection, credential storage,
    /// and other components. Helpful for troubleshooting setup issues.
    #[arg(long)]
    pub diagnose: bool,

    /// Run as D-Bus service
    ///
    /// Registers the management interface on the session bus (or system bus
    /// with --system). The GUI and other tools can connect to manage the
    /// server remotely. Enables:
    /// - Status queries via D-Bus properties
    /// - Configuration management via D-Bus methods
    /// - Real-time notifications via D-Bus signals
    #[arg(long)]
    pub dbus_service: bool,

    /// Use system bus instead of session bus (requires root or polkit)
    ///
    /// Only valid with --dbus-service. For system-level services managed
    /// by systemd as a system unit.
    #[arg(long)]
    pub system: bool,

    /// Print a default config.toml to stdout and exit
    ///
    /// Generates a fully commented configuration file with all default
    /// values. Redirect to a file to use as a starting point:
    ///   lamco-rdp-server --generate-config > config.toml
    #[arg(long)]
    pub generate_config: bool,

    /// Print third-party license notices (including Cisco OpenH264) and exit
    #[arg(long)]
    pub licenses: bool,
}

#[tokio::main]
#[expect(
    clippy::expect_used,
    reason = "top-level entry point: signal handler registration must succeed"
)]
async fn main() -> Result<()> {
    let args = Args::parse();
    // Taken before anything else reads the environment: The LISTEN_* variables are cleared here.
    let activated_fds = lamco_rdp_server::transport::ActivatedFds::from_env()
        .map_err(|e| anyhow::anyhow!("Couldn't read the sockets systemd passed in: {e}"))?;

    // Generate default config and exit (no logging, no config loading)
    if args.generate_config {
        print!("{}", Config::commented_default_toml());
        return Ok(());
    }

    // Print third-party license notices and exit
    if args.licenses {
        print!("{}", lamco_rdp_server::third_party::notices());
        return Ok(());
    }

    // Resolve config path: CLI flag, then Flatpak-aware default, then /etc fallback
    let config_path = args.config.clone().unwrap_or_else(|| {
        let dir = lamco_rdp_server::config::get_cert_config_dir();
        let candidate = dir.join("config.toml");
        if candidate.exists() {
            candidate.display().to_string()
        } else {
            "/etc/lamco-rdp-server/config.toml".to_string()
        }
    });

    // Load configuration first (needed for logging settings).
    //
    // `Config::load` returns Ok with all-defaults when the file does not
    // exist (cheap path for users who haven't created a config yet). It
    // only returns Err when the file IS present but has a parse/schema
    // error — silently falling back to defaults there is dangerous: it
    // masks user mistakes (a typo in `[security]` would discard every
    // value the user wrote without any visible error). So treat Err as
    // fatal and surface the real error.
    let (mut config, config_notes) = Config::load_with_notes(&config_path).unwrap_or_else(|e| {
        eprintln!("ERROR: Failed to load config from '{config_path}': {e:#}");
        eprintln!();
        eprintln!("The file exists but its contents could not be parsed against the config schema.");
        eprintln!("Common causes: missing required fields, wrong types, deprecated keys.");
        eprintln!("Run `lamco-rdp-server --generate-config > /tmp/config.toml` to print a working default,");
        eprintln!("then diff against your file. Or pass --config /path/to/working-config.toml.");
        std::process::exit(1);
    });

    // Machine-readable output modes: skip logging banner to keep stdout clean
    let quiet_mode = args.show_capabilities && args.format == "json";

    // Initialize logging (uses config.logging, CLI args override). The returned
    // guard must live for the whole process: dropping it flushes and stops the
    // non-blocking log writer thread, so it is held here in main until exit.
    let log_guard = init_logging(&args, &config.logging, quiet_mode)?;
    for note in &config_notes {
        match note {
            lamco_rdp_server::config::LoadNote::Info(note) => info!("Config: {note}"),
            lamco_rdp_server::config::LoadNote::Warning(note) => warn!("Config: {note}"),
        }
    }

    if !quiet_mode {
        info!("════════════════════════════════════════════════════════");
        let build = lamco_rdp_server::build_info::BuildInfo::current();
        info!("  lamco-rdp-server {}", build.summary());
        info!("  Built: {}, installed as: {}", build.built, build.package);
        if let Some(edition) = &build.edition {
            info!("  {edition}");
        }
        info!(
            "  Profile: {}",
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        );
        info!("════════════════════════════════════════════════════════");
    }

    if args.show_capabilities {
        return show_capabilities(&args.format).await;
    }

    if args.persistence_status {
        return show_persistence_status().await;
    }

    if args.diagnose {
        return run_diagnostics().await;
    }

    if args.clear_tokens {
        return clear_tokens().await;
    }

    if args.set_nla_password {
        return set_nla_password().await;
    }

    if args.clear_nla_password {
        lamco_rdp_server::security::nla_password::clear().await?;
        println!("NLA password removed from the secret store");
        return Ok(());
    }

    if args.grant_permission {
        return Box::pin(grant_permission_flow()).await;
    }

    // Ensure TLS certificate material exists (self-generating a self-signed
    // pair if missing). Runs here — after logging is initialized so the
    // self-heal is visible in the log, and after the read-only subcommands
    // above have returned so a capability probe never generates certs.
    config.ensure_tls_material()?;

    lamco_rdp_server::runtime::log_startup_diagnostics();

    // Present a real application ID to the portals before the first portal call
    // (the portal fixes a connection's identity on its first request).
    lamco_rdp_server::session::portal_identity::register().await;

    // Initialize capability system (GPU, encoding, input, etc.)
    // Used by the display handler for buffer transform decisions and
    // by the D-Bus interface for capability queries.
    if let Err(e) = lamco_rdp_server::capabilities::Capabilities::initialize().await {
        warn!("Capability probing failed: {e} — proceeding with defaults");
    }

    // Auto-mitigate known-risky capability combinations. Read-only probing
    // already happened above; this is the one place capability state is
    // allowed to have a side effect, so it doesn't leak into reprobe() or
    // any other probe consumer.
    if config.capabilities.auto_mitigate_gpu_mismatch
        && lamco_rdp_server::capabilities::Capabilities::is_initialized()
    {
        let has_gpu_mismatch = lamco_rdp_server::capabilities::Capabilities::global()
            .read()
            .await
            .state
            .degradations
            .iter()
            .any(|d| {
                d.subsystem == lamco_rdp_server::capabilities::Subsystem::Encoding
                    && d.feature == "Hardware encoding GPU"
            });
        if has_gpu_mismatch {
            lamco_rdp_server::capabilities::mitigations::apply_gsk_renderer_workaround();
        }
    }

    // Apply CLI overrides to config (config already loaded above for logging)
    let mut config = config.with_overrides(args.listen.clone(), args.port);

    if lamco_rdp_server::capabilities::Capabilities::is_initialized() {
        resolve_vaapi_device(&mut config.hardware_encoding).await;
    }

    // Bridge config.toml protocol preferences → env vars for portal-generic
    config.export_protocol_env_vars();

    info!("Configuration loaded successfully");

    // Started by app-io.lamco.rdp-server.socket: systemd already listens, and the unit's
    // ListenStream= is the address. The process starts when a client connects, so "at-start"
    // would raise the permission dialog for any connection, a port scan included; the desktop
    // session waits for a sign-in instead, and the on-connect safety check below applies.
    let socket_activated = activated_fds.provides_tcp_listener();
    if socket_activated {
        lamco_rdp_server::transport::socket_activation::note_started_by_socket();
        if let Some(addr) = activated_fds.tcp_listener_addr() {
            if config.server.listen_addr != addr.to_string() {
                info!(
                    "Listening on {addr}, the socket systemd holds; server.listen_addr ({}) is \
                     used only when the server opens the port itself",
                    config.server.listen_addr
                );
            }
            config.server.listen_addr = addr.to_string();
        }
        if config.server.desktop_session == "at-start" {
            info!(
                "Started by a client connecting to the socket systemd holds: The desktop session is \
                 requested once a client has signed in, as with server.desktop_session = \
                 \"on-connect\""
            );
            config.server.desktop_session = "on-connect".to_string();
        }
    }
    tracing::debug!("Config: {:?}", config);

    // One server per user. A second start would otherwise build a capture session (and raise
    // the permission dialog) before failing to bind, then remove the first server's PID file.
    let pid_path = lamco_rdp_server::runtime::pidfile::path();
    if let Some(pid) = lamco_rdp_server::runtime::pidfile::running_server(&pid_path) {
        anyhow::bail!(
            "lamco-rdp-server is already running (PID {pid}, from {}); stop it before starting another",
            pid_path.display()
        );
    }
    if !socket_activated
        && let Ok(addr) = config.server.listen_addr.parse::<std::net::SocketAddr>()
        && let Err(e) = lamco_rdp_server::transport::listener::probe_bind(addr)
    {
        anyhow::bail!(
            "Can't listen on {addr}: {e}. Another program holds the port, or server.listen_addr needs changing"
        );
    }

    // One state for the D-Bus manager and the signal relay that keeps it current.
    let dbus_state = lamco_rdp_server::dbus::new_shared_state();
    let mut dbus_commands = None;
    let _dbus_connection = if args.dbus_service {
        info!("Starting D-Bus management interface");
        {
            let mut s = dbus_state.write().await;
            s.config_path.clone_from(&config_path);
            s.listen_address = Some(config.server.listen_addr.clone());
        }

        match lamco_rdp_server::dbus::start_service(args.system, dbus_state.clone()).await {
            Ok((conn, commands)) => {
                dbus_commands = Some(commands);
                lamco_rdp_server::startup_notice::register_dbus(conn.clone());
                info!(
                    "D-Bus service registered: {}",
                    if args.system {
                        lamco_rdp_server::dbus::SYSTEM_SERVICE_NAME
                    } else {
                        lamco_rdp_server::dbus::SERVICE_NAME
                    }
                );
                Some(conn)
            }
            Err(e) => {
                // A sandbox that refuses the bus name (Flatpak's D-Bus proxy, Snap's
                // AppArmor policy) must not take the server down with it. The GUI
                // that asked for the interface still holds the child handle and the
                // PID file, so it can stop the server without it.
                tracing::warn!(
                    "D-Bus management interface unavailable, continuing without it: {}",
                    e
                );
                None
            }
        }
    } else {
        None
    };

    info!("Initializing server");
    let metrics_endpoint = config
        .monitoring
        .metrics_endpoint
        .then(|| config.monitoring.metrics_bind.clone());
    let mut server = match Box::pin(LamcoRdpServer::new(config)).await {
        Ok(s) => s,
        Err(e) => {
            error!("{}{e:#}", lamco_rdp_server::server::START_FAILED);
            eprintln!("{}", lamco_rdp_server::runtime::format_user_error(&e));
            if e.is::<lamco_rdp_server::server::ConfigRefused>() {
                drop(log_guard);
                std::process::exit(lamco_rdp_server::server::EXIT_CONFIG_REFUSED);
            }
            return Err(e);
        }
    };
    if !activated_fds.is_empty() {
        server.use_activated_fds(activated_fds);
    }

    // Wire D-Bus signal relay if D-Bus service is active
    if let (Some(dbus_conn), Some(event_rx)) = (&_dbus_connection, server.take_event_receiver()) {
        let _relay_handle = lamco_rdp_server::dbus::events::start_signal_relay(
            dbus_conn.clone(),
            event_rx,
            dbus_state.clone(),
        );
        info!("D-Bus signal relay started");

        // DisconnectClient: this server has one session, so closing its client is a Quit to the
        // RDP server, which then waits for the next connection. The manager sends only for a
        // client it has listed.
        if let Some(mut commands) = dbus_commands.take() {
            let handle = server.rdp_handle();
            tokio::spawn(async move {
                while let Some(command) = commands.recv().await {
                    match command {
                        lamco_rdp_server::dbus::ServerCommand::DisconnectClient {
                            client_id,
                            reason,
                        } => {
                            info!(
                                "Disconnecting client {client_id} at the management interface's request: {reason}"
                            );
                            if handle.quit(reason).is_err() {
                                warn!("The server is gone; client {client_id} not disconnected");
                            }
                        }
                    }
                }
            });
        }

        // Wire health monitoring sources into D-Bus manager
        if let Some(health_sub) = server.health_subscriber()
            && let Err(e) = lamco_rdp_server::dbus::wire_health_sources(
                dbus_conn,
                server.snapshot_collector(),
                health_sub,
            )
            .await
        {
            tracing::warn!("Failed to wire health sources to D-Bus: {e}");
        }
    }

    info!("Starting server");

    // Held until the process exits; dropping it stops the endpoint.
    let _metrics_server = start_metrics_endpoint(metrics_endpoint.as_deref(), &server);

    // Kept past run(), which consumes the server, to tell a stop from a lost
    // capture session at exit.
    let session_health = server.health_subscriber();

    // Publish PID file so the GUI (and any other supervisor) can detect us
    // even when we were launched outside the GUI's process tree (systemd,
    // SSH+nohup, etc.). Without this the GUI's check_pid_file() returns
    // None and the GUI shows "Start Server" while a server is already
    // listening. Best-effort: a failure here logs but doesn't abort startup.
    if let Err(e) = lamco_rdp_server::runtime::pidfile::write(&pid_path) {
        warn!("PID file write failed at {:?}: {e:#}", pid_path);
    } else {
        info!("PID file written: {:?}", pid_path);
    }

    // Get shutdown channels BEFORE run() consumes the server.
    // Quit event closes the active RDP connection gracefully (TLS CloseNotify).
    // Broadcast breaks the outer accept loop and stops clipboard/PipeWire tasks.
    let shutdown_sender = server.shutdown_sender();
    let shutdown_broadcast = server.shutdown_broadcast();

    tokio::spawn(async move {
        // Listen for both SIGINT (Ctrl-C) and SIGTERM (systemd, GUI stop button, kill)
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            let mut sigint =
                signal(SignalKind::interrupt()).expect("failed to register SIGINT handler");
            let mut sigterm =
                signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");

            let signal_name = tokio::select! {
                _ = sigint.recv() => "SIGINT (Ctrl-C)",
                _ = sigterm.recv() => "SIGTERM",
            };

            info!("{signal_name} received, initiating graceful shutdown");
            let _ = shutdown_sender.send(ironrdp_server::ServerEvent::Quit(format!(
                "{signal_name} received"
            )));
            let _ = shutdown_broadcast.send(());
        }

        #[cfg(not(unix))]
        {
            if let Ok(()) = tokio::signal::ctrl_c().await {
                info!("Ctrl-C received, initiating graceful shutdown");
                let _ = shutdown_sender.send(ironrdp_server::ServerEvent::Quit(
                    "Ctrl-C received".to_string(),
                ));
                let _ = shutdown_broadcast.send(());
            }
        }
    });

    // IronRDP spawns the UDP multitransport accept with `spawn_local`, which
    // panics outside a `LocalSet` the moment a client takes the UDP offer.
    let run_result = Box::pin(tokio::task::LocalSet::new().run_until(server.run())).await;

    // Remove the PID file however the server exited, as long as it is still ours.
    lamco_rdp_server::runtime::pidfile::remove(&pid_path);

    // The desktop session is created once the server listens, so a Cancel in its permission
    // dialog ends run(). The packaged units don't restart on this status, so the dialog isn't put
    // back on a desktop that just declined it.
    if let Err(e) = &run_result
        && lamco_rdp_server::server::permission_declined(e)
    {
        warn!(
            "{e:#}; stopping. Start the server again to be asked again (exiting with status {})",
            lamco_rdp_server::server::EXIT_PERMISSION_DECLINED
        );
        eprintln!("The remote desktop permission was declined on the desktop; stopping.");
        drop(log_guard);
        std::process::exit(lamco_rdp_server::server::EXIT_PERMISSION_DECLINED);
    }

    // A desktop with nothing to capture through stays that way, so the packaged units don't
    // start the server again on this status: Three more tries would say the same thing.
    if let Err(e) = &run_result
        && lamco_rdp_server::server::desktop_not_shareable(e)
    {
        error!(
            "{e:#}; stopping (exiting with status {})",
            lamco_rdp_server::server::EXIT_DESKTOP_NOT_SHAREABLE
        );
        eprintln!("{}", lamco_rdp_server::runtime::format_user_error(e));
        drop(log_guard);
        std::process::exit(lamco_rdp_server::server::EXIT_DESKTOP_NOT_SHAREABLE);
    }

    if let Err(e) = run_result {
        error!("Server exited with error: {e:#}");
        eprintln!("{}", lamco_rdp_server::runtime::format_user_error(&e));
        return Err(e);
    }

    // Before the runtime and the process wind down: a live Vulkan instance makes the NVIDIA
    // driver's exit-time teardown hang.
    #[cfg(feature = "vulkan-video")]
    lamco_rdp_server::egfx::hardware::release_shared_instance();

    if session_health.is_some_and(|h| h.current().session.is_failed()) {
        warn!(
            "Server stopped because the capture session was lost; exiting with status {} so it \
             is started again",
            lamco_rdp_server::server::EXIT_SESSION_LOST
        );
        // exit() skips destructors; flush the log writer first.
        drop(log_guard);
        std::process::exit(lamco_rdp_server::server::EXIT_SESSION_LOST);
    }

    info!("Server shut down");
    Ok(())
}

/// Show detected capabilities
async fn show_capabilities(format: &str) -> Result<()> {
    // The probe asks the portal, the Secret Service and clipboard managers over
    // D-Bus, and those calls have no timeout. In a login with a session bus but
    // no graphical session the portal is activated and never answers, so a
    // diagnostic command would wait forever. The server's own start isn't
    // bounded this way: a slow portal there must not read as an absent one.
    const PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);
    let probe = async {
        let caps = lamco_rdp_server::compositor::probe_capabilities().await;
        let deployment = lamco_rdp_server::session::detect_deployment_context();
        let storage = lamco_rdp_server::session::detect_credential_storage(&deployment).await;
        (caps, deployment, storage)
    };
    let Ok((caps, deployment, (storage_method, encryption, accessible))) =
        tokio::time::timeout(PROBE_LIMIT, probe).await
    else {
        eprintln!(
            "The capability probe didn't finish within {} s: a D-Bus service (usually the portal) \
             didn't answer. Is a graphical session running for this user?",
            PROBE_LIMIT.as_secs()
        );
        std::process::exit(2);
    };
    let caps = caps.unwrap_or_else(|e| {
        eprintln!("Failed to probe capabilities: {e}");
        std::process::exit(1);
    });

    let os_release = lamco_rdp_server::compositor::detect_os_release();

    let kernel_version = std::fs::read_to_string("/proc/version")
        .ok()
        .and_then(|v| v.split_whitespace().nth(2).map(String::from))
        .unwrap_or_else(|| "unknown".to_string());

    if format == "json" {
        output_capabilities_json(
            &caps,
            &deployment,
            &storage_method,
            &encryption,
            accessible,
            os_release.as_ref(),
            &kernel_version,
        );
    } else {
        output_capabilities_text(&caps, &deployment, &storage_method, &encryption, accessible);
    }

    Ok(())
}

/// Output capabilities in JSON format for GUI integration
#[expect(
    clippy::expect_used,
    reason = "JSON serialization of known-valid struct"
)]
fn output_capabilities_json(
    caps: &lamco_rdp_server::compositor::CompositorCapabilities,
    deployment: &lamco_rdp_server::session::DeploymentContext,
    storage_method: &lamco_rdp_server::session::CredentialStorageMethod,
    _encryption: &lamco_rdp_server::session::EncryptionType,
    accessible: bool,
    os_release: Option<&lamco_rdp_server::compositor::OsRelease>,
    kernel_version: &str,
) {
    use lamco_rdp_server::services::{ServiceLevel, ServiceRegistry};
    use serde_json::json;

    let distribution = os_release.as_ref().map_or_else(
        || "Unknown".to_string(),
        |os| format!("{} {}", os.pretty_name, os.version_id),
    );

    let registry = ServiceRegistry::from_compositor(caps.clone());

    // Convert ServiceLevel to lowercase snake_case for JSON backward compat
    // (GUI expects "guaranteed", "best_effort", "degraded", "unavailable")
    fn level_str(level: ServiceLevel) -> &'static str {
        match level {
            ServiceLevel::Guaranteed => "guaranteed",
            ServiceLevel::BestEffort => "best_effort",
            ServiceLevel::Degraded => "degraded",
            ServiceLevel::Unavailable => "unavailable",
        }
    }

    let services: Vec<serde_json::Value> = registry
        .all_services()
        .iter()
        .map(|svc| {
            json!({
                "id": format!("{:?}", svc.id),
                "name": &svc.name,
                "level": level_str(svc.level),
                "wayland_source": svc.wayland_source.as_ref().map(ToString::to_string),
                "rdp_capability": svc.rdp_capability.as_ref().map(ToString::to_string),
                "notes": svc.notes.as_deref().map(|n| vec![n]).unwrap_or_default()
            })
        })
        .collect();

    let counts = registry.service_counts();
    let guaranteed = counts.guaranteed;
    let best_effort = counts.best_effort;
    let degraded = counts.degraded;
    let unavailable = counts.unavailable;

    let quirks: Vec<serde_json::Value> = caps
        .profile
        .quirks
        .iter()
        .map(|q| {
            json!({
                "id": format!("{:?}", q),
                "description": q.description(),
                "impact": "workaround"
            })
        })
        .collect();

    // Determine recommended codec based on capture method
    // Portal capture with DmaBuf support indicates EGFX capability
    let recommended_codec = if matches!(
        caps.profile.recommended_buffer_type,
        lamco_rdp_server::compositor::BufferType::DmaBuf
    ) {
        Some("avc420")
    } else {
        Some("bitmap")
    };

    let (deployment_str, linger) = match deployment {
        lamco_rdp_server::session::DeploymentContext::Native => ("native", None),
        lamco_rdp_server::session::DeploymentContext::Flatpak => ("flatpak", None),
        lamco_rdp_server::session::DeploymentContext::Snap => ("snap", None),
        lamco_rdp_server::session::DeploymentContext::SystemdUser { linger_enabled } => {
            ("systemd-user", Some(*linger_enabled))
        }
        lamco_rdp_server::session::DeploymentContext::SystemdSystem => ("systemd-system", None),
        lamco_rdp_server::session::DeploymentContext::InitD => ("initd", None),
    };

    let json = json!({
        "system": {
            "compositor": caps.compositor.to_string(),
            "compositor_version": caps.compositor.version(),
            "distribution": distribution,
            "kernel": kernel_version
        },
        "portals": {
            "version": caps.portal.version,
            "backend": caps.portal.backend,
            "screencast_version": caps.portal.version,
            "remote_desktop_version": caps.portal.version,
            "secret_version": if accessible { Some(1u32) } else { None::<u32> }
        },
        "deployment": {
            "context": deployment_str,
            "xdg_runtime_dir": std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/run/user/1000".to_string()),
            "linger": linger
        },
        "persistence": {
            "strategy": format!("{}", storage_method),
            "notes": if accessible { vec!["Credential storage accessible"] } else { vec!["Credential storage locked or unavailable"] }
        },
        "quirks": quirks,
        "services": services,
        "summary": {
            "guaranteed": guaranteed,
            "best_effort": best_effort,
            "degraded": degraded,
            "unavailable": unavailable
        },
        "hints": {
            "recommended_fps": 30,
            "recommended_codec": recommended_codec,
            "zero_copy": matches!(caps.profile.recommended_buffer_type, lamco_rdp_server::compositor::BufferType::DmaBuf)
        }
    });

    println!(
        "{}",
        serde_json::to_string_pretty(&json).expect("JSON serialization of capabilities")
    );
}

/// Output capabilities in human-readable text format
fn output_capabilities_text(
    caps: &lamco_rdp_server::compositor::CompositorCapabilities,
    deployment: &lamco_rdp_server::session::DeploymentContext,
    storage_method: &lamco_rdp_server::session::CredentialStorageMethod,
    encryption: &lamco_rdp_server::session::EncryptionType,
    accessible: bool,
) {
    println!("╔════════════════════════════════════════════════════════╗");
    println!("║         Capability Detection Report                    ║");
    println!("╚════════════════════════════════════════════════════════╝");
    println!();

    println!("Compositor: {}", caps.compositor);
    println!(
        "  Version: {}",
        caps.compositor.version().unwrap_or("unknown")
    );
    println!();

    println!("Portal: version {}", caps.portal.version);
    println!(
        "  ScreenCast: {}",
        if caps.portal.supports_screencast {
            "✅"
        } else {
            "❌"
        }
    );
    println!(
        "  RemoteDesktop: {}",
        if caps.portal.supports_remote_desktop {
            "✅"
        } else {
            "❌"
        }
    );
    println!(
        "  Clipboard: {}",
        if caps.portal.supports_clipboard {
            "✅"
        } else {
            "❌"
        }
    );
    println!(
        "  Restore tokens: {}",
        if caps.portal.version >= 4 {
            "✅ Supported"
        } else {
            "❌ Not supported (v < 4)"
        }
    );
    println!();

    println!("Deployment: {deployment}");
    println!();

    println!("Credential Storage: {storage_method}");
    println!("  Encryption: {encryption}");
    println!("  Accessible: {}", if accessible { "✅" } else { "❌" });
    println!();
}

/// Show session persistence status
async fn show_persistence_status() -> Result<()> {
    println!("╔════════════════════════════════════════════════════════╗");
    println!("║         Session Persistence Status                     ║");
    println!("╚════════════════════════════════════════════════════════╝");
    println!();

    let deployment = lamco_rdp_server::session::detect_deployment_context();
    let (storage_method, encryption, _accessible) =
        lamco_rdp_server::session::detect_credential_storage(&deployment).await;

    let token_manager = lamco_rdp_server::session::Tokens::new(storage_method).await?;

    let stored = token_manager.stored_restore_tokens().await?;
    let has_token = !stored.is_empty();

    println!("Deployment: {deployment}");
    println!("Storage: {storage_method} ({encryption})");
    println!(
        "Token Status: {}",
        if has_token {
            "✅ Available"
        } else {
            "❌ Not found"
        }
    );
    if has_token {
        println!("Stored under: {}", stored.join(", "));
    }
    let in_file = token_manager.restore_tokens_in_file();
    if !in_file.is_empty() {
        println!("In the encrypted file: {}", in_file.join(", "));
    }
    println!();

    if has_token {
        println!("✅ Server can start without permission dialog");
    } else {
        println!("⚠️  Server will show permission dialog on next start");
        println!("   Run with --grant-permission to obtain token");
    }

    Ok(())
}

/// Clear all stored tokens
async fn clear_tokens() -> Result<()> {
    println!("Clearing all stored session tokens...");

    let deployment = lamco_rdp_server::session::detect_deployment_context();
    let (storage_method, _, _) =
        lamco_rdp_server::session::detect_credential_storage(&deployment).await;

    let token_manager = lamco_rdp_server::session::Tokens::new(storage_method).await?;

    let cleared = token_manager.clear_restore_tokens().await?;

    if cleared.is_empty() {
        println!("No stored tokens found");
        return Ok(());
    }
    println!("✅ Cleared: {}", cleared.join(", "));
    println!("   Server will show permission dialog on next start");

    Ok(())
}

async fn set_nla_password() -> Result<()> {
    let password = read_secret("NLA password: ")?;
    if password.is_empty() {
        anyhow::bail!("Empty password; nothing stored");
    }
    lamco_rdp_server::security::nla_password::save(&password).await?;
    println!("NLA password stored in the secret store");
    println!("Remove any password line from [security].credssp_credentials in config.toml");
    Ok(())
}

/// Read one line from stdin, without echo when stdin is a terminal.
fn read_secret(prompt: &str) -> Result<zeroize::Zeroizing<String>> {
    use std::io::{BufRead, IsTerminal, Write};

    use nix::sys::termios::{self, LocalFlags, SetArg};

    let stdin = std::io::stdin();
    let saved = if stdin.is_terminal() {
        print!("{prompt}");
        std::io::stdout().flush()?;
        let saved = termios::tcgetattr(&stdin)?;
        let mut silent = saved.clone();
        silent.local_flags.remove(LocalFlags::ECHO);
        termios::tcsetattr(&stdin, SetArg::TCSANOW, &silent)?;
        Some(saved)
    } else {
        None
    };

    let mut line = zeroize::Zeroizing::new(String::new());
    let read = stdin.lock().read_line(&mut line);

    if let Some(saved) = saved {
        termios::tcsetattr(&stdin, SetArg::TCSANOW, &saved)?;
        println!();
    }
    read?;

    let trimmed = line.trim_end_matches(['\r', '\n']).len();
    line.truncate(trimmed);
    Ok(line)
}

/// Grant permission flow (interactive)
async fn grant_permission_flow() -> Result<()> {
    println!("╔════════════════════════════════════════════════════════╗");
    println!("║         Permission Grant Flow                          ║");
    println!("╚════════════════════════════════════════════════════════╝");
    println!();
    println!("This will:");
    println!("  1. Trigger portal permission dialog");
    println!("  2. Obtain restore token after you grant permission");
    println!("  3. Store token securely for future use");
    println!("  4. Exit (server will not start)");
    println!();
    println!("When the dialog appears, click 'Allow' to grant permission.");
    println!();

    let config = Config::default_config()?;

    info!("Creating server to obtain permission...");
    let mut server = Box::pin(LamcoRdpServer::new(config)).await?;
    Box::pin(server.attach_desktop_now()).await?;

    println!();
    println!("✅ Permission granted and token stored!");
    println!("   Server can now start unattended via:");
    println!("   • systemctl --user start app-io.lamco.rdp-server");
    println!("   • Or just: lamco-rdp-server");

    Ok(())
}

/// Run diagnostic checks
async fn run_diagnostics() -> Result<()> {
    println!("╔════════════════════════════════════════════════════════╗");
    println!("║         Diagnostic Report                              ║");
    println!("╚════════════════════════════════════════════════════════╝");
    println!();

    // Test 1: Wayland session
    print!("[  ] Wayland session... ");
    if std::env::var("WAYLAND_DISPLAY").is_ok() {
        println!("✅");
    } else {
        println!("❌ Not in Wayland session");
    }

    // Test 2: D-Bus session
    print!("[  ] D-Bus session bus... ");
    match zbus::Connection::session().await {
        Ok(_) => println!("✅"),
        Err(e) => println!("❌ {e}"),
    }

    // Test 3: Compositor detection
    print!("[  ] Compositor identification... ");
    let compositor = lamco_rdp_server::compositor::identify_compositor();
    if matches!(
        compositor,
        lamco_rdp_server::compositor::CompositorType::Unknown { .. }
    ) {
        println!("⚠️  Unknown (using generic support)");
    } else {
        println!("✅ {compositor}");
    }

    // Test 4: Portal connection
    print!("[  ] Portal connection... ");
    match lamco_rdp_server::compositor::probe_capabilities().await {
        Ok(caps) => {
            if caps.portal.supports_screencast && caps.portal.supports_remote_desktop {
                println!("✅ v{}", caps.portal.version);
            } else {
                println!("⚠️  Partial support");
            }
        }
        Err(e) => println!("❌ {e}"),
    }

    // Test 5: Deployment detection
    print!("[  ] Deployment context... ");
    let deployment = lamco_rdp_server::session::detect_deployment_context();
    println!("✅ {deployment}");

    // Test 6: Credential storage
    print!("[  ] Credential storage... ");
    let (method, encryption, accessible) =
        lamco_rdp_server::session::detect_credential_storage(&deployment).await;
    if accessible {
        println!("✅ {method} ({encryption})");
    } else {
        println!("⚠️  {method} (locked)");
    }

    // Test 7: Token availability
    print!("[  ] Restore token... ");
    let token_manager = lamco_rdp_server::session::Tokens::new(method).await?;
    if !token_manager.stored_restore_tokens().await?.is_empty() {
        println!("✅ Available");
    } else {
        println!("❌ Not found");
    }

    // Test 8: machine-id
    print!("[  ] Machine ID... ");
    if std::path::Path::new("/etc/machine-id").exists() {
        println!("✅ Available");
    } else if std::path::Path::new("/var/lib/dbus/machine-id").exists() {
        println!("✅ Available (fallback location)");
    } else {
        println!("⚠️  Not found (will use hostname)");
    }

    println!();
    println!("SUMMARY:");
    println!("  Run --show-capabilities for detailed capability report");
    println!("  Run --persistence-status for session persistence details");

    Ok(())
}

/// Point `vaapi_device = "auto"` at the render node the startup probe found
/// with H.264 encode; with a virtual display GPU that is rarely renderD128.
/// An explicit device is kept, but if encoding is on and the probe found
/// the encoder elsewhere, say so now rather than at the first connection.
async fn resolve_vaapi_device(hw: &mut lamco_rdp_server::config::types::HardwareEncodingConfig) {
    use lamco_rdp_server::capabilities::{Capabilities, probes::EncoderBackendType};

    let probed = Capabilities::global()
        .read()
        .await
        .state
        .encoding
        .backends
        .iter()
        .find(|b| matches!(b.backend_type, EncoderBackendType::VaApi { .. }))
        .and_then(|b| b.device.clone());

    match probed {
        Some(device) if hw.vaapi_device_is_auto() => {
            info!("VA-API device: auto -> {device}");
            hw.vaapi_device = std::path::PathBuf::from(device);
        }
        Some(device) if hw.enabled && hw.vaapi_device != std::path::Path::new(&device) => {
            warn!(
                "hardware_encoding.vaapi_device is {} but VA-API H.264 encode was found on {device}; \
                 set vaapi_device = \"auto\" or \"{device}\" to use it",
                hw.vaapi_device.display()
            );
        }
        None if hw.vaapi_device_is_auto() && hw.enabled => {
            info!("VA-API device: auto, but the startup probe found no VA-API H.264 encoder");
        }
        _ => {}
    }
}

fn init_logging(
    args: &Args,
    logging_config: &lamco_rdp_server::config::types::LoggingConfig,
    quiet_mode: bool,
) -> Result<Vec<tracing_appender::non_blocking::WorkerGuard>> {
    use std::fs::{self, File};

    // Quiet mode: suppress all logs so stdout stays clean for machine-readable output
    let log_level = if quiet_mode {
        "error"
    } else if args.verbose > 0 {
        // CLI -v flag overrides config
        match args.verbose {
            1 => "debug",
            _ => "trace",
        }
    } else {
        match logging_config.level.as_str() {
            "trace" | "debug" | "info" | "warn" | "error" => logging_config.level.as_str(),
            _ => "info", // Invalid value, fallback to info
        }
    };

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(lamco_rdp_server::config::log_filter_directives(
            log_level,
        ))
    });

    // Failures below happen before the tracing subscriber is initialized (it's
    // initialized further down using log_file, computed here), so tracing::warn!
    // would be silently dropped if called inline. eprintln! keeps the failure
    // visible immediately on stderr; the same text is replayed through tracing
    // once the subscriber is live so it reaches the GUI's log panel with correct
    // WARN classification instead of being swallowed as unlabeled stderr text.
    let mut deferred_warnings: Vec<String> = Vec::new();

    // CLI --log-file overrides config.log_dir.
    // In Flatpak, always log to the sandbox data directory even if log_dir isn't
    // explicitly configured — the GUI shows this path as the fixed log location.
    let log_file_path: Option<String> = if let Some(cli_path) = &args.log_file {
        Some(cli_path.clone())
    } else {
        let resolved = if logging_config.log_dir.is_some() || lamco_rdp_server::config::is_flatpak()
        {
            Some(lamco_rdp_server::config::resolve_log_dir(
                &logging_config.log_dir,
            ))
        } else {
            None
        };

        if let Some(log_dir) = resolved {
            if let Err(e) = fs::create_dir_all(&log_dir) {
                let msg = format!("Cannot create log directory {}: {e}", log_dir.display());
                eprintln!("Warning: {msg}");
                deferred_warnings.push(msg);
                None
            } else {
                let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
                Some(
                    log_dir
                        .join(format!("lamco-rdp-server-{timestamp}.log"))
                        .display()
                        .to_string(),
                )
            }
        } else {
            None
        }
    };

    // If log file is specified, write to both stdout and file
    // Gracefully fall back to stdout-only if file creation fails (e.g. read-only filesystem in Flatpak)
    let log_file = log_file_path
        .as_ref()
        .and_then(|path| match File::create(path) {
            Ok(f) => Some((f, path.clone())),
            Err(e) => {
                let msg = format!("Cannot create log file {path:?}: {e} — logging to console only");
                eprintln!("Warning: {msg}");
                deferred_warnings.push(msg);
                None
            }
        });

    // Offload file writes to a dedicated thread so no application thread ever
    // blocks on log I/O. At trace volume on a slow disk, the kernel's periodic
    // dirty-page writeback would otherwise stall every thread mid-write(),
    // freezing capture and dispatch together for hundreds of milliseconds.
    //
    // The console copy beside the file gets the same treatment. Its stdout can
    // be a file on that disk (the test harness), a pipe the GUI reads, or the
    // journal, and a blocked write there stalls every thread just as a blocked
    // file write does. The file is the complete log, so the copy may drop lines
    // under a flood. Without a log file, stdout is the log and stays synchronous.
    // Each output takes the configured filter itself rather than the whole subscriber: The UDP
    // report beside them reads IronRDP's UDP events at debug level whatever that filter allows,
    // and says what they mean at INFO (runtime::udp_report).
    let log_guards;
    if let Some((file, ref log_file_path)) = log_file {
        let (file_writer, guard) = tracing_appender::non_blocking(file);
        let (stdout_writer, stdout_guard) = tracing_appender::non_blocking(std::io::stdout());
        log_guards = vec![guard, stdout_guard];
        match args.log_format.as_str() {
            "json" => {
                let outputs = tracing_subscriber::fmt::layer()
                    .json()
                    .with_writer(stdout_writer)
                    .and_then(
                        tracing_subscriber::fmt::layer()
                            .json()
                            .with_writer(file_writer.clone())
                            .with_ansi(false),
                    );
                tracing_subscriber::registry()
                    .with(outputs.with_filter(env_filter))
                    .with(lamco_rdp_server::runtime::udp_report::layer())
                    .init();
            }
            "compact" => {
                let outputs = tracing_subscriber::fmt::layer()
                    .compact()
                    .with_writer(stdout_writer)
                    .and_then(
                        tracing_subscriber::fmt::layer()
                            .compact()
                            .with_writer(file_writer.clone())
                            .with_ansi(false),
                    );
                tracing_subscriber::registry()
                    .with(outputs.with_filter(env_filter))
                    .with(lamco_rdp_server::runtime::udp_report::layer())
                    .init();
            }
            _ => {
                let outputs = tracing_subscriber::fmt::layer()
                    .pretty()
                    .with_writer(stdout_writer)
                    .and_then(
                        tracing_subscriber::fmt::layer()
                            .with_writer(file_writer.clone())
                            .with_ansi(false),
                    );
                tracing_subscriber::registry()
                    .with(outputs.with_filter(env_filter))
                    .with(lamco_rdp_server::runtime::udp_report::layer())
                    .init();
            }
        }
        info!("Logging to file: {}", log_file_path);
    } else {
        log_guards = Vec::new();
        match args.log_format.as_str() {
            "json" => {
                tracing_subscriber::registry()
                    .with(
                        tracing_subscriber::fmt::layer()
                            .json()
                            .with_filter(env_filter),
                    )
                    .with(lamco_rdp_server::runtime::udp_report::layer())
                    .init();
            }
            "compact" => {
                tracing_subscriber::registry()
                    .with(
                        tracing_subscriber::fmt::layer()
                            .compact()
                            .with_filter(env_filter),
                    )
                    .with(lamco_rdp_server::runtime::udp_report::layer())
                    .init();
            }
            _ => {
                tracing_subscriber::registry()
                    .with(
                        tracing_subscriber::fmt::layer()
                            .pretty()
                            .with_filter(env_filter),
                    )
                    .with(lamco_rdp_server::runtime::udp_report::layer())
                    .init();
            }
        }
    }

    // Replay pre-init failures now that the subscriber is live, so they carry
    // correct WARN severity instead of being indistinguishable stderr text.
    for msg in deferred_warnings {
        warn!("{msg}");
    }

    Ok(log_guards)
}

/// The HTTP metrics endpoint, when `monitoring.metrics_endpoint` asks for it. A bind failure is
/// logged and the server runs without it.
#[cfg(feature = "metrics-server")]
fn start_metrics_endpoint(
    bind: Option<&str>,
    server: &LamcoRdpServer,
) -> Option<lamco_rdp_server::metrics_server::MetricsServer> {
    let bind = bind?;
    let Some(health) = server.health_subscriber() else {
        warn!("Metrics endpoint not started: this session has no health monitor");
        return None;
    };
    match lamco_rdp_server::metrics_server::MetricsServer::start(
        bind,
        server.metrics(),
        server.snapshot_collector(),
        health.watch(),
    ) {
        Ok(endpoint) => Some(endpoint),
        Err(e) => {
            warn!("Metrics endpoint not started on {bind}: {e}");
            None
        }
    }
}

#[cfg(not(feature = "metrics-server"))]
fn start_metrics_endpoint(bind: Option<&str>, _server: &LamcoRdpServer) -> Option<()> {
    if let Some(bind) = bind {
        warn!(
            "monitoring.metrics_endpoint is on, but this build has no metrics endpoint \
             (the metrics-server feature); nothing listens on {bind}"
        );
    }
    None
}
