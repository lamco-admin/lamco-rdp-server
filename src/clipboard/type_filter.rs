//! `clipboard.allowed_types`: which kinds of clipboard content cross the connection.
//!
//! The setting lists MIME types. They are matched by kind, because one kind of content has many
//! names on the two sides (plain text is `text/plain`, `UTF8_STRING`, `CF_UNICODETEXT` and
//! `CF_TEXT`; files are `text/uri-list`, `x-special/gnome-copied-files` and
//! `FileGroupDescriptorW`). Listing any type of a kind lets that kind through in both directions;
//! a kind with nothing listed doesn't cross. Images go as a group: the server converts between
//! image formats, so `image/png` alone admits a client's bitmap too. Types of no known kind
//! (application markers such as `x-kde-passwordManagerHint`, and formats with no counterpart on
//! the other side) carry no content across and aren't filtered. An empty list lets everything
//! through, as before.

use lamco_clipboard_core::ClipboardFormat;

/// A kind of clipboard content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Html,
    Rtf,
    Image,
    Files,
}

impl Kind {
    const ALL: [Self; 5] = [Self::Text, Self::Html, Self::Rtf, Self::Image, Self::Files];

    /// The kind of a Linux MIME type or X11 target name.
    pub fn of_mime(mime: &str) -> Option<Self> {
        let base = mime
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match base.as_str() {
            "text/plain" | "utf8_string" | "string" | "text" | "compound_text" => Some(Self::Text),
            "text/html" => Some(Self::Html),
            "text/rtf" | "application/rtf" | "text/richtext" | "rtf" => Some(Self::Rtf),
            "text/uri-list"
            | "x-special/gnome-copied-files"
            | "application/vnd.portal.filetransfer"
            | "application/vnd.portal.files" => Some(Self::Files),
            b if b.starts_with("image/") || b == "image" => Some(Self::Image),
            _ => None,
        }
    }

    /// The kind of an RDP clipboard format, by its standard ID or its registered name.
    pub fn of_rdp(id: u32, name: Option<&str>) -> Option<Self> {
        if let Some(name) = name {
            match name {
                "FileGroupDescriptorW"
                | "FileGroupDescriptor"
                | "FileContents"
                | "Preferred DropEffect"
                | "FileName"
                | "FileNameW" => return Some(Self::Files),
                "HTML Format" => return Some(Self::Html),
                "Rich Text Format" | "RTF As Text" => return Some(Self::Rtf),
                "PNG" | "JFIF" | "GIF" | "image/png" | "image/jpeg" | "image/gif" => {
                    return Some(Self::Image);
                }
                _ => {}
            }
        }
        // MS-RDPECLIP uses the Windows standard clipboard format IDs.
        match id {
            1 | 7 | 13 | 16 => Some(Self::Text), // CF_TEXT, CF_OEMTEXT, CF_UNICODETEXT, CF_LOCALE
            2 | 3 | 8 | 14 | 17 => Some(Self::Image), // bitmap, metafile, DIB, EMF, DIBV5
            15 => Some(Self::Files),             // CF_HDROP
            _ => None,
        }
    }
}

/// The kinds `clipboard.allowed_types` lets through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeFilter {
    /// None when the list was empty: everything goes.
    allowed: Option<Vec<Kind>>,
}

impl Default for TypeFilter {
    fn default() -> Self {
        Self::allow_all()
    }
}

impl TypeFilter {
    pub fn allow_all() -> Self {
        Self { allowed: None }
    }

    /// The filter for a configured list. An entry of no known kind admits nothing: a type the
    /// server can't carry stays out whether it's listed or not.
    pub fn from_allowed_types(types: &[String]) -> Self {
        if types.iter().all(|t| t.trim().is_empty()) {
            return Self::allow_all();
        }
        let mut kinds: Vec<Kind> = types.iter().filter_map(|t| Kind::of_mime(t)).collect();
        kinds.dedup();
        Self {
            allowed: Some(kinds),
        }
    }

    pub fn restricts(&self) -> bool {
        self.allowed.is_some()
    }

    pub fn allows(&self, kind: Kind) -> bool {
        self.allowed.as_ref().is_none_or(|k| k.contains(&kind))
    }

    /// The kinds this filter keeps out, for the startup log.
    pub fn refused(&self) -> Vec<Kind> {
        Kind::ALL.into_iter().filter(|k| !self.allows(*k)).collect()
    }

    pub fn allows_mime(&self, mime: &str) -> bool {
        Kind::of_mime(mime).is_none_or(|k| self.allows(k))
    }

    pub fn allows_rdp(&self, id: u32, name: Option<&str>) -> bool {
        Kind::of_rdp(id, name).is_none_or(|k| self.allows(k))
    }

    /// The MIME types of a local offer that may be announced to the client.
    pub fn retain_mimes(&self, mimes: Vec<String>) -> Vec<String> {
        if !self.restricts() {
            return mimes;
        }
        mimes.into_iter().filter(|m| self.allows_mime(m)).collect()
    }

    /// The formats of a client's offer that may be announced on the desktop.
    pub fn retain_formats(&self, formats: Vec<ClipboardFormat>) -> Vec<ClipboardFormat> {
        if !self.restricts() {
            return formats;
        }
        formats
            .into_iter()
            .filter(|f| self.allows_rdp(f.id, f.name.as_deref()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(types: &[&str]) -> TypeFilter {
        TypeFilter::from_allowed_types(&types.iter().map(ToString::to_string).collect::<Vec<_>>())
    }

    fn format(id: u32, name: Option<&str>) -> ClipboardFormat {
        ClipboardFormat {
            id,
            name: name.map(ToString::to_string),
        }
    }

    #[test]
    fn an_empty_list_lets_everything_through() {
        for f in [filter(&[]), filter(&["", "  "])] {
            assert!(!f.restricts());
            assert!(f.allows_mime("image/png"));
            assert!(f.allows_rdp(49_000, Some("FileGroupDescriptorW")));
        }
    }

    #[test]
    fn text_only_keeps_images_html_and_files_out() {
        let f = filter(&["text/plain"]);
        assert!(f.allows_mime("text/plain;charset=utf-8"));
        assert!(f.allows_mime("UTF8_STRING"));
        assert!(!f.allows_mime("text/html"));
        assert!(!f.allows_mime("image/png"));
        assert!(!f.allows_mime("x-special/gnome-copied-files"));
        assert!(f.allows_rdp(13, None));
        assert!(!f.allows_rdp(8, None));
        assert!(!f.allows_rdp(49_234, Some("FileGroupDescriptorW")));
        assert!(!f.allows_rdp(49_235, Some("HTML Format")));
        assert_eq!(
            f.refused(),
            vec![Kind::Html, Kind::Rtf, Kind::Image, Kind::Files]
        );
    }

    #[test]
    fn markers_and_unknown_types_are_not_filtered() {
        let f = filter(&["text/plain"]);
        assert!(f.allows_mime("x-kde-passwordManagerHint"));
        assert!(f.allows_mime("SAVE_TARGETS"));
        assert!(f.allows_rdp(49_300, Some("Ole Private Data")));
    }

    #[test]
    fn one_image_type_admits_every_image_format() {
        let f = filter(&["image/png"]);
        assert!(f.allows_mime("image/jpeg"));
        assert!(f.allows_rdp(8, None));
        assert!(f.allows_rdp(17, None));
        assert!(!f.allows_mime("text/plain"), "text wasn't listed");
    }

    #[test]
    fn the_gui_presets_mean_what_they_say() {
        // TextOnly
        let f = filter(&["text/plain", "text/html", "text/uri-list"]);
        assert!(f.allows(Kind::Text) && f.allows(Kind::Html) && f.allows(Kind::Files));
        assert!(!f.allows(Kind::Image) && !f.allows(Kind::Rtf));
        // TextAndImages
        let f = filter(&[
            "text/plain",
            "text/html",
            "text/uri-list",
            "image/png",
            "image/jpeg",
        ]);
        assert!(f.allows(Kind::Image));
    }

    #[test]
    fn retain_drops_only_what_is_refused() {
        let f = filter(&["text/plain"]);
        let kept = f.retain_formats(vec![
            format(13, None),
            format(8, None),
            format(49_234, Some("FileGroupDescriptorW")),
            format(49_300, Some("Ole Private Data")),
        ]);
        let ids: Vec<u32> = kept.iter().map(|f| f.id).collect();
        assert_eq!(ids, vec![13, 49_300]);

        let mimes = f.retain_mimes(vec![
            "text/plain".into(),
            "image/png".into(),
            "x-kde-passwordManagerHint".into(),
        ]);
        assert_eq!(mimes, vec!["text/plain", "x-kde-passwordManagerHint"]);
    }

    #[test]
    fn a_listed_type_of_no_known_kind_admits_nothing() {
        let f = filter(&["application/x-foo"]);
        assert!(f.restricts());
        assert!(!f.allows(Kind::Text));
    }
}
