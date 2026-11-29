//! Server Configuration Tab
//!
//! Basic server settings: listen address, max connections, timeouts, portals.

use iced::{
    Alignment, Element, Length,
    widget::{column, row, text, text_input},
};

use crate::gui::{message::Message, state::AppState, theme, widgets, widgets::space};

pub fn view_server_tab(state: &AppState) -> Element<'_, Message> {
    column![
        // Section header
        widgets::section_header("Server Configuration"),
        space().height(20.0),
        // Listen Address
        widgets::labeled_row_with_help(
            "Listen Address:",
            150.0,
            widgets::address_input(
                &state.edit_strings.server_ip,
                &state.edit_strings.server_port,
                Message::ServerListenAddrChanged,
                Message::ServerPortChanged,
            ),
            "IP and port. Default [::] is dual-stack (IPv6 + IPv4); use 0.0.0.0 for IPv4-only.",
        ),
        space().height(16.0),
        // Maximum Connections
        widgets::labeled_row_pending_with_note(
            "Maximum Connections:",
            150.0,
            widgets::number_input(
                &state.edit_strings.max_connections,
                "10",
                100.0,
                Message::ServerMaxConnectionsChanged,
            ),
            "Not used: one session at a time. A second client takes over without authentication or once it passes NLA; with PAM it is refused.",
        ),
        space().height(16.0),
        // Session Timeout
        widgets::not_used_row(
            "Session Timeout:",
            150.0,
            Element::from(
                row![
                    widgets::number_input(
                        &state.edit_strings.session_timeout,
                        "0",
                        100.0,
                        Message::ServerSessionTimeoutChanged,
                    ),
                    text("seconds"),
                ]
                .spacing(8)
                .align_y(Alignment::Center)
            ),
            widgets::NOT_USED,
        ),
        space().height(16.0),
        // Use XDG Portals
        widgets::not_used_toggle(
            "Use XDG Desktop Portals",
            state.config.server.use_portals,
            "Not used by this version of the server, which chooses portals or a direct protocol \
             for each desktop itself.",
        ),
        space().height(16.0),
        // View-only mode
        widgets::toggle_with_help(
            "View-only mode",
            state.config.server.view_only,
            "Video streaming only. Disables input injection and clipboard. \
             Useful for monitoring, presentations, or compositors without RemoteDesktop portal.",
            Message::ServerViewOnlyToggled,
        ),
        space().height(16.0),
        widgets::toggle_with_help(
            "Ask the desktop only when a client signs in",
            state.config.server.desktop_session == "on-connect",
            "Off: the server asks for the desktop session when it starts, so the permission dialog \
             appears then. On: it asks when the first client has signed in, so nothing is asked \
             for or shared before anyone connects; after that the session stays for later \
             connections. Needs a sign-in unless the server listens on localhost.",
            Message::ServerDesktopOnConnectToggled,
        ),
        space().height(16.0),
        view_release_when_idle(state),
        widgets::toggle_with_help(
            "Unlock the desktop when a client signs in",
            state.config.server.unlock_on_sign_in,
            "GNOME stops sharing the screen while it's locked, so a lock, including the idle lock \
             once nobody's connected, would end remote access until someone unlocks it at the \
             computer. On: a client that signs in (with PAM or the NLA password) unlocks it. A \
             client already connected when the screen locks is asked to reconnect and sign in, so \
             a lock made at the computer isn't undone behind anyone's back. After Switch user, a \
             sign-in also switches back to this desktop from the login screen, never from another \
             person's session. Never with no sign-in.",
            Message::ServerUnlockOnSignInToggled,
        ),
        space().height(16.0),
        view_kde_preauth(state),
        space().height(16.0),
        widgets::toggle_with_help(
            "COSMIC: no permission dialog",
            state.config.server.prefer_no_dialog,
            "Use the route that never asks for permission (screen capture, virtual keyboard and a \
             pointer through /dev/uinput) instead of COSMIC's remote desktop dialog. Needs access \
             to /dev/uinput; with several monitors COSMIC puts the pointer on the focused one. \
             Other desktops are unaffected.",
            Message::ServerPreferNoDialogToggled,
        ),
        space().height(16.0),
        widgets::toggle_with_help(
            "UDP transport (multitransport)",
            state.config.udp_transport.enabled,
            "Offer clients a UDP sideband (MS-RDPEMT) after they connect over TCP. \
             Clients that decline or cannot reach it stay on TCP.",
            Message::ServerUdpTransportToggled,
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "UDP Bind Address:",
            150.0,
            text_input(
                &state.config.server.listen_addr,
                &state.edit_strings.udp_bind_addr,
            )
            .on_input(Message::ServerUdpBindAddrChanged)
            .width(Length::Fixed(220.0))
            .style(theme::text_input_style)
            .into(),
            "Empty uses the listen address (UDP port 3389 by default). Open it in the firewall.",
        ),
        space().height(20.0),
        // GUI Behavior section
        widgets::section_header("GUI Behavior"),
        space().height(12.0),
        // Close stops server toggle
        widgets::toggle_with_help(
            "Closing GUI stops server",
            state.close_stops_server,
            "When disabled, closing the GUI leaves the server running in the background",
            Message::ToggleCloseStopsServer,
        ),
        space().height(8.0),
        widgets::toggle_with_help(
            "Start the server when I log in",
            state.start_at_login,
            "Starts the server, without this window, each time you log in to this desktop. It uses the \
             saved configuration, so save your changes first.",
            Message::ToggleStartAtLogin,
        ),
    ]
    .spacing(8)
    .padding(20)
    .into()
}

/// The idle-release switch, which matters only when the desktop is asked for on connect.
fn view_release_when_idle(state: &AppState) -> Element<'_, Message> {
    if state.config.server.desktop_session != "on-connect" {
        return space().height(0.0).into();
    }
    column![
        widgets::toggle_with_help(
            "Let the desktop session go while nobody's connected",
            state.config.server.release_when_idle,
            "On: a minute after the last client leaves, the desktop session is closed, so the \
             desktop shows no sharing indicator while nobody's connected, and it's asked for again \
             when the next client signs in (silently, once the permission is remembered). Off, the \
             default: the session stays, so a client that reconnects finds the desktop at once.",
            Message::ServerReleaseWhenIdleToggled,
        ),
        space().height(16.0),
    ]
    .into()
}

/// KDE's pre-authorisation of remote control: A switch on a native install, the host command in
/// a sandbox, nothing off KDE.
fn view_kde_preauth(state: &AppState) -> Element<'_, Message> {
    if !crate::gui::kde_preauth::on_kde() {
        return column![].into();
    }
    if crate::config::is_sandboxed() {
        return text(format!(
            "KDE: to start the server without the Remote Control dialog, run on this computer \
             (outside the sandbox): {}",
            crate::gui::kde_preauth::HOST_COMMAND
        ))
        .size(12)
        .into();
    }
    let granted = matches!(state.kde_preauthorized, Some(Ok(true)));
    let toggle = widgets::toggle_with_help(
        "KDE: start without the permission dialog",
        granted,
        "On: KDE lets this server take remote control without its Remote Control dialog, so it \
         starts with nobody at the screen. Off: the dialog asks, and its Allow restoring choice \
         is remembered.",
        Message::ServerKdePreauthToggled,
    );
    match &state.kde_preauthorized {
        Some(Err(e)) => column![
            toggle,
            text(format!("KDE's permission store can't be read: {e}")).size(12),
        ]
        .into(),
        _ => toggle,
    }
}
