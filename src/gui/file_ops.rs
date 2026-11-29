//! File Operations Module
//!
//! Loading and saving the configuration file the GUI edits.
//!
//! The GUI edits the file, not the server's effective configuration: it reads the file without the
//! `LAMCO_*` environment overrides the server applies, and it saves by changing only the values
//! the user changed in the file's own text, so comments, key order, keys this version doesn't know
//! and legacy keys survive a save.

use std::{fs, path::Path};

use crate::config::Config;

/// A config file as the GUI read it: its text, when there was a file, and what that text means.
#[derive(Debug, Clone)]
pub struct LoadedFile {
    pub config: Config,
    pub text: Option<String>,
}

/// A save that went through: where the file is now and its new text.
#[derive(Debug, Clone)]
pub struct SavedFile {
    pub path: std::path::PathBuf,
    pub text: String,
    pub config: Config,
}

/// Reads `path` for editing. A missing file is a first run and gives the defaults; a file that
/// can't be read or doesn't parse is an error, and the caller must not save over it.
pub fn load_for_editing(path: &Path) -> Result<LoadedFile, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut config = Config::default_config().unwrap_or_default();
            config.apply_sandbox_auth_default(&toml::Table::new());
            return Ok(LoadedFile { config, text: None });
        }
        Err(e) => return Err(format!("it can't be read: {e}")),
    };
    Ok(LoadedFile {
        config: parse(&text)?,
        text: Some(text),
    })
}

fn parse(text: &str) -> Result<Config, String> {
    let table: toml::Table = text
        .parse()
        .map_err(|e| format!("it isn't a valid configuration: {e}"))?;
    let mut config: Config = toml::Value::Table(table.clone())
        .try_into()
        .map_err(|e| format!("it isn't a valid configuration: {e}"))?;
    // What the server will do in a Flatpak or Snap, so the GUI shows it.
    config.apply_sandbox_auth_default(&table);
    config.migrate();
    Ok(config)
}

/// Saves `current` to `path`.
///
/// `baseline` is the configuration `original` (the file's text when it was read) stands for. Only
/// the values that differ between the two are written into that text. Without an original, the
/// changes go into the default file, under a short header. The file is replaced in one step, so a failed save
/// leaves the old file whole.
pub fn save_edits(
    baseline: &Config,
    current: &Config,
    original: Option<&str>,
    path: &Path,
) -> Result<SavedFile, String> {
    let text = match original {
        Some(original) => apply_changes(original, baseline, current)?,
        None => {
            let defaults = Config::generate_default_toml()
                .map_err(|e| format!("Couldn't build the default file: {e}"))?;
            let template = format!(
                "# Lamco RDP Server configuration\n\
                 # Written by lamco-rdp-server-gui. Comments added here are kept when it saves.\n\
                 # Documentation: https://lamco.ai/docs/config\n\n{defaults}"
            );
            let template_config = parse(&template)?;
            apply_changes(&template, &template_config, current)?
        }
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create config directory: {e}"))?;
    }
    let name = path.file_name().map_or_else(
        || "config.toml".into(),
        |n| n.to_string_lossy().into_owned(),
    );
    let staging = path.with_file_name(format!(".{name}.saving"));
    fs::write(&staging, &text).map_err(|e| format!("Failed to write config file: {e}"))?;
    fs::rename(&staging, path).map_err(|e| {
        let _ = fs::remove_file(&staging);
        format!("Failed to replace config file: {e}")
    })?;
    Ok(SavedFile {
        path: path.to_path_buf(),
        text,
        config: current.clone(),
    })
}

/// Writes into `original` every value that differs between `baseline` and `current`.
fn apply_changes(original: &str, baseline: &Config, current: &Config) -> Result<String, String> {
    let mut doc: toml_edit::DocumentMut = original
        .parse()
        .map_err(|e| format!("The file's text doesn't parse: {e}"))?;
    let before =
        toml::Table::try_from(baseline).map_err(|e| format!("Failed to serialize config: {e}"))?;
    let after =
        toml::Table::try_from(current).map_err(|e| format!("Failed to serialize config: {e}"))?;
    merge(doc.as_table_mut(), &before, &after)?;
    Ok(doc.to_string())
}

fn merge(
    doc: &mut dyn toml_edit::TableLike,
    before: &toml::Table,
    after: &toml::Table,
) -> Result<(), String> {
    let empty = toml::Table::new();
    for (key, new) in after {
        let old = before.get(key);
        if old == Some(new) {
            continue;
        }
        if let toml::Value::Table(new_table) = new {
            let old_table = match old {
                Some(toml::Value::Table(t)) => t,
                _ => &empty,
            };
            if !doc.get(key).is_some_and(toml_edit::Item::is_table_like) {
                let mut table = toml_edit::Table::new();
                table.set_implicit(true);
                doc.insert(key, toml_edit::Item::Table(table));
            }
            let Some(sub) = doc
                .get_mut(key)
                .and_then(toml_edit::Item::as_table_like_mut)
            else {
                return Err(format!("Couldn't write the section {key}"));
            };
            merge(sub, old_table, new_table)?;
        } else {
            doc.insert(key, to_item(new)?);
        }
    }
    for key in before.keys().filter(|k| !after.contains_key(*k)) {
        doc.remove(key);
    }
    Ok(())
}

fn to_item(value: &toml::Value) -> Result<toml_edit::Item, String> {
    let mut doc: toml_edit::DocumentMut = format!("v = {value}")
        .parse()
        .map_err(|e| format!("Failed to write the value {value}: {e}"))?;
    doc.as_table_mut()
        .remove("v")
        .ok_or_else(|| format!("Failed to write the value {value}"))
}

/// Keeps a copy of `path` beside it before the GUI replaces a file it couldn't read.
pub fn backup_config(path: &Path) -> Result<std::path::PathBuf, String> {
    if !path.exists() {
        return Err("Original file does not exist".to_string());
    }

    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let backup_name = format!(
        "{}.backup.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml"),
        timestamp
    );

    let backup_path = path.with_file_name(backup_name);

    fs::copy(path, &backup_path).map_err(|e| format!("Failed to create backup: {e}"))?;

    Ok(backup_path)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    const COMMENTED: &str = r#"# My server, set up by hand
config_version = 2

[server]
# keep this port: the firewall allows it
listen_addr = "0.0.0.0:3390"

[input]
use_libei = true

[clipboard]
enabled = true

[some_future_section]
knob = 7
"#;

    fn load(text: &str) -> (tempfile::TempDir, std::path::PathBuf, LoadedFile) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        let loaded = load_for_editing(&path).unwrap();
        (dir, path, loaded)
    }

    /// A save changes only what was changed: comments, unknown keys and the legacy use_libei stay.
    #[test]
    fn a_save_keeps_comments_unknown_keys_and_legacy_keys() {
        let (_dir, path, loaded) = load(COMMENTED);
        let mut edited = loaded.config.clone();
        edited.clipboard.enabled = false;
        let saved = save_edits(&loaded.config, &edited, loaded.text.as_deref(), &path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, saved.text);
        assert!(text.contains("# My server, set up by hand"));
        assert!(text.contains("# keep this port: the firewall allows it"));
        assert!(text.contains("use_libei = true"));
        assert!(!text.contains("input_protocol"));
        assert!(text.contains("[some_future_section]\nknob = 7"));
        assert!(text.contains("[clipboard]\nenabled = false"));
        assert!(text.contains(r#"listen_addr = "0.0.0.0:3390""#));
        assert!(!load_for_editing(&path).unwrap().config.clipboard.enabled);
    }

    #[test]
    fn a_save_with_no_changes_leaves_the_text_alone() {
        let (_dir, path, loaded) = load(COMMENTED);
        save_edits(
            &loaded.config,
            &loaded.config,
            loaded.text.as_deref(),
            &path,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), COMMENTED);
    }

    /// A value set in a section the file doesn't have yet adds that section.
    #[test]
    fn a_change_in_a_missing_section_adds_it() {
        let (_dir, path, loaded) = load(COMMENTED);
        let mut edited = loaded.config.clone();
        edited.audio.opus_bitrate = 96_000;
        save_edits(&loaded.config, &edited, loaded.text.as_deref(), &path).unwrap();
        let reread = load_for_editing(&path).unwrap();
        assert_eq!(reread.config.audio.opus_bitrate, 96_000);
        assert!(reread.text.unwrap().contains("# My server, set up by hand"));
    }

    /// A first save writes the default file, with its header and the user's changes in it.
    #[test]
    fn a_first_save_writes_the_commented_defaults_with_the_changes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sub").join("config.toml");
        let loaded = load_for_editing(&path).unwrap();
        assert!(loaded.text.is_none());
        let mut edited = loaded.config.clone();
        edited.clipboard.rate_limit_ms = 321;
        save_edits(&loaded.config, &edited, None, &path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.lines().any(|l| l.trim_start().starts_with('#')));
        assert_eq!(
            load_for_editing(&path)
                .unwrap()
                .config
                .clipboard
                .rate_limit_ms,
            321
        );
    }

    /// A file that doesn't parse is reported, not replaced by defaults.
    #[test]
    fn a_file_that_does_not_parse_is_an_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[server\nlisten_addr = ").unwrap();
        let err = load_for_editing(&path).unwrap_err();
        assert!(err.contains("isn't a valid configuration"), "{err}");
    }
}
