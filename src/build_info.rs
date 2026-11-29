//! Which release and which source this build came from, recorded by `build.rs` at every build.
//!
//! The same record goes into the server's startup log, its D-Bus `BuildInfo` property and the
//! GUI, so the GUI can show both its own build and the running server's, and say when they
//! differ.

use std::collections::HashMap;

/// The Community Edition notice, in the words `COMMUNITY-EDITION.md` sets for release notes.
pub const COMMUNITY_EDITION_NOTICE: &str =
    "Community Edition, free to use under the BUSL-1.1 Additional Use Grant";

/// Where the embedded Community Edition marker lives in each sandboxed package.
const FLATPAK_METAINFO: &str = "/app/share/metainfo/io.lamco.rdp-server.metainfo.xml";
const FLATPAK_MARKER: &str = r#"<value key="io.lamco.edition">Community Edition</value>"#;

/// A build's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildInfo {
    /// The release number, from Cargo.toml.
    pub version: String,
    /// The source commit, short form, or "unknown".
    pub commit: String,
    /// The tracked files had uncommitted changes when it was built.
    pub dirty: bool,
    /// `git describe` against the release tags (`v1.4.5-12-gabc...`), empty when unknown.
    pub describe: String,
    /// When it was built, in UTC.
    pub built: String,
    /// How it's installed: Flatpak, Snap, an RPM or Debian package, or built from source.
    pub package: String,
    /// The edition notice, when the build is a designated Community Edition.
    pub edition: Option<String>,
}

impl BuildInfo {
    /// This program's own build, worked out once.
    pub fn current() -> Self {
        static CURRENT: std::sync::OnceLock<BuildInfo> = std::sync::OnceLock::new();
        CURRENT.get_or_init(Self::recorded).clone()
    }

    fn recorded() -> Self {
        let package = package();
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            commit: env!("LAMCO_BUILD_COMMIT").to_string(),
            dirty: env!("LAMCO_BUILD_DIRTY") == "true",
            describe: env!("LAMCO_BUILD_DESCRIBE").to_string(),
            built: env!("LAMCO_BUILD_TIME").to_string(),
            edition: edition(&package).map(str::to_string),
            package,
        }
    }

    /// Commits past the release tag `describe` names, when it names one.
    pub fn commits_past_release(&self) -> Option<(String, u32)> {
        // v1.4.5-12-gabc123def: the tag can itself hold dashes, so read from the right.
        let mut parts = self.describe.rsplitn(3, '-');
        let _hash = parts.next()?;
        let distance = parts.next()?.parse().ok()?;
        let tag = parts.next()?.to_string();
        Some((tag, distance))
    }

    /// One line: "1.4.5, commit abc123def (modified), 12 commits after v1.4.5".
    pub fn summary(&self) -> String {
        let mut line = format!("{}, commit {}", self.version, self.commit);
        if self.dirty {
            line.push_str(" (modified)");
        }
        match self.commits_past_release() {
            Some((tag, 0)) => line.push_str(&format!(", release {tag}")),
            Some((tag, n)) => line.push_str(&format!(", {n} commit(s) after {tag}")),
            None => {}
        }
        line
    }

    /// The fields as D-Bus carries them.
    pub fn to_map(&self) -> HashMap<String, String> {
        let mut map = HashMap::from([
            ("version".to_string(), self.version.clone()),
            ("commit".to_string(), self.commit.clone()),
            ("dirty".to_string(), self.dirty.to_string()),
            ("describe".to_string(), self.describe.clone()),
            ("built".to_string(), self.built.clone()),
            ("package".to_string(), self.package.clone()),
        ]);
        if let Some(edition) = &self.edition {
            map.insert("edition".to_string(), edition.clone());
        }
        map
    }

    /// The fields from D-Bus; missing ones are empty (an older server sends none of them).
    pub fn from_map(map: &HashMap<String, String>) -> Self {
        let get = |k: &str| map.get(k).cloned().unwrap_or_default();
        Self {
            version: get("version"),
            commit: get("commit"),
            dirty: get("dirty") == "true",
            describe: get("describe"),
            built: get("built"),
            package: get("package"),
            edition: map.get("edition").cloned(),
        }
    }

    /// Whether `other` is the same build of the same source.
    pub fn same_build(&self, other: &Self) -> bool {
        self.version == other.version && self.commit == other.commit && self.dirty == other.dirty
    }
}

fn package() -> String {
    if crate::config::is_flatpak() {
        return "Flatpak".to_string();
    }
    if crate::config::is_snap() {
        return "Snap".to_string();
    }
    match env!("LAMCO_BUILD_PACKAGE") {
        "rpm" => "RPM package".to_string(),
        "deb" => "Debian package".to_string(),
        "" => "built from source".to_string(),
        other => other.to_string(),
    }
}

/// The Community Edition notice, when this build was made as one (the Flatpak manifest and
/// snapcraft.yaml set `LAMCO_EDITION`) and the package carries the embedded designation that
/// `COMMUNITY-EDITION.md` makes authoritative. A build where the two disagree shows no notice.
fn edition(package: &str) -> Option<&'static str> {
    const BUILT_AS: &str = env!("LAMCO_BUILD_EDITION");
    if !BUILT_AS.eq_ignore_ascii_case("community") {
        return None;
    }
    let marked = match package {
        "Flatpak" => std::fs::read_to_string(FLATPAK_METAINFO)
            .is_ok_and(|text| text.contains(FLATPAK_MARKER)),
        "Snap" => std::env::var_os("SNAP")
            .map(|snap| std::path::PathBuf::from(snap).join("meta/snap.yaml"))
            .and_then(|path| std::fs::read_to_string(path).ok())
            .is_some_and(|text| text.contains("Community Edition")),
        _ => false,
    };
    if !marked {
        tracing::warn!(
            "Built as a Community Edition, but the {package}'s Community Edition designation \
             wasn't found, so no edition notice is shown"
        );
    }
    marked.then_some(COMMUNITY_EDITION_NOTICE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> BuildInfo {
        BuildInfo {
            version: "1.4.6".to_string(),
            commit: "abc123def".to_string(),
            dirty: false,
            describe: "v1.4.5-12-gabc123def".to_string(),
            built: "2026-11-21 18:00 UTC".to_string(),
            package: "Flatpak".to_string(),
            edition: Some(COMMUNITY_EDITION_NOTICE.to_string()),
        }
    }

    #[test]
    fn the_summary_names_the_commit_and_its_distance_from_the_release() {
        let info = sample();
        assert_eq!(
            info.summary(),
            "1.4.6, commit abc123def, 12 commit(s) after v1.4.5"
        );
        let mut tagged = info.clone();
        tagged.describe = "v1.4.6-0-gabc123def".to_string();
        tagged.dirty = true;
        assert_eq!(
            tagged.summary(),
            "1.4.6, commit abc123def (modified), release v1.4.6"
        );
    }

    #[test]
    fn a_build_survives_the_trip_over_dbus() {
        let info = sample();
        assert_eq!(BuildInfo::from_map(&info.to_map()), info);
        let mut no_edition = info.clone();
        no_edition.edition = None;
        assert_eq!(BuildInfo::from_map(&no_edition.to_map()), no_edition);
    }

    #[test]
    fn this_build_has_an_identity() {
        let info = BuildInfo::current();
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert!(!info.commit.is_empty());
        assert!(!info.built.is_empty());
    }
}
