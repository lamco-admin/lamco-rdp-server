//! Security Configuration Tab
//!
//! TLS certificates, authentication, NLA settings.

use iced::{
    Element, Length,
    widget::{button, column, container, pick_list, row, text, text_input},
};

use crate::gui::{message::Message, state::AppState, theme, widgets, widgets::space};

/// Default authentication methods (used when capabilities not yet detected)
/// "none" is first as it's the default and always available
const DEFAULT_AUTH_METHODS: &[&str] = &["none", "pam"];

/// Get available authentication methods based on detected capabilities
///
/// Returns the list from service registry if capabilities detected,
/// otherwise falls back to the default list.
fn get_auth_methods(state: &AppState) -> Vec<&str> {
    if let Some(ref caps) = state.detected_capabilities {
        // Use dynamic list from service registry
        caps.available_auth_methods
            .iter()
            .map(std::string::String::as_str)
            .collect()
    } else {
        // Fall back to defaults until capabilities detected
        DEFAULT_AUTH_METHODS.to_vec()
    }
}

/// Get context-sensitive help text for authentication method
///
/// Provides different help based on whether PAM is available
/// (detected via service registry).
fn auth_method_help_text(state: &AppState) -> &'static str {
    if let Some(ref caps) = state.detected_capabilities {
        if caps.available_auth_methods.contains(&"pam".to_string()) {
            "PAM = system authentication, None = no password required"
        } else {
            // PAM unavailable (likely Flatpak); the server refuses to start with it
            "PAM is unavailable here and the server will not start with it. \
             None = no password required"
        }
    } else {
        // Capabilities not yet detected
        "PAM = system authentication, None = no password required"
    }
}

pub fn view_security_tab(state: &AppState) -> Element<'_, Message> {
    let in_flatpak = crate::config::is_flatpak();

    // Cert/key path widgets: read-only in Flatpak (portal-mediated selection only)
    let cert_path_widget: Element<'_, Message> = if in_flatpak {
        widgets::path_display(
            &state.edit_strings.cert_path,
            "Select certificate via Browse...",
            Message::SecurityBrowseCert,
        )
    } else {
        widgets::path_input(
            &state.edit_strings.cert_path,
            "/path/to/cert.pem",
            Message::SecurityCertPathChanged,
            Message::SecurityBrowseCert,
        )
    };

    let key_path_widget: Element<'_, Message> = if in_flatpak {
        widgets::path_display(
            &state.edit_strings.key_path,
            "Select private key via Browse...",
            Message::SecurityBrowseKey,
        )
    } else {
        widgets::path_input(
            &state.edit_strings.key_path,
            "/path/to/key.pem",
            Message::SecurityKeyPathChanged,
            Message::SecurityBrowseKey,
        )
    };

    let main_content = column![
        // Section header
        widgets::section_header("Security Configuration"),
        space().height(20.0),
        // TLS Certificate section
        text("TLS Certificate:").size(14),
        space().height(4.0),
        cert_path_widget,
        space().height(8.0),
        // Generate certificate button
        button(text("Generate Self-Signed Certificate"))
            .on_press(Message::SecurityGenerateCert)
            .padding([8, 16])
            .style(theme::secondary_button_style),
        space().height(16.0),
        // TLS Private Key section
        text("TLS Private Key:").size(14),
        space().height(4.0),
        key_path_widget,
        space().height(20.0),
        // Security Mode
        widgets::labeled_row_with_help(
            "Security Mode:",
            150.0,
            pick_list(
                security_mode_choices(&state.config.security.security_mode),
                Some(security_mode_label(&state.config.security.security_mode)),
                |label: String| Message::SecurityModeChanged(security_mode_value(&label)),
            )
            .width(Length::Fixed(220.0))
            .into(),
            "Auto: Hybrid when credentials are available, TLS otherwise. Hybrid provides NLA \
             (CredSSP). Standard RDP has no TLS, so sign-in and the screen travel unprotected. \
             Hyper-V Enhanced Session needs it, and it's safe only over vsock or loopback.",
        ),
        space().height(16.0),
        // Authentication Method
        widgets::labeled_row_with_help(
            "Authentication Method:",
            150.0,
            pick_list(
                get_auth_methods(state),
                Some(state.config.security.auth_method.as_str()),
                |s| Message::SecurityAuthMethodChanged(s.to_string()),
            )
            .width(Length::Fixed(150.0))
            .into(),
            auth_method_help_text(state),
        ),
        space().height(16.0),
        // Require TLS 1.3
        widgets::toggle_with_help(
            "Require TLS 1.3 or higher",
            state.config.security.require_tls_13,
            "Recommended for security, may block older clients",
            Message::SecurityRequireTls13Toggled,
        ),
        space().height(20.0),
        view_nla(state),
        secret_portal_row(state, in_flatpak),
    ]
    .spacing(4)
    .padding(20);

    // Certificate generation dialog overlay
    if let Some(ref cert_state) = state.cert_gen_dialog {
        let dialog = view_cert_gen_dialog(cert_state);
        // In a real implementation, this would be a modal overlay
        column![main_content, space().height(20.0), dialog].into()
    } else {
        main_content.into()
    }
}

fn view_cert_gen_dialog(cert_state: &crate::gui::state::CertGenState) -> Element<'_, Message> {
    container(
        column![
            text("Generate Self-Signed Certificate").size(18),
            space().height(16.0),
            widgets::labeled_row(
                "Common Name:",
                120.0,
                text_input("localhost", &cert_state.common_name)
                    .on_input(Message::CertGenCommonNameChanged)
                    .width(Length::Fixed(250.0))
                    .style(theme::text_input_style)
                    .into(),
            ),
            space().height(8.0),
            widgets::labeled_row(
                "Organization:",
                120.0,
                text_input("My Organization", &cert_state.organization)
                    .on_input(Message::CertGenOrganizationChanged)
                    .width(Length::Fixed(250.0))
                    .style(theme::text_input_style)
                    .into(),
            ),
            space().height(8.0),
            widgets::labeled_row(
                "Valid Days:",
                120.0,
                widgets::number_input(&cert_state.valid_days_str, "365", 100.0, |s| {
                    Message::CertGenValidDaysChanged(s)
                },),
            ),
            space().height(20.0),
            row![
                button(text("Cancel"))
                    .on_press(Message::CertGenCancel)
                    .padding([8, 16])
                    .style(theme::secondary_button_style),
                space().width(Length::Fill),
                button(text(if cert_state.generating {
                    "Generating..."
                } else {
                    "Generate"
                }))
                .on_press_maybe(if cert_state.generating {
                    None
                } else {
                    Some(Message::CertGenConfirm)
                })
                .padding([8, 16])
                .style(theme::primary_button_style),
            ]
            .spacing(10),
        ]
        .spacing(8)
        .padding(20)
        .width(Length::Fill),
    )
    .padding(2)
    .max_width(500.0)
    .style(theme::section_container_style)
    .into()
}

/// The security modes the server accepts, as the list shows them, by config value.
const SECURITY_MODES: &[(&str, &str)] = &[
    ("auto", "Auto"),
    ("tls", "TLS"),
    ("hybrid", "Hybrid (NLA)"),
    ("rdp", "Standard RDP (no TLS)"),
];

fn security_mode_label(value: &str) -> String {
    // "none" is the server's other spelling of "rdp".
    let value = if value == "none" { "rdp" } else { value };
    SECURITY_MODES
        .iter()
        .find(|(v, _)| *v == value)
        .map_or_else(|| value.to_string(), |(_, label)| (*label).to_string())
}

/// The list, with a value the GUI doesn't know shown as itself rather than as one it does.
fn security_mode_choices(current: &str) -> Vec<String> {
    let mut choices: Vec<String> = SECURITY_MODES
        .iter()
        .map(|(_, l)| (*l).to_string())
        .collect();
    let shown = security_mode_label(current);
    if !choices.contains(&shown) {
        choices.push(shown);
    }
    choices
}

fn security_mode_value(label: &str) -> String {
    SECURITY_MODES
        .iter()
        .find(|(_, l)| *l == label)
        .map_or_else(|| label.to_string(), |(v, _)| (*v).to_string())
}

/// NLA sign-in: the account clients sign in with and its password, which goes to the secret
/// store and never into the config file.
fn view_nla(state: &AppState) -> Element<'_, Message> {
    let username = state
        .config
        .security
        .credssp_credentials
        .as_ref()
        .map_or("", |c| c.username.as_str());
    let status = match &state.nla_password_stored {
        None => "Checking the secret store...".to_string(),
        Some(Ok(true)) => "A password is stored.".to_string(),
        Some(Ok(false)) => {
            "No password is stored: NLA sign-in can't succeed until one is.".to_string()
        }
        Some(Err(e)) => format!("The secret store can't be read: {e}"),
    };
    column![
        widgets::subsection_header("NLA Sign-In"),
        text(
            "With NLA (Security Mode Hybrid, or Auto with a username) clients sign in with this \
             account before they see anything. Flatpak and Snap use it by default, since PAM \
             isn't available there."
        )
        .size(12)
        .style(|_theme| text::Style {
            color: Some(theme::colors::TEXT_MUTED),
        }),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "NLA Username:",
            150.0,
            text_input("username", username)
                .on_input(Message::SecurityNlaUsernameChanged)
                .width(Length::Fixed(220.0))
                .style(theme::text_input_style)
                .into(),
            "Empty turns NLA credentials off",
        ),
        space().height(8.0),
        widgets::labeled_row(
            "NLA Password:",
            150.0,
            row![
                text_input("new password", &state.nla_password_input)
                    .secure(true)
                    .on_input(Message::SecurityNlaPasswordInput)
                    .on_submit(Message::SecurityNlaPasswordStore)
                    .width(Length::Fixed(220.0))
                    .style(theme::text_input_style),
                button(text("Store"))
                    .on_press_maybe(
                        (!state.nla_password_input.is_empty())
                            .then_some(Message::SecurityNlaPasswordStore)
                    )
                    .padding([6, 12])
                    .style(theme::secondary_button_style),
                button(text("Clear"))
                    .on_press(Message::SecurityNlaPasswordClear)
                    .padding([6, 12])
                    .style(theme::secondary_button_style),
            ]
            .spacing(8)
            .into(),
        ),
        text(status).size(12).style(|_theme| text::Style {
            color: Some(theme::colors::TEXT_MUTED),
        }),
    ]
    .spacing(4)
    .into()
}

const SECRET_PORTAL_MODES: &[&str] = &["auto", "always", "never"];

/// How the Flatpak uses the Secret portal for its restore-token key. Only the Flatpak has it.
fn secret_portal_row(state: &AppState, in_flatpak: bool) -> Element<'_, Message> {
    if !in_flatpak {
        return space().height(0.0).into();
    }
    use crate::config::SecretPortalMode;
    let current = match state.config.security.secret_portal {
        SecretPortalMode::Auto => "auto",
        SecretPortalMode::Always => "always",
        SecretPortalMode::Never => "never",
    };
    column![
        space().height(16.0),
        widgets::labeled_row_with_help(
            "Secret Portal:",
            150.0,
            pick_list(SECRET_PORTAL_MODES.to_vec(), Some(current), |s| {
                Message::SecuritySecretPortalChanged(match s {
                    "always" => SecretPortalMode::Always,
                    "never" => SecretPortalMode::Never,
                    _ => SecretPortalMode::Auto,
                })
            })
            .width(Length::Fixed(150.0))
            .into(),
            "Where the screen-sharing permission's key comes from. Auto asks the keyring and \
             waits up to 5 s; always waits for it to be unlocked; never uses a key bound to this \
             machine and shows no unlock dialog",
        ),
    ]
    .into()
}

#[cfg(test)]
mod security_mode_tests {
    use super::*;

    #[test]
    fn every_mode_the_server_accepts_has_a_choice_and_round_trips() {
        for value in ["auto", "tls", "hybrid", "rdp"] {
            assert_eq!(security_mode_value(&security_mode_label(value)), value);
        }
        assert_eq!(security_mode_label("none"), "Standard RDP (no TLS)");
    }

    #[test]
    fn an_unknown_mode_is_shown_as_itself() {
        assert!(security_mode_choices("negotiate").contains(&"negotiate".to_string()));
        assert_eq!(security_mode_label("negotiate"), "negotiate");
    }
}
