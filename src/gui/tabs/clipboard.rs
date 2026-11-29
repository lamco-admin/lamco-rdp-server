//! Clipboard Configuration Tab
//!
//! Clipboard synchronization settings, rate limiting, and MIME type filtering.

use iced::{
    Alignment, Element, Length,
    widget::{button, column, pick_list, row, text, text_input},
};

use crate::{
    config::PastedFileStorage,
    gui::{
        message::{ClipboardPreset, Message},
        state::AppState,
        theme, widgets,
        widgets::space,
    },
};

/// A storage choice with the words the tab shows for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StorageChoice(PastedFileStorage);

impl std::fmt::Display for StorageChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            PastedFileStorage::Session => "In memory, until logout",
            PastedFileStorage::Disk => "On disk",
        })
    }
}

const STORAGE_CHOICES: [StorageChoice; 2] = [
    StorageChoice(PastedFileStorage::Session),
    StorageChoice(PastedFileStorage::Disk),
];

/// What the hours field means for the storage chosen.
fn hours_help(storage: PastedFileStorage) -> &'static str {
    match storage {
        PastedFileStorage::Session => {
            "Pasted files are removed this long after the paste. 0 keeps them until logout"
        }
        PastedFileStorage::Disk => {
            "Pasted files are removed this long after the paste. 0 keeps them with no limit"
        }
    }
}

fn storage_note(storage: PastedFileStorage) -> &'static str {
    match storage {
        PastedFileStorage::Session => {
            "ⓘ Files pasted from the client are kept in memory, readable only by you, and are gone at logout, \
             so nothing pasted is written to disk. A paste too big for the memory left is refused, and the \
             server log says why. Choose On disk for larger pastes."
        }
        PastedFileStorage::Disk => {
            "ⓘ Files pasted from the client are kept in your cache folder and survive a logout. A paste too \
             big for the space left is refused, and the server log says why."
        }
    }
}

pub fn view_clipboard_tab(state: &AppState) -> Element<'_, Message> {
    // Join allowed types for text area display
    let allowed_types_text = state.config.clipboard.allowed_types.join("\n");

    column![
        // Section header
        widgets::section_header("Clipboard Configuration"),
        space().height(20.0),
        // Enable clipboard toggle
        widgets::toggle_with_help(
            "Enable Clipboard Synchronization",
            state.config.clipboard.enabled,
            "Copy/paste between client and server",
            Message::ClipboardEnabledToggled,
        ),
        space().height(16.0),
        // Maximum clipboard size
        widgets::labeled_row_with_help(
            "Maximum Size:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.max_size_mb,
                    "10",
                    80.0,
                    Message::ClipboardMaxSizeChanged,
                ),
                text(" MB"),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .into(),
            "Reject clipboard data larger than this",
        ),
        space().height(16.0),
        // Rate limiting
        widgets::labeled_row_with_help(
            "Rate Limiting:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.rate_limit,
                    "200",
                    80.0,
                    Message::ClipboardRateLimitChanged,
                ),
                text(" ms between events"),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .into(),
            "At most one desktop clipboard change per interval reaches the client; a burst \
             arrives as its last copy. 0 turns it off",
        ),
        space().height(20.0),
        // Files pasted from the client
        text("Files Pasted from the Client").size(14),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "Keep Them:",
            150.0,
            pick_list(
                STORAGE_CHOICES,
                Some(StorageChoice(state.config.clipboard.pasted_files)),
                |choice| Message::ClipboardPastedFilesChanged(choice.0),
            )
            .width(Length::Fixed(220.0))
            .into(),
            "Where the server keeps files pasted from the client",
        ),
        space().height(8.0),
        widgets::labeled_row_with_help(
            "For:",
            150.0,
            row![
                widgets::number_input(
                    &state.edit_strings.pasted_file_hours,
                    "24",
                    80.0,
                    Message::ClipboardPastedFileHoursChanged,
                ),
                text(" hours"),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .into(),
            hours_help(state.config.clipboard.pasted_files),
        ),
        space().height(8.0),
        text(storage_note(state.config.clipboard.pasted_files))
            .size(12)
            .style(|_theme| text::Style {
                color: Some(theme::colors::TEXT_MUTED),
            }),
        space().height(20.0),
        // MIME types section
        text("Allowed MIME Types (one per line, empty = all):").size(14),
        text(
            "Each type admits its kind both ways: text/plain, text/html, text/rtf, any image/ type \
             (all images) or text/uri-list (files). A kind not listed doesn't cross."
        )
        .size(12),
        space().height(8.0),
        text_input("text/plain\ntext/html\nimage/png", &allowed_types_text)
            .on_input(Message::ClipboardAllowedTypesChanged)
            .width(Length::Fill)
            .style(theme::text_input_style),
        space().height(8.0),
        text("ⓘ Leave empty to allow all clipboard formats")
            .size(12)
            .style(|_theme| text::Style {
                color: Some(theme::colors::TEXT_MUTED),
            }),
        space().height(12.0),
        // Preset buttons
        text("Quick Presets:").size(13),
        space().height(8.0),
        row![
            button(text("Text Only"))
                .on_press(Message::ClipboardPresetSelected(ClipboardPreset::TextOnly))
                .padding([6, 12])
                .style(theme::secondary_button_style),
            button(text("Text + Images"))
                .on_press(Message::ClipboardPresetSelected(
                    ClipboardPreset::TextAndImages
                ))
                .padding([6, 12])
                .style(theme::secondary_button_style),
            button(text("All Types"))
                .on_press(Message::ClipboardPresetSelected(ClipboardPreset::All))
                .padding([6, 12])
                .style(theme::secondary_button_style),
        ]
        .spacing(8),
        space().height(8.0),
        widgets::info_box(
            "• Text Only: plain text, HTML and rich text, no images or files\n\
             • Text + Images: those plus every image type, no files\n\
             • All Types: No restrictions (empty list)"
        ),
    ]
    .spacing(4)
    .padding(20)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_storage_has_its_own_label_and_help() {
        assert_ne!(
            STORAGE_CHOICES[0].to_string(),
            STORAGE_CHOICES[1].to_string()
        );
        assert!(hours_help(PastedFileStorage::Session).contains("until logout"));
        assert!(hours_help(PastedFileStorage::Disk).contains("no limit"));
        assert!(storage_note(PastedFileStorage::Session).contains("refused"));
    }

    #[test]
    fn the_hours_field_shows_the_configured_hours() {
        let mut config = crate::config::Config::default_config().unwrap_or_default();
        config.clipboard.pasted_file_hours = 6;
        let strings = crate::gui::state::EditStrings::from_config(&config);
        assert_eq!(strings.pasted_file_hours, "6");
    }
}
