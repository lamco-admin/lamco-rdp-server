//! Status & Monitoring Tab
//!
//! Server status, service registry display, and live log viewer.

use iced::{
    Alignment, Element, Length,
    widget::{button, column, container, pick_list, row, scrollable, text},
};

use crate::gui::{
    message::Message,
    state::{AppState, LogLevel, ServerStatus, ServiceLevel},
    theme, widgets,
    widgets::space,
};

const LOG_LEVELS: &[&str] = &["Trace", "Debug", "Info", "Warn", "Error"];

pub fn view_status_tab(state: &AppState) -> Element<'_, Message> {
    let mut content = column![
        // Section header
        widgets::section_header("Status & Monitoring"),
        space().height(16.0),
        // About this build
        widgets::subsection_header("About This Build"),
        space().height(8.0),
        view_build_details(state),
        space().height(20.0),
        // Server Status section
        widgets::subsection_header("Server Status"),
        space().height(8.0),
        view_server_status(state),
        space().height(20.0),
        // Notifications section
        widgets::subsection_header("Notifications"),
        space().height(8.0),
        widgets::toggle_with_help(
            "Notify on Server Errors",
            state.config.notifications.on_error,
            "Desktop notification when the server reports an error (Snap and Flatpak)",
            Message::NotificationsOnErrorToggled,
        ),
        space().height(8.0),
        widgets::not_used_toggle(
            "Notify on Certificate Expiry",
            state.config.notifications.on_cert_expiry,
            widgets::NOT_USED,
        ),
        space().height(8.0),
        widgets::toggle_with_help(
            "Notify on Client Connections",
            state.config.notifications.on_connect,
            "Desktop notification when a client connects to this desktop and when it leaves (Snap and Flatpak)",
            Message::NotificationsOnConnectToggled,
        ),
        space().height(20.0),
    ]
    .spacing(4);

    // Subsystem Health section (only when health data arrives via D-Bus)
    if state.session_health.is_some() {
        content = content
            .push(widgets::subsection_header("Subsystem Health"))
            .push(space().height(8.0))
            .push(view_session_health(state))
            .push(space().height(20.0));
    }

    // Live Performance section (only when metrics are available)
    if state.live_metrics.is_some() {
        content = content
            .push(widgets::subsection_header("Live Performance"))
            .push(space().height(8.0))
            .push(view_live_performance(state))
            .push(space().height(20.0));
    }

    content = content
        .push(widgets::subsection_header(
            "Detected Capabilities & Service Registry",
        ))
        .push(space().height(8.0))
        .push(view_capabilities_section(state))
        .push(space().height(20.0))
        .push(widgets::subsection_header("Live Logs"))
        .push(space().height(8.0))
        .push(view_log_viewer(state));

    content.padding(20).into()
}

fn health_indicator(status: &str) -> (&'static str, iced::Color) {
    match status {
        "Healthy" | "healthy" => ("●", theme::colors::SUCCESS),
        "Degraded" | "degraded" => ("●", theme::colors::WARNING),
        "Failed" | "failed" | "Invalid" | "invalid" => ("●", theme::colors::ERROR),
        "NotApplicable" | "not_applicable" => ("○", theme::colors::TEXT_MUTED),
        _ => ("○", theme::colors::TEXT_MUTED),
    }
}

fn view_session_health(state: &AppState) -> Element<'_, Message> {
    let Some(ref health) = state.session_health else {
        return text("No health data").into();
    };

    let (indicator, health_color) = health_indicator(&health.overall);

    let age_secs = health.last_updated.elapsed().as_secs();
    let freshness = if age_secs < 30 { "" } else { " (stale)" };

    let mut col = column![
        row![
            text(indicator).size(16).style(move |_theme| text::Style {
                color: Some(health_color),
            }),
            text(format!("Session Health: {}{freshness}", health.overall)).size(14),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    ]
    .spacing(4);

    if !health.detail.is_empty() {
        col = col.push(
            text(&health.detail)
                .size(12)
                .style(|_theme: &iced::Theme| text::Style {
                    color: Some(theme::colors::TEXT_SECONDARY),
                }),
        );
    }

    // Per-subsystem breakdown (populated from PerformanceUpdated signal)
    let subsystems = [
        ("Video", &health.video),
        ("Input", &health.input),
        ("Clipboard", &health.clipboard),
        ("Session", &health.session),
    ];

    let has_subsystem_data = subsystems.iter().any(|(_, s)| !s.is_empty());
    if has_subsystem_data {
        let mut sub_row = row![].spacing(16);
        for (name, status) in &subsystems {
            if !status.is_empty() {
                let (dot, color) = health_indicator(status);
                sub_row = sub_row.push(
                    row![
                        text(dot)
                            .size(10)
                            .style(move |_theme| text::Style { color: Some(color) }),
                        text(format!("{name}: {status}")).size(12),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center),
                );
            }
        }
        col = col.push(space().height(2.0)).push(sub_row);
    }

    container(col.padding(12))
        .style(theme::section_container_style)
        .into()
}

fn view_live_performance(state: &AppState) -> Element<'_, Message> {
    let Some(ref metrics) = state.live_metrics else {
        return text("No metrics available").into();
    };

    let age_secs = metrics.last_updated.elapsed().as_secs();
    let (freshness, freshness_color) = if age_secs < 5 {
        ("live", theme::colors::SUCCESS)
    } else if age_secs < 30 {
        ("updating", theme::colors::WARNING)
    } else {
        ("stale", theme::colors::ERROR)
    };

    let mut col = column![
        row![
            text(format!("FPS: {}", metrics.fps)).width(Length::FillPortion(1)),
            text(format!("Latency: {:.1}ms", metrics.latency_ms)).width(Length::FillPortion(1)),
            text(format!("Queue: {}", metrics.queue_depth)).width(Length::FillPortion(1)),
        ]
        .spacing(16),
        space().height(4.0),
        row![
            text(format!("Activity: {}", metrics.activity_level)).width(Length::FillPortion(1)),
            text(format!(
                "Encoder: {}",
                if metrics.encoder_backend.is_empty() {
                    "none"
                } else {
                    &metrics.encoder_backend
                }
            ))
            .width(Length::FillPortion(1)),
            text(format!("({freshness})"))
                .width(Length::FillPortion(1))
                .style(move |_theme| text::Style {
                    color: Some(freshness_color),
                }),
        ]
        .spacing(16),
    ]
    .spacing(4);

    // Third row: encoding adaptation, bitrate, damage source
    let mut row3 = row![].spacing(16);

    if metrics.adaptation_enabled {
        row3 = row3.push(
            text(format!("QP: {} (adaptive)", metrics.current_qp)).width(Length::FillPortion(1)),
        );
    } else if metrics.current_qp > 0 {
        row3 = row3.push(text(format!("QP: {}", metrics.current_qp)).width(Length::FillPortion(1)));
    }

    if metrics.bitrate_kbps > 0 {
        row3 = row3.push(
            text(format!("Bitrate: {} kbps", metrics.bitrate_kbps)).width(Length::FillPortion(1)),
        );
    }

    if !metrics.damage_source.is_empty() {
        row3 = row3
            .push(text(format!("Damage: {}", metrics.damage_source)).width(Length::FillPortion(1)));
    }

    if metrics.sensor_count > 0 {
        row3 = row3
            .push(text(format!("Sensors: {}", metrics.sensor_count)).width(Length::FillPortion(1)));
    }

    // Only add the third row if it has content
    let row3_el: Element<'_, Message> = row3.into();
    if metrics.adaptation_enabled
        || metrics.current_qp > 0
        || metrics.bitrate_kbps > 0
        || !metrics.damage_source.is_empty()
        || metrics.sensor_count > 0
    {
        col = col.push(space().height(4.0)).push(row3_el);
    }

    // Fourth row: bandwidth estimate — only meaningful once adaptation has
    // accepted at least one sample. Shows both figures so the smoothing is
    // visibly doing its job instead of being invisible plumbing (the raw
    // sample alone is noisy by design — see BandwidthEstimator).
    if metrics.adaptation_enabled && metrics.bandwidth_kbps_filtered > 0 {
        col = col.push(space().height(4.0)).push(
            row![
                text(format!(
                    "Bandwidth: {} kbps (last sample: {})",
                    metrics.bandwidth_kbps_filtered, metrics.bandwidth_kbps_raw
                ))
                .width(Length::FillPortion(1)),
            ]
            .spacing(16),
        );
    }

    col.into()
}

fn view_server_status(state: &AppState) -> Element<'_, Message> {
    let (status_text, status_color, is_running) = match &state.server_status {
        ServerStatus::Unknown => ("Unknown", theme::colors::TEXT_MUTED, false),
        ServerStatus::Stopped => ("Stopped", theme::colors::ERROR, false),
        ServerStatus::Starting => ("Starting...", theme::colors::WARNING, false),
        ServerStatus::Running { .. } if state.login_disabled => (
            "Running, sign-in disabled (restart to re-enable)",
            theme::colors::ERROR,
            true,
        ),
        ServerStatus::Running { .. } => ("Running", theme::colors::SUCCESS, true),
        ServerStatus::Error(_) => ("Error", theme::colors::ERROR, false),
    };

    let status_details = match &state.server_status {
        ServerStatus::Running {
            connections,
            uptime,
            address,
        } => {
            let hours = uptime.as_secs() / 3600;
            let minutes = (uptime.as_secs() % 3600) / 60;
            let seconds = uptime.as_secs() % 60;
            format!(
                "Uptime: {hours}h {minutes}m {seconds}s | Connections: {connections} | Address: {address}"
            )
        }
        ServerStatus::Error(msg) => format!("Error: {msg}"),
        _ => String::new(),
    };

    container(
        column![
            row![
                text("●").size(16).style(move |_theme| text::Style {
                    color: Some(status_color),
                }),
                text(format!("Status: {status_text}")).size(16),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            if !status_details.is_empty() {
                Element::from(text(status_details).size(13).style(|_theme: &iced::Theme| {
                    text::Style {
                        color: Some(theme::colors::TEXT_SECONDARY),
                    }
                }))
            } else {
                Element::from(space().height(0.0))
            },
            space().height(12.0),
            row![
                if is_running {
                    Element::from(
                        button(text("Stop Server"))
                            .on_press(Message::StopServer)
                            .padding([8, 16])
                            .style(theme::danger_button_style),
                    )
                } else {
                    Element::from(
                        button(text("Start Server"))
                            .on_press(Message::StartServer)
                            .padding([8, 16])
                            .style(theme::primary_button_style),
                    )
                },
                space().width(8.0),
                button(text("Restart Server"))
                    .on_press(Message::RestartServer)
                    .padding([8, 16])
                    .style(theme::secondary_button_style),
            ]
            .spacing(8),
        ]
        .spacing(4)
        .padding(16),
    )
    .style(theme::section_container_style)
    .into()
}

/// Capabilities and service registry view
fn view_capabilities_section(state: &AppState) -> Element<'_, Message> {
    if let Some(ref caps) = state.detected_capabilities {
        // Pre-compute string values to avoid lifetime issues
        let portal_version_str = caps.portal_version.to_string();
        let deployment_str = caps.deployment_context.to_string();
        let xdg_runtime_str = caps.xdg_runtime_dir.display().to_string();
        let screencast_version_str = caps
            .screencast_version
            .map_or_else(|| "N/A".to_string(), |v| format!("v{v}"));
        let remote_desktop_version_str = caps
            .remote_desktop_version
            .map_or_else(|| "N/A".to_string(), |v| format!("v{v}"));
        let compositor_full = format!(
            "{} ({})",
            caps.compositor_name,
            caps.compositor_version.as_deref().unwrap_or("unknown")
        );
        // Mutter Direct API status (only shown for GNOME)
        let mutter_api_str = if caps.compositor_name == "GNOME" {
            caps.services
                .iter()
                .find(|s| s.id == "DirectCompositorAPI")
                .map_or_else(
                    || "Not probed".to_string(),
                    |s| {
                        let notes = s.notes.first().cloned().unwrap_or_default();
                        format!("{} {}", s.level_emoji, notes)
                    },
                )
        } else {
            String::new()
        };

        container(
            column![
                // System Detection subsection
                text("System Detection").size(14),
                space().height(8.0),

                container(
                    column![
                        labeled_value("Compositor:", &compositor_full),
                        labeled_value("Distribution:", &caps.distribution),
                        labeled_value("Kernel:", &caps.kernel_version),
                        space().height(8.0),
                        labeled_value("Portal Version:", &portal_version_str),
                        labeled_value("Portal Backend:", &caps.portal_backend),
                        labeled_value("ScreenCast:", &screencast_version_str),
                        labeled_value("RemoteDesktop:", &remote_desktop_version_str),
                        if !mutter_api_str.is_empty() {
                            labeled_value("Mutter API:", &mutter_api_str)
                        } else {
                            space().height(0.0).into()
                        },
                        space().height(8.0),
                        labeled_value("Deployment:", &deployment_str),
                        labeled_value("XDG_RUNTIME_DIR:", &xdg_runtime_str),
                        space().height(8.0),

                        // Quirks
                        if caps.quirks.is_empty() {
                            Element::from(text("Platform Quirks: None detected ✅").size(13))
                        } else {
                            let mut quirk_elements: Vec<Element<'_, Message>> = vec![
                                Element::from(text("Platform Quirks:").size(13)),
                            ];
                            quirk_elements.extend(caps.quirks.iter().map(|q| {
                                Element::from(
                                    text(format!("  • {} - {}", q.quirk_id, q.description))
                                        .size(12)
                                        .style(|_theme: &iced::Theme| text::Style {
                                            color: Some(theme::colors::WARNING),
                                        })
                                )
                            }));
                            Element::from(column(quirk_elements))
                        },
                        space().height(8.0),
                        labeled_value("Session Persistence:", &caps.persistence_strategy),
                    ]
                    .spacing(2)
                    .padding(12),
                )
                .style(|_theme| container::Style {
                    background: Some(iced::Background::Color(theme::colors::SURFACE_DARK)),
                    border: iced::Border {
                        radius: 4.0.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                }),

                space().height(12.0),

                row![
                    button(text("Refresh Detection"))
                        .on_press(Message::RefreshCapabilities)
                        .padding([6, 12])
                        .style(theme::secondary_button_style),
                    button(text("Export Capabilities"))
                        .on_press(Message::ExportCapabilities)
                        .padding([6, 12])
                        .style(theme::secondary_button_style),
                ]
                .spacing(8),

                space().height(16.0),

                view_capability_degradations_section(state),

                space().height(16.0),

                // Service Registry subsection
                text(format!("Service Registry ({} Services)", caps.services.len())).size(14),
                space().height(8.0),

                view_service_registry_table(&caps.services),

                space().height(8.0),

                // Summary
                text(format!(
                    "Summary: ✅ {} Guaranteed │ 🔶 {} BestEffort │ ⚠️ {} Degraded │ ❌ {} Unavailable",
                    caps.guaranteed_count,
                    caps.best_effort_count,
                    caps.degraded_count,
                    caps.unavailable_count
                ))
                .size(13),

                space().height(8.0),

                // Performance hints
                if caps.recommended_fps.is_some() || caps.recommended_codec.is_some() {
                    Element::from(column![
                        text("Performance Hints:").size(13),
                        if let Some(fps) = caps.recommended_fps {
                            Element::from(text(format!("  • Recommended FPS: {fps}")).size(12))
                        } else {
                            Element::from(space().height(0.0))
                        },
                        if let Some(ref codec) = caps.recommended_codec {
                            Element::from(text(format!("  • Recommended Codec: {codec}")).size(12))
                        } else {
                            Element::from(space().height(0.0))
                        },
                        text(format!("  • Zero-copy: {}",
                            if caps.zero_copy_available { "Available" } else { "Not available" }
                        )).size(12),
                    ])
                } else {
                    Element::from(space().height(0.0))
                },
            ]
            .spacing(4),
        )
        .padding(12)
        .style(theme::section_container_style)
        .into()
    } else {
        container(
            column![
                text("No capabilities detected yet.").size(14),
                space().height(12.0),
                button(text("Detect Capabilities"))
                    .on_press(Message::RefreshCapabilities)
                    .padding([8, 16])
                    .style(theme::primary_button_style),
                space().height(16.0),
                view_capability_degradations_section(state),
            ]
            .spacing(4)
            .padding(16),
        )
        .style(theme::section_container_style)
        .into()
    }
}

/// Live capability degradations, fetched from the running server over
/// D-Bus. Distinct from the "Platform Quirks" list above: quirks come from
/// a fresh, standalone detection pass against the server binary, while
/// these reflect the actual running session's capability state right now.
/// Renders nothing when there's nothing degraded or no server connected
/// over D-Bus, so it doesn't add visual noise to the common case.
fn view_capability_degradations_section(state: &AppState) -> Element<'_, Message> {
    if state.capability_degradations.is_empty() {
        return space().height(0.0).into();
    }

    let mut elements: Vec<Element<'_, Message>> = vec![Element::from(
        text("Capability Degradations (live):").size(14),
    )];
    elements.extend(state.capability_degradations.iter().map(|d| {
        Element::from(
            text(format!(
                "  • [{}] {}: {} — fallback: {}",
                d.subsystem, d.feature, d.reason, d.fallback
            ))
            .size(12)
            .style(|_theme: &iced::Theme| text::Style {
                color: Some(theme::colors::WARNING),
            }),
        )
    }));

    container(column(elements).spacing(2).padding(12))
        .style(|_theme| container::Style {
            background: Some(iced::Background::Color(theme::colors::SURFACE_DARK)),
            border: iced::Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}

/// Helper for labeled values
fn labeled_value(label: impl Into<String>, value: impl Into<String>) -> Element<'static, Message> {
    let label_str: String = label.into();
    let value_str: String = value.into();
    row![
        text(label_str)
            .size(13)
            .width(Length::Fixed(140.0))
            .style(|_theme: &iced::Theme| text::Style {
                color: Some(theme::colors::TEXT_SECONDARY),
            }),
        text(value_str).size(13),
    ]
    .spacing(8)
    .into()
}

/// Service registry table view
fn view_service_registry_table(
    services: &[crate::gui::state::ServiceInfo],
) -> Element<'_, Message> {
    // Header
    let header = row![
        text("Service").width(Length::FillPortion(3)).size(12),
        text("Level").width(Length::FillPortion(2)).size(12),
        text("Wayland Source")
            .width(Length::FillPortion(3))
            .size(12),
        text("RDP Cap").width(Length::FillPortion(2)).size(12),
    ]
    .spacing(8)
    .padding([4, 8]);

    // Rows
    let rows: Vec<Element<'_, Message>> = services
        .iter()
        .map(|service| {
            let level_color = match service.level {
                ServiceLevel::Guaranteed => theme::colors::GUARANTEED,
                ServiceLevel::BestEffort => theme::colors::BEST_EFFORT,
                ServiceLevel::Degraded => theme::colors::DEGRADED,
                ServiceLevel::Unavailable => theme::colors::UNAVAILABLE,
            };

            let service_row: Element<'_, Message> = row![
                text(format!("{} {}", service.level_emoji, service.name))
                    .width(Length::FillPortion(3))
                    .size(12),
                text(service.level.to_string())
                    .width(Length::FillPortion(2))
                    .size(12)
                    .style(move |_theme| text::Style {
                        color: Some(level_color),
                    }),
                text(service.wayland_source.as_deref().unwrap_or("-"))
                    .width(Length::FillPortion(3))
                    .size(12),
                text(service.rdp_capability.as_deref().unwrap_or("-"))
                    .width(Length::FillPortion(2))
                    .size(12),
            ]
            .spacing(8)
            .padding([2, 8])
            .into();

            // Add notes if present
            if service.notes.is_empty() {
                service_row
            } else {
                let notes: Vec<Element<'_, Message>> = service
                    .notes
                    .iter()
                    .map(|note| {
                        text(format!("    ↳ {note}"))
                            .size(11)
                            .style(|_theme| text::Style {
                                color: Some(theme::colors::TEXT_MUTED),
                            })
                            .into()
                    })
                    .collect();

                column![service_row].extend(notes).into()
            }
        })
        .collect();

    container(scrollable(column![header].extend(rows).spacing(2)).height(Length::Fixed(200.0)))
        .style(|_theme| container::Style {
            background: Some(iced::Background::Color(theme::colors::SURFACE_DARK)),
            border: iced::Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}

/// Log viewer component
fn view_log_viewer(state: &AppState) -> Element<'_, Message> {
    let filter_level = match state.log_filter_level {
        LogLevel::Trace => "Trace",
        LogLevel::Debug => "Debug",
        LogLevel::Info => "Info",
        LogLevel::Warn => "Warn",
        LogLevel::Error => "Error",
    };

    column![
        // Log viewer controls
        row![
            text("Filter Level:").size(13),
            pick_list(LOG_LEVELS.to_vec(), Some(filter_level), |s| {
                Message::LogFilterLevelChanged(s.to_string())
            },)
            .width(Length::Fixed(100.0)),
            space().width(Length::Fill),
            widgets::toggle_switch("Auto-scroll", state.log_auto_scroll, |_| {
                Message::ToggleLogAutoScroll
            },),
            space().width(16.0),
            button(text("Clear"))
                .on_press(Message::ClearLogs)
                .padding([4, 12])
                .style(theme::secondary_button_style),
            button(text("Export"))
                .on_press(Message::ExportLogs)
                .padding([4, 12])
                .style(theme::secondary_button_style),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
        space().height(8.0),
        // Log content
        container(
            scrollable(
                column(
                    state
                        .filtered_log_lines()
                        .map(|line| {
                            let level_color = match line.level {
                                LogLevel::Error => theme::colors::LOG_ERROR,
                                LogLevel::Warn => theme::colors::LOG_WARN,
                                LogLevel::Info => theme::colors::LOG_INFO,
                                LogLevel::Debug => theme::colors::LOG_DEBUG,
                                LogLevel::Trace => theme::colors::LOG_TRACE,
                            };

                            row![
                                text(&line.timestamp)
                                    .size(11)
                                    .width(Length::Fixed(80.0))
                                    .style(|_theme| text::Style {
                                        color: Some(theme::colors::TEXT_MUTED),
                                    }),
                                text(line.level.to_string())
                                    .size(11)
                                    .width(Length::Fixed(50.0))
                                    .style(move |_theme| text::Style {
                                        color: Some(level_color),
                                    }),
                                text(&line.message).size(11).style(|_theme| text::Style {
                                    color: Some(iced::Color::from_rgb(0.9, 0.9, 0.9)),
                                }),
                            ]
                            .spacing(8)
                            .into()
                        })
                        .collect::<Vec<_>>()
                )
                .spacing(1)
                .padding(8),
            )
            .height(Length::Fixed(250.0)),
        )
        .style(theme::log_viewer_style),
        space().height(4.0),
        text(format!(
            "Showing {} lines (filter: {} and above)",
            state.filtered_log_lines().count(),
            filter_level
        ))
        .size(11)
        .style(|_theme| text::Style {
            color: Some(theme::colors::TEXT_MUTED),
        }),
    ]
    .spacing(4)
    .into()
}

/// The GUI's and the running server's builds in full.
fn view_build_details(state: &AppState) -> Element<'_, Message> {
    let gui = crate::build_info::BuildInfo::current();
    let mut details = column![build_block("This GUI", &gui)].spacing(12);
    details = match (&state.server_build, &state.server_build_note) {
        (Some(server), _) => details.push(build_block("Running server", server)),
        (None, Some(note)) => details.push(build_note(format!(
            "Running server: Build not known, because {note}."
        ))),
        (None, None) => details.push(build_note("Running server: Not running.".to_string())),
    };
    details.into()
}

fn build_block<'a>(title: &'a str, build: &crate::build_info::BuildInfo) -> Element<'a, Message> {
    let row_of = |label: &'static str, value: String| {
        row![
            text(label)
                .size(12)
                .width(Length::Fixed(110.0))
                .style(|_theme| text::Style {
                    color: Some(theme::colors::TEXT_MUTED),
                }),
            text(value).size(12),
        ]
        .spacing(8)
    };
    let mut block = column![
        text(title).size(13),
        row_of("Release", build.version.clone()),
        row_of(
            "Commit",
            if build.dirty {
                format!("{} (built with uncommitted changes)", build.commit)
            } else {
                build.commit.clone()
            }
        ),
        row_of(
            "From release",
            match build.commits_past_release() {
                Some((tag, 0)) => format!("{tag} exactly"),
                Some((tag, n)) => format!("{n} commit(s) after {tag}"),
                None => "Not known".to_string(),
            }
        ),
        row_of("Built", build.built.clone()),
        row_of("Installed as", build.package.clone()),
    ]
    .spacing(2);
    if let Some(edition) = &build.edition {
        block = block.push(row_of("Edition", edition.clone()));
    }
    block.into()
}

fn build_note<'a>(note: String) -> Element<'a, Message> {
    text(note)
        .size(12)
        .style(|_theme| text::Style {
            color: Some(theme::colors::TEXT_MUTED),
        })
        .into()
}
