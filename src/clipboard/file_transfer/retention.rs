//! Where pasted files are kept, and for how long.
//!
//! A file pasted from the client is kept for `clipboard.pasted_file_hours` (default 24) and only the
//! age sweep, a logout, or a shortage of room removes it. Nothing is deleted when the client
//! disconnects, when a new paste replaces the clipboard, or when the server restarts: an app that
//! keeps pointing at a pasted file, instead of copying it, must still find it. Each paste gets its
//! own numbered folder, so a later paste of a different file with the same name never replaces one
//! an app still points at.
//!
//! `clipboard.pasted_files` chooses the storage:
//!
//! - `session` (default): the user's runtime directory, in memory, readable only by the user and
//!   emptied at logout. Nothing pasted reaches the disk. The Flatpak uses its own folder there
//!   (`/run/user/<uid>/app/<app-id>`) and the Snap its own (`/run/user/<uid>/snap.<name>`), both the
//!   same path inside and outside the sandbox.
//! - `disk`: the user's cache folder (the Flatpak's and the Snap's own), so pasted files outlive a
//!   logout.
//!
//! A file is kept only if the folder has room for it while leaving a reserve free; when it doesn't,
//! the oldest pastes go first, as long as removing them would make the room. Session storage never
//! falls back to the disk: a sandboxed package must stage a file to paste it, so a file too large
//! for memory can't be pasted there, and the server says so; disk storage takes larger files.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use tracing::{debug, info, warn};

use crate::config::PastedFileStorage;

/// How often a running server sweeps out expired pastes.
const SWEEP_EVERY: Duration = Duration::from_mins(15);

/// Free space a paste must leave behind: this much, or a tenth of the filesystem if that's more.
const MIN_RESERVE: u64 = 64 * 1024 * 1024;

/// The file in a paste folder listing its Documents portal documents, one ID per line.
pub const DOCUMENTS_INDEX: &str = ".documents";

/// The pasted-file folders of this install, and the rules for keeping them.
#[derive(Debug, Clone)]
pub struct PasteStore {
    /// Where pastes go.
    root: PathBuf,
    storage: PastedFileStorage,
    hours: u32,
}

/// The folder chosen for one paste.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteDir {
    pub number: u64,
    pub path: PathBuf,
}

fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
}

fn disk_root() -> Option<PathBuf> {
    if crate::config::is_flatpak() {
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                let home = std::env::var_os("HOME")?;
                let app = std::env::var_os("FLATPAK_ID")?;
                Some(PathBuf::from(home).join(".var/app").join(app).join("cache"))
            })?;
        return Some(cache.join("lamco-rdp-server").join("clipboard-files"));
    }
    if crate::config::is_snap() {
        return std::env::var_os("SNAP_USER_COMMON")
            .map(|common| PathBuf::from(common).join("clipboard-files"));
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(dirs::cache_dir)?;
    Some(cache.join("lamco-rdp-server").join("clipboard-files"))
}

fn session_root() -> Option<PathBuf> {
    let runtime = runtime_dir()?;
    if crate::config::is_flatpak() {
        // The Flatpak's own runtime folder, which the host sees at the same path. A sandboxed app
        // can't write to the runtime directory itself.
        let app = std::env::var_os("FLATPAK_ID")?;
        return Some(runtime.join("app").join(app).join("clipboard-files"));
    }
    if crate::config::is_snap() {
        // A Snap's XDG_RUNTIME_DIR is already its own folder (/run/user/<uid>/snap.<name>).
        return Some(runtime.join("clipboard-files"));
    }
    Some(runtime.join("lamco-rdp-server").join("clipboard-files"))
}

impl PasteStore {
    /// The store for this install and configuration. None when no suitable folder exists (no
    /// runtime directory for session storage, no home for disk storage).
    pub fn for_install(storage: PastedFileStorage, hours: u32) -> Option<Self> {
        let root = match storage {
            PastedFileStorage::Session => session_root()?,
            PastedFileStorage::Disk => disk_root()?,
        };
        Some(Self {
            root,
            storage,
            hours,
        })
    }

    #[cfg(test)]
    pub(crate) fn at(root: PathBuf, storage: PastedFileStorage, hours: u32) -> Self {
        Self {
            root,
            storage,
            hours,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn storage(&self) -> PastedFileStorage {
        self.storage
    }

    /// Creates the root (readable by the user only) and sweeps out expired pastes.
    pub fn prepare(&self) {
        if let Err(e) = create_private_dir(&self.root) {
            warn!("Couldn't create {}: {e}", self.root.display());
        }
        self.sweep();
        info!(
            "Pasted files: kept {} in {} ({} storage)",
            match (self.storage, self.hours) {
                (PastedFileStorage::Session, 0) => "until logout".to_string(),
                (PastedFileStorage::Disk, 0) => "with no time limit".to_string(),
                (_, h) => format!("for {h} hour(s)"),
            },
            self.root.display(),
            self.storage
        );
    }

    /// The folder for a new paste of `bytes`, making room by removing the oldest pastes when the
    /// root is short of it. None when it can't be made to fit: the paste is refused, and nothing
    /// falls back to another folder (session storage keeps pasted files off the disk).
    pub fn new_paste(&self, bytes: u64) -> Option<PasteDir> {
        if !make_room(&self.root, bytes) {
            warn!(
                "A paste of {bytes} bytes doesn't fit in {} ({} storage), so it can't be kept{}",
                self.root.display(),
                self.storage,
                if self.storage == PastedFileStorage::Session {
                    "; clipboard.pasted_files = \"disk\" keeps larger pastes"
                } else {
                    ""
                }
            );
            return None;
        }
        match new_numbered_dir(&self.root) {
            Ok((number, path)) => Some(PasteDir { number, path }),
            Err(e) => {
                warn!(
                    "Couldn't create a folder for a paste in {}: {e}",
                    self.root.display()
                );
                None
            }
        }
    }

    /// Removes the pastes past the age limit. Returns their numbers.
    pub fn sweep(&self) -> Vec<u64> {
        if self.hours == 0 {
            return Vec::new();
        }
        let max_age = Duration::from_secs(u64::from(self.hours) * 3600);
        let now = SystemTime::now();
        let expired = |path: &Path| {
            last_modified(path)
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > max_age)
        };
        let removed = remove_pastes(&self.root, expired);
        if !removed.is_empty() {
            info!(
                "Removed {} pasted file folder(s) older than {} hour(s)",
                removed.len(),
                self.hours
            );
        }
        removed
    }

    /// Sweeps every 15 minutes on the current tokio runtime; `on_removed` hears which pastes went.
    /// None when pastes have no age limit.
    pub fn spawn_sweeper(
        &self,
        on_removed: impl Fn(Vec<u64>) + Send + Sync + 'static,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if self.hours == 0 {
            return None;
        }
        let store = self.clone();
        let on_removed = std::sync::Arc::new(on_removed);
        Some(tokio::spawn(async move {
            let mut every = tokio::time::interval(SWEEP_EVERY);
            every.tick().await; // the first tick is immediate, and prepare() just swept
            loop {
                every.tick().await;
                let store = store.clone();
                let on_removed = std::sync::Arc::clone(&on_removed);
                let swept = tokio::task::spawn_blocking(move || {
                    let removed = store.sweep();
                    if !removed.is_empty() {
                        on_removed(removed);
                    }
                })
                .await;
                if let Err(e) = swept {
                    debug!("Paste sweep failed: {e}");
                }
            }
        }))
    }

    /// The pastes still in the root, by number.
    pub fn pastes(&self) -> Vec<(u64, PathBuf)> {
        paste_dirs(&self.root)
    }

    /// A numbered folder for a paste that keeps nothing (the native filesystem serves it from the
    /// client only), so its number can't be given to a later paste while it's listed.
    pub fn reserve_number(&self) -> Option<PasteDir> {
        new_numbered_dir(&self.root)
            .map(|(number, path)| PasteDir { number, path })
            .map_err(|e| {
                warn!(
                    "Couldn't create a folder for a paste in {}: {e}",
                    self.root.display()
                );
            })
            .ok()
    }

    /// Removes paste `number`, if it's still there.
    pub fn remove(&self, number: u64) {
        let path = self.root.join(number.to_string());
        if path.is_dir() {
            remove_paste(&path);
        }
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn reserve(total: u64) -> u64 {
    MIN_RESERVE.max(total / 10)
}

/// Available and total bytes of the filesystem holding `dir`.
fn free_space(dir: &Path) -> Option<(u64, u64)> {
    let stat = nix::sys::statvfs::statvfs(dir).ok()?;
    let block = stat.fragment_size();
    Some((
        stat.blocks_available().saturating_mul(block),
        stat.blocks().saturating_mul(block),
    ))
}

fn dir_size(dir: &Path) -> u64 {
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter_map(|e| e.metadata().ok())
            .filter(fs::Metadata::is_file)
            .map(|m| m.len())
            .sum()
    })
}

/// Whether `bytes` fit in `root`'s filesystem with the reserve left over, removing the oldest pastes
/// there to make room, but only when removing them could make enough: a paste that wouldn't fit
/// even then evicts nothing.
fn make_room(root: &Path, bytes: u64) -> bool {
    let Some((available, total)) = free_space(root) else {
        return true;
    };
    let needed = bytes.saturating_add(reserve(total));
    if available >= needed {
        return true;
    }
    let pastes = paste_dirs(root);
    let reclaimable: u64 = pastes.iter().map(|(_, p)| dir_size(p)).sum();
    if available.saturating_add(reclaimable) < needed {
        return false;
    }
    for (number, path) in pastes {
        info!(
            "Removing paste {number} ({}) to make room for a new one",
            path.display()
        );
        remove_paste(&path);
        if free_space(root).is_some_and(|(available, _)| available >= needed) {
            return true;
        }
    }
    free_space(root).is_some_and(|(available, _)| available >= needed)
}

/// The paste folders under `root`, oldest (lowest number) first.
pub fn paste_dirs(root: &Path) -> Vec<(u64, PathBuf)> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let number = e.file_name().to_str()?.parse::<u64>().ok()?;
            Some((number, e.path()))
        })
        .collect();
    dirs.sort_by_key(|(number, _)| *number);
    dirs
}

/// Creates the next numbered folder under `root`, after the highest one there, so names never repeat.
fn new_numbered_dir(root: &Path) -> std::io::Result<(u64, PathBuf)> {
    create_private_dir(root)?;
    let mut number = paste_dirs(root).last().map_or(1, |(n, _)| n + 1);
    loop {
        let dir = root.join(number.to_string());
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((number, dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => number += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Notes that `doc_id` is the Documents portal document for a file in `paste_dir`, so the paste's
/// removal removes the document too.
pub fn record_document(paste_dir: &Path, doc_id: &str) {
    let written = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paste_dir.join(DOCUMENTS_INDEX))
        .and_then(|mut index| writeln!(index, "{doc_id}"));
    if let Err(e) = written {
        warn!(
            "Couldn't record document {doc_id} for {}: {e}",
            paste_dir.display()
        );
    }
}

/// Removes one paste folder and its Documents portal documents.
fn remove_paste(path: &Path) {
    if let Ok(index) = fs::read_to_string(path.join(DOCUMENTS_INDEX)) {
        let ids: Vec<String> = index
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect();
        if !ids.is_empty() {
            super::documents_portal::forget(ids);
        }
    }
    if let Err(e) = fs::remove_dir_all(path) {
        warn!(
            "Couldn't remove the pasted files in {}: {e}",
            path.display()
        );
    }
}

/// Removes the pastes under `root` that `doomed` picks, and stray files it picks. Returns their numbers.
fn remove_pastes(root: &Path, doomed: impl Fn(&Path) -> bool) -> Vec<u64> {
    let mut removed = Vec::new();
    for (number, dir) in paste_dirs(root) {
        if doomed(&dir) {
            remove_paste(&dir);
            removed.push(number);
        }
    }
    if let Ok(entries) = fs::read_dir(root) {
        for path in entries.flatten().map(|e| e.path()) {
            if path.is_file() && doomed(&path) {
                let _ = fs::remove_file(&path);
            }
        }
    }
    removed
}

/// The newest modification time of a paste: the folder's or any file's in it.
fn last_modified(path: &Path) -> Option<SystemTime> {
    let mut newest = fs::metadata(path).and_then(|m| m.modified()).ok()?;
    if path.is_dir() {
        for entry in fs::read_dir(path).ok()?.flatten() {
            if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                newest = newest.max(modified);
            }
        }
    }
    Some(newest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("lamco-retention-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn set_age(path: &Path, hours: u64) {
        let then = SystemTime::now() - Duration::from_secs(hours * 3600);
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(then))
            .unwrap();
    }

    #[test]
    fn paste_folders_are_numbered_and_never_reused() {
        let root = temp_root("numbering");
        let store = PasteStore::at(root.clone(), PastedFileStorage::Session, 24);
        let a = store.new_paste(1).unwrap();
        let b = store.new_paste(1).unwrap();
        assert_eq!((a.number, b.number), (1, 2));
        fs::remove_dir_all(&b.path).unwrap();
        fs::create_dir(root.join("7")).unwrap();
        assert_eq!(store.new_paste(1).unwrap().number, 8);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_sweep_removes_only_pastes_past_the_age_limit() {
        let root = temp_root("sweep");
        let store = PasteStore::at(root.clone(), PastedFileStorage::Session, 24);
        let old = store.new_paste(1).unwrap().path;
        let recent = store.new_paste(1).unwrap().path;
        fs::write(old.join("a.txt"), b"a").unwrap();
        fs::write(recent.join("b.txt"), b"b").unwrap();
        set_age(&old.join("a.txt"), 25);
        set_age(&old, 25);

        let forever = PasteStore::at(root.clone(), PastedFileStorage::Disk, 0);
        assert!(forever.sweep().is_empty(), "0 hours keeps everything");
        assert!(old.exists());

        assert_eq!(store.sweep(), vec![1]);
        assert!(!old.exists());
        assert!(recent.join("b.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// A paste no eviction could make room for is refused and evicts nothing.
    #[test]
    fn a_paste_bigger_than_any_room_is_refused_without_evicting() {
        let root = temp_root("too-big");
        let store = PasteStore::at(root.clone(), PastedFileStorage::Session, 24);
        let kept = store.new_paste(1).unwrap().path;
        fs::write(kept.join("kept.txt"), b"k").unwrap();

        assert!(store.new_paste(u64::MAX / 2).is_none());
        assert!(kept.join("kept.txt").exists(), "nothing was evicted");
        assert_eq!(
            paste_dirs(&root).len(),
            1,
            "no folder was made for the refused paste"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
