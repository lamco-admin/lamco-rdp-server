//! FUSE-based Clipboard File Transfer
//!
//! **Execution Path:** FUSE filesystem + RDP FileContents protocol
//! **Status:** Active (v1.0.0+)
//! **Platform:** Native only (FUSE not available in Flatpak sandbox)
//! **Feature:** Requires native deployment, falls back to staging in Flatpak
//!
//! Implements a virtual filesystem for on-demand clipboard file transfer.
//! When Windows copies files, we create virtual file entries in FUSE.
//! When Linux reads (pastes), we fetch data from Windows via RDP on-demand.
//!
//! # Layout and lifetime
//!
//! Each paste is a folder of its own, `<mount>/<paste number>/<file name>`, so a later paste of a
//! different file with the same name never replaces one an app still points at. While the client
//! that offered a file is connected, reads come from the client. Each file is also copied into the
//! server's pasted-file store (in memory by default, see `file_transfer::retention`) as it's read
//! and in the background, and reads are served from the copy wherever it has the bytes. When the
//! client leaves or copies something else, a file whose copy is complete stays readable from the
//! copy, for as long as the store keeps it; one whose copy isn't complete can't be read any more and
//! goes. Pastes still in the store come back when the server restarts.
//!
//! # Architecture
//!
//! ```text
//! Windows Copy -> FormatList(FileGroupDescriptorW) -> Create Virtual Files
//! Linux Paste  -> read(inode) -> copy, or FileContentsRequest -> RDP -> FileContentsResponse
//! ```
//!
//! # Sync/Async Bridge
//!
//! FUSE callbacks are synchronous (called from kernel), but RDP is async.
//! We use channels to bridge: FUSE blocks on oneshot, async task fetches data.
#![expect(unsafe_code, reason = "libc::getuid/getgid for FUSE file ownership")]

use std::{
    collections::HashMap,
    ffi::OsStr,
    fs::File,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};

use fuser::{
    AccessFlags, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, LockOwner, MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyXattr, Request, SessionACL,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, trace, warn};

use crate::clipboard::error::{ClipboardError, Result};

/// Root directory inode (standard FUSE convention)
const ROOT_INODE: u64 = 1;

/// First available inode for paste folders and files (after root)
const FIRST_INODE: u64 = 2;

/// Default TTL for file attributes (1 second - files are ephemeral)
const TTL: Duration = Duration::from_secs(1);

/// Byte ranges of a file present in its copy, kept merged and sorted.
#[derive(Debug, Default)]
pub struct Ranges(Vec<(u64, u64)>);

impl Ranges {
    /// Records `[start, end)` as present.
    pub fn insert(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        self.0.push((start, end));
        self.0.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.0.len());
        for (s, e) in self.0.drain(..) {
            match merged.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        self.0 = merged;
    }

    /// Whether every byte of `[start, end)` is present.
    pub fn covers(&self, start: u64, end: u64) -> bool {
        start >= end || self.0.iter().any(|&(s, e)| s <= start && end <= e)
    }

    /// The first missing range below `size`, at most `max` long.
    pub fn next_gap(&self, size: u64, max: u64) -> Option<(u64, u64)> {
        let mut at = 0;
        for &(s, e) in &self.0 {
            if at < s {
                return Some((at, s.min(at + max)));
            }
            at = at.max(e);
        }
        (at < size).then(|| (at, size.min(at + max)))
    }
}

/// The suffix of a copy still being made; [`FuseMount::restore_paste`] deletes those at start.
const PARTIAL_SUFFIX: &str = ".lamco-partial";

/// A pasted file's copy in the pasted-file store.
///
/// The file is opened for each read and write rather than held open, so a copy the store removes
/// (past its age, or to make room) frees its space at once, which matters in memory storage.
#[derive(Debug)]
pub struct FileCopy {
    size: u64,
    /// Where the finished copy lives; the file sits at a hidden partial path until then.
    final_path: PathBuf,
    partial_path: PathBuf,
    have: Mutex<Ranges>,
    complete: AtomicBool,
}

impl FileCopy {
    /// Starts an empty copy of a `size`-byte file at `final_path`.
    pub fn create(final_path: PathBuf, size: u64) -> std::io::Result<Self> {
        let name = final_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let partial_path = final_path.with_file_name(format!(".{name}{PARTIAL_SUFFIX}"));
        File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&partial_path)?
            .set_len(size)?;
        let copy = Self {
            size,
            final_path,
            partial_path,
            have: Mutex::new(Ranges::default()),
            complete: AtomicBool::new(false),
        };
        if size == 0 {
            copy.finish();
        }
        Ok(copy)
    }

    /// A finished copy from an earlier run.
    pub fn existing(final_path: PathBuf) -> std::io::Result<Self> {
        let size = std::fs::metadata(&final_path)?.len();
        let mut have = Ranges::default();
        have.insert(0, size);
        Ok(Self {
            size,
            partial_path: final_path.clone(),
            final_path,
            have: Mutex::new(have),
            complete: AtomicBool::new(true),
        })
    }

    pub fn is_complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }

    fn current_path(&self) -> &Path {
        if self.is_complete() {
            &self.final_path
        } else {
            &self.partial_path
        }
    }

    /// The bytes `[offset, offset + len)` if the copy has all of them.
    pub fn read(&self, offset: u64, len: u64) -> Option<Vec<u8>> {
        let end = (offset + len).min(self.size);
        if !self.have.lock().covers(offset, end) {
            return None;
        }
        let mut buf = vec![0u8; usize::try_from(end - offset).ok()?];
        // The copy can finish, and move to its final name, between choosing the path and opening it.
        let file = File::open(self.current_path())
            .or_else(|_| File::open(&self.final_path))
            .ok()?;
        file.read_exact_at(&mut buf, offset).ok()?;
        Some(buf)
    }

    /// Stores bytes fetched from the client at `offset`.
    pub fn store(&self, offset: u64, data: &[u8]) {
        if offset >= self.size || data.is_empty() || self.is_complete() {
            return;
        }
        let data = &data[..data
            .len()
            .min(usize::try_from(self.size - offset).unwrap_or(usize::MAX))];
        let written = File::options()
            .write(true)
            .open(&self.partial_path)
            .and_then(|f| f.write_all_at(data, offset));
        if let Err(e) = written {
            // Out of room, or the store removed the paste: the copy stays unfinished, and the file is
            // served from the client for as long as it's offered.
            debug!(
                "Couldn't store {} bytes of {}'s copy: {e}",
                data.len(),
                self.final_path.display()
            );
            return;
        }
        let full = {
            let mut have = self.have.lock();
            have.insert(offset, offset + data.len() as u64);
            have.covers(0, self.size)
        };
        if full {
            self.finish();
        }
    }

    /// The next part still missing, at most `max` bytes.
    pub fn next_gap(&self, max: u64) -> Option<(u64, u64)> {
        self.have.lock().next_gap(self.size, max)
    }

    fn finish(&self) {
        if self.is_complete() {
            return;
        }
        if self.partial_path != self.final_path
            && let Err(e) = std::fs::rename(&self.partial_path, &self.final_path)
        {
            warn!(
                "Couldn't finish the copy of {}: {e}",
                self.final_path.display()
            );
            return;
        }
        self.complete.store(true, Ordering::Release);
        debug!("Pasted file copied in full: {}", self.final_path.display());
    }

    /// Deletes an unfinished copy.
    fn discard(&self) {
        if !self.is_complete() {
            let _ = std::fs::remove_file(&self.partial_path);
        }
    }
}

/// A file in the FUSE filesystem
#[derive(Debug, Clone)]
pub struct VirtualFile {
    /// Unique inode number
    pub inode: u64,
    /// The paste folder's inode
    pub parent: u64,
    /// Filename (from FileGroupDescriptorW)
    pub filename: String,
    /// File size in bytes
    pub size: u64,
    /// Index in the FileGroupDescriptorW list (for FileContentsRequest)
    pub file_index: u32,
    /// Clipboard data ID for locking (optional)
    pub clip_data_id: Option<u32>,
    /// Creation time
    pub created: SystemTime,
    /// The client that offered it is connected and still offers it, so missing bytes can be fetched.
    pub live: bool,
    /// Its copy in the pasted-file store, if there was room for one.
    pub copy: Option<Arc<FileCopy>>,
}

impl VirtualFile {
    /// Create file attributes for FUSE
    fn to_attr(&self) -> FileAttr {
        let now = self.created;
        FileAttr {
            ino: INodeNo(self.inode),
            size: self.size,
            blocks: self.size.div_ceil(512),
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            kind: FileType::RegularFile,
            perm: 0o444, // Read-only
            nlink: 1,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            rdev: 0,
            blksize: 512,
            flags: 0,
        }
    }
}

/// A paste folder.
#[derive(Debug, Clone)]
struct PasteFolder {
    number: u64,
    created: SystemTime,
    files: Vec<u64>,
}

/// The filesystem's contents: paste folders under the root, files in them.
#[derive(Debug, Default)]
pub struct Tree {
    folders: HashMap<u64, PasteFolder>,
    files: HashMap<u64, VirtualFile>,
    next_inode: u64,
}

impl Tree {
    fn alloc(&mut self) -> u64 {
        if self.next_inode < FIRST_INODE {
            self.next_inode = FIRST_INODE;
        }
        let inode = self.next_inode;
        self.next_inode += 1;
        inode
    }

    fn folder_by_number(&self, number: u64) -> Option<u64> {
        self.folders
            .iter()
            .find(|(_, f)| f.number == number)
            .map(|(&inode, _)| inode)
    }

    /// Adds a paste folder holding `files` (name, size, copy); returns their inodes, in order.
    pub fn add_paste(
        &mut self,
        number: u64,
        files: Vec<(String, u64, Option<Arc<FileCopy>>)>,
        clip_data_id: Option<u32>,
        live: bool,
    ) -> Vec<u64> {
        let folder = self.alloc();
        let created = SystemTime::now();
        let mut inodes = Vec::with_capacity(files.len());
        for (index, (filename, size, copy)) in files.into_iter().enumerate() {
            let inode = self.alloc();
            self.files.insert(
                inode,
                VirtualFile {
                    inode,
                    parent: folder,
                    filename,
                    size,
                    file_index: u32::try_from(index).unwrap_or(u32::MAX),
                    clip_data_id,
                    created,
                    live,
                    copy,
                },
            );
            inodes.push(inode);
        }
        self.folders.insert(
            folder,
            PasteFolder {
                number,
                created,
                files: inodes.clone(),
            },
        );
        inodes
    }

    /// The client stopped offering its files (it left, or copied something else). Files with a
    /// finished copy stay, served from it; the rest go, since nothing can supply their bytes now.
    pub fn end_live_offer(&mut self) {
        let mut gone = Vec::new();
        for file in self.files.values_mut().filter(|f| f.live) {
            file.live = false;
            if !file.copy.as_ref().is_some_and(|c| c.is_complete()) {
                gone.push(file.inode);
            }
        }
        for inode in gone {
            if let Some(file) = self.files.remove(&inode) {
                if let Some(copy) = &file.copy {
                    copy.discard();
                }
                if let Some(folder) = self.folders.get_mut(&file.parent) {
                    folder.files.retain(|&i| i != inode);
                }
                debug!(
                    "'{}' wasn't copied in full before its client stopped offering it; it's gone",
                    file.filename
                );
            }
        }
        self.folders.retain(|_, f| !f.files.is_empty());
    }

    /// Removes the pastes the store swept out.
    pub fn remove_pastes(&mut self, numbers: &[u64]) {
        let doomed: Vec<u64> = self
            .folders
            .iter()
            .filter(|(_, f)| numbers.contains(&f.number))
            .map(|(&inode, _)| inode)
            .collect();
        for inode in doomed {
            if let Some(folder) = self.folders.remove(&inode) {
                for file in folder.files {
                    self.files.remove(&file);
                }
            }
        }
    }

    pub fn file(&self, inode: u64) -> Option<&VirtualFile> {
        self.files.get(&inode)
    }

    pub fn has_paste(&self, number: u64) -> bool {
        self.folder_by_number(number).is_some()
    }

    pub fn paste_count(&self) -> usize {
        self.folders.len()
    }

    fn lookup(&self, parent: u64, name: &str) -> Option<FileAttr> {
        if parent == ROOT_INODE {
            let number: u64 = name.parse().ok()?;
            let inode = self.folder_by_number(number)?;
            return Some(dir_attr(inode, self.folders[&inode].created));
        }
        let folder = self.folders.get(&parent)?;
        folder
            .files
            .iter()
            .filter_map(|i| self.files.get(i))
            .find(|f| f.filename == name)
            .map(VirtualFile::to_attr)
    }
}

/// Request for file contents (sent from FUSE to async task)
#[derive(Debug)]
pub struct FileContentsRequest {
    /// Index in FileGroupDescriptorW list
    pub file_index: u32,
    /// Offset in file
    pub offset: u64,
    /// Number of bytes to read
    pub size: u32,
    /// Clipboard data ID for locking
    pub clip_data_id: Option<u32>,
    /// Channel to send response back
    pub response_tx: oneshot::Sender<FileContentsResponse>,
}

/// Response with file contents (or error)
#[derive(Debug)]
pub enum FileContentsResponse {
    /// File data chunk
    Data(Vec<u8>),
    /// Error fetching data
    Error(String),
}

/// FUSE filesystem for clipboard file transfer
///
/// All state is behind Arc<RwLock<>> so that the fuser 0.17 `&self` Filesystem
/// trait works naturally with concurrent access from multiple event loop threads.
struct ClipboardFs {
    tree: Arc<RwLock<Tree>>,
    request_tx: mpsc::Sender<FileContentsRequest>,
}

impl Filesystem for ClipboardFs {
    // No-op: our files are read-only on-demand, so there is nothing buffered to
    // sync on close. Implementing flush silences fuser's "[Not Implemented]" warn.
    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let found = name
            .to_str()
            .and_then(|name| self.tree.read().lookup(parent.0, name));
        match found {
            Some(attr) => reply.entry(&TTL, &attr, Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        if ino.0 == ROOT_INODE {
            reply.attr(&TTL, &root_attr());
            return;
        }
        let tree = self.tree.read();
        if let Some(file) = tree.files.get(&ino.0) {
            reply.attr(&TTL, &file.to_attr());
        } else if let Some(folder) = tree.folders.get(&ino.0) {
            reply.attr(&TTL, &dir_attr(ino.0, folder.created));
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn access(&self, _req: &Request, ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        // Read-only clipboard filesystem: permit access to the root and to anything we expose (the
        // user's own pasted files). Overriding access() also silences fuser's default "Not
        // Implemented" warning, which the kernel otherwise triggers on every access() probe.
        let tree = self.tree.read();
        if ino.0 == ROOT_INODE
            || tree.files.contains_key(&ino.0)
            || tree.folders.contains_key(&ino.0)
        {
            reply.ok();
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        // Read-only clipboard files carry no extended attributes. ENODATA is the
        // POSIX "no such attribute" answer; file managers probing security.* /
        // SELinux contexts handle it gracefully (and it silences fuser's default
        // "Not Implemented" warning).
        reply.error(Errno::ENODATA);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        // No extended attributes: report an empty list (size query -> 0 bytes).
        if size == 0 {
            reply.size(0);
        } else {
            reply.data(&[]);
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        if flags.0 & libc::O_WRONLY != 0 || flags.0 & libc::O_RDWR != 0 {
            reply.error(Errno::EACCES);
            return;
        }
        if self.tree.read().files.contains_key(&ino.0) {
            reply.opened(FileHandle(ino.0), FopenFlags::empty());
        } else {
            reply.error(Errno::ENOENT);
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(file) = self.tree.read().files.get(&ino.0).cloned() else {
            reply.error(Errno::ENOENT);
            return;
        };
        if offset >= file.size {
            reply.data(&[]);
            return;
        }
        let read_size = u64::from(size).min(file.size - offset);

        if let Some(data) = file.copy.as_ref().and_then(|c| c.read(offset, read_size)) {
            trace!(
                "FUSE read: '{}' {offset}+{read_size} from the copy",
                file.filename
            );
            reply.data(&data);
            return;
        }
        if !file.live {
            // Only reachable for a copy damaged on disk: a file without a complete copy is removed
            // when its offer ends.
            reply.error(Errno::EIO);
            return;
        }

        debug!(
            "FUSE read: file='{}' offset={} size={} (file_index={})",
            file.filename, offset, read_size, file.file_index
        );
        match fetch(&self.request_tx, &file, offset, read_size) {
            Ok(data) => {
                if let Some(copy) = &file.copy {
                    copy.store(offset, &data);
                }
                reply.data(&data);
            }
            Err(e) => {
                error!("FUSE read of '{}': {e}", file.filename);
                reply.error(Errno::EIO);
            }
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let tree = self.tree.read();
        let mut entries: Vec<(u64, FileType, String)> = Vec::new();
        if ino.0 == ROOT_INODE {
            entries.push((ROOT_INODE, FileType::Directory, ".".to_string()));
            entries.push((ROOT_INODE, FileType::Directory, "..".to_string()));
            let mut folders: Vec<(&u64, &PasteFolder)> = tree.folders.iter().collect();
            folders.sort_by_key(|(_, f)| f.number);
            for (&inode, folder) in folders {
                entries.push((inode, FileType::Directory, folder.number.to_string()));
            }
        } else if let Some(folder) = tree.folders.get(&ino.0) {
            entries.push((ino.0, FileType::Directory, ".".to_string()));
            entries.push((ROOT_INODE, FileType::Directory, "..".to_string()));
            for file in folder.files.iter().filter_map(|i| tree.files.get(i)) {
                entries.push((file.inode, FileType::RegularFile, file.filename.clone()));
            }
        } else {
            reply.error(Errno::ENOTDIR);
            return;
        }

        for (i, (inode, file_type, name)) in entries.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(*inode), (i + 1) as u64, *file_type, name) {
                break;
            }
        }
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        if ino.0 == ROOT_INODE || self.tree.read().folders.contains_key(&ino.0) {
            reply.opened(FileHandle(0), FopenFlags::empty());
        } else {
            reply.error(Errno::ENOTDIR);
        }
    }
}

/// Fetches `[offset, offset + len)` of a live file from the client, blocking (FUSE callbacks are
/// synchronous).
fn fetch(
    request_tx: &mpsc::Sender<FileContentsRequest>,
    file: &VirtualFile,
    offset: u64,
    len: u64,
) -> std::result::Result<Vec<u8>, String> {
    let (response_tx, response_rx) = oneshot::channel();
    let request = FileContentsRequest {
        file_index: file.file_index,
        offset,
        size: u32::try_from(len).unwrap_or(u32::MAX),
        clip_data_id: file.clip_data_id,
        response_tx,
    };
    request_tx
        .blocking_send(request)
        .map_err(|_| "the request channel is closed".to_string())?;
    match response_rx.blocking_recv() {
        Ok(FileContentsResponse::Data(data)) => Ok(data),
        Ok(FileContentsResponse::Error(e)) => Err(format!("RDP error: {e}")),
        Err(_) => Err("no answer (the client left)".to_string()),
    }
}

/// FUSE mount lifecycle manager
///
/// Manages mounting/unmounting FUSE filesystem and virtual file state.
/// Provides on-demand file content fetching via RDP protocol.
pub struct FuseMount {
    /// Mount point path
    mount_point: PathBuf,
    /// FUSE session (set after mount)
    session: Option<fuser::BackgroundSession>,
    /// Shared filesystem state
    tree: Arc<RwLock<Tree>>,
    /// Request channel sender
    request_tx: mpsc::Sender<FileContentsRequest>,
}

impl FuseMount {
    pub fn new(request_tx: mpsc::Sender<FileContentsRequest>) -> Result<Self> {
        Self::with_mount_point(get_mount_point(), request_tx)
    }

    /// Create a FuseMount with a specific mount point path.
    pub fn with_mount_point(
        mount_point: PathBuf,
        request_tx: mpsc::Sender<FileContentsRequest>,
    ) -> Result<Self> {
        Ok(Self {
            mount_point,
            session: None,
            tree: Arc::new(RwLock::new(Tree::default())),
            request_tx,
        })
    }

    /// The filesystem's contents, shared with the sweeper and the background copier.
    pub fn tree(&self) -> Arc<RwLock<Tree>> {
        Arc::clone(&self.tree)
    }

    /// Mount the FUSE filesystem
    ///
    /// Tries to mount with `AllowOther` first (allows file managers to access),
    /// falls back to user-only mount if that fails (requires /etc/fuse.conf config).
    pub fn mount(&mut self) -> Result<()> {
        if self.session.is_some() {
            return Ok(()); // Already mounted
        }

        std::fs::create_dir_all(&self.mount_point).map_err(|e| {
            ClipboardError::FileIoError(format!("Failed to create FUSE mount point: {e}"))
        })?;

        info!(
            "Mounting FUSE clipboard filesystem at {:?}",
            self.mount_point
        );

        let create_fs = || ClipboardFs {
            tree: Arc::clone(&self.tree),
            request_tx: self.request_tx.clone(),
        };

        // Try with AllowOther first (allows file managers to access the mount).
        // This requires 'user_allow_other' in /etc/fuse.conf.
        let mut config_allow_other = Config::default();
        config_allow_other.mount_options = vec![
            MountOption::RO,
            MountOption::FSName("lamco-clipboard".to_string()),
            MountOption::AutoUnmount,
        ];
        config_allow_other.acl = SessionACL::All;

        match fuser::spawn_mount(create_fs(), &self.mount_point, &config_allow_other) {
            Ok(session) => {
                self.session = Some(session);
                info!("FUSE clipboard filesystem mounted (allow_other enabled)");
                return Ok(());
            }
            Err(e) => {
                // Not a fault, but it limits who can read the mount: file managers and
                // paste targets running as another user won't see the files. The fix is
                // `user_allow_other` in /etc/fuse.conf.
                info!(
                    "FUSE mount with allow_other failed ({}), retrying without it; \
                     the mount will be readable by this user only",
                    e
                );
            }
        }

        // Fallback: mount without AllowOther (only current user can access).
        // AutoUnmount requires allow_other or allow_root in fuser,
        // so we drop it in user-only mode and rely on Drop for cleanup.
        let mut config_user_only = Config::default();
        config_user_only.mount_options = vec![
            MountOption::RO,
            MountOption::FSName("lamco-clipboard".to_string()),
        ];
        config_user_only.acl = SessionACL::Owner;

        let session = fuser::spawn_mount(create_fs(), &self.mount_point, &config_user_only)
            .map_err(|e| ClipboardError::FileIoError(format!("Failed to mount FUSE: {e}")))?;

        self.session = Some(session);
        info!("FUSE clipboard filesystem mounted (user-only mode)");

        Ok(())
    }

    /// Unmount the FUSE filesystem
    pub fn unmount(&mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            info!("Unmounting FUSE clipboard filesystem");
            drop(session); // BackgroundSession unmounts on drop
        }

        let _ = std::fs::remove_dir(&self.mount_point);

        Ok(())
    }

    pub fn is_mounted(&self) -> bool {
        self.session.is_some()
    }

    pub fn mount_point(&self) -> &PathBuf {
        &self.mount_point
    }

    /// Adds a paste of the client's files as folder `number`, each with its copy if it has one, and
    /// returns their paths and the files themselves (for the background copier).
    pub fn add_paste(
        &self,
        number: u64,
        files: Vec<(FileDescriptor, Option<Arc<FileCopy>>)>,
        clip_data_id: Option<u32>,
    ) -> (Vec<PathBuf>, Vec<VirtualFile>) {
        let names: Vec<String> = files.iter().map(|(d, _)| d.filename.clone()).collect();
        let mut tree = self.tree.write();
        let inodes = tree.add_paste(
            number,
            files
                .into_iter()
                .map(|(d, copy)| (d.filename, d.size, copy))
                .collect(),
            clip_data_id,
            true,
        );
        let virtual_files: Vec<VirtualFile> = inodes
            .iter()
            .filter_map(|i| tree.file(*i).cloned())
            .collect();
        let folder = self.mount_point.join(number.to_string());
        let paths = names.iter().map(|n| folder.join(n)).collect();
        info!(
            "Paste {number}: {} file(s) available at {}",
            virtual_files.len(),
            folder.display()
        );
        (paths, virtual_files)
    }

    /// Brings back a paste kept from an earlier run: its finished files, served from their copies.
    /// False when it holds none.
    pub fn restore_paste(&self, number: u64, dir: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        let mut files = Vec::new();
        for path in entries.flatten().map(|e| e.path()) {
            let Some(name) = path.file_name().and_then(OsStr::to_str).map(String::from) else {
                continue;
            };
            if name.starts_with('.') && name.ends_with(PARTIAL_SUFFIX) {
                // A copy the last run didn't finish.
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if !path.is_file()
                || name == crate::clipboard::file_transfer::retention::DOCUMENTS_INDEX
            {
                continue;
            }
            match FileCopy::existing(path.clone()) {
                Ok(copy) => files.push((name, copy.size, Some(Arc::new(copy)))),
                Err(e) => warn!("Couldn't reopen the pasted file {}: {e}", path.display()),
            }
        }
        if files.is_empty() {
            return false;
        }
        self.tree.write().add_paste(number, files, None, false);
        true
    }

    /// The client stopped offering its files: see [`Tree::end_live_offer`].
    pub fn end_live_offer(&self) {
        self.tree.write().end_live_offer();
    }

    pub fn file_count(&self) -> usize {
        self.tree.read().files.len()
    }
}

impl Drop for FuseMount {
    fn drop(&mut self) {
        let _ = self.unmount();
    }
}

/// The stable mount point, `$XDG_RUNTIME_DIR/lamco-clipboard-fuse`: the same for every run, so a
/// pasted file's path still works after the server restarts.
pub fn get_mount_point() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    let runtime_dir =
        std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{uid}"));

    PathBuf::from(runtime_dir).join("lamco-clipboard-fuse")
}

fn root_attr() -> FileAttr {
    dir_attr(ROOT_INODE, SystemTime::now())
}

fn dir_attr(inode: u64, created: SystemTime) -> FileAttr {
    FileAttr {
        ino: INodeNo(inode),
        size: 0,
        blocks: 0,
        atime: created,
        mtime: created,
        ctime: created,
        crtime: created,
        kind: FileType::Directory,
        perm: 0o555,
        nlink: 2,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        rdev: 0,
        blksize: 512,
        flags: 0,
    }
}

/// File descriptor from FileGroupDescriptorW
#[derive(Debug, Clone)]
pub struct FileDescriptor {
    /// Filename (UTF-8)
    pub filename: String,
    /// File size in bytes
    pub size: u64,
    /// File attributes (from Windows)
    pub attributes: u32,
    /// Last write time (Windows FILETIME)
    pub last_write_time: Option<u64>,
}

impl FileDescriptor {
    pub fn new(filename: String, size: u64) -> Self {
        Self {
            filename,
            size,
            attributes: 0,
            last_write_time: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lamco-fuse-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_get_mount_point() {
        let path = get_mount_point();
        assert!(path.to_string_lossy().ends_with("lamco-clipboard-fuse"));
    }

    #[test]
    fn test_file_descriptor() {
        let desc = FileDescriptor::new("test.txt".to_string(), 1024);
        assert_eq!(desc.filename, "test.txt");
        assert_eq!(desc.size, 1024);
    }

    #[test]
    fn ranges_merge_and_report_gaps() {
        let mut r = Ranges::default();
        r.insert(10, 20);
        r.insert(0, 5);
        r.insert(5, 10);
        assert!(r.covers(0, 20));
        assert!(!r.covers(0, 21));
        assert_eq!(r.next_gap(40, 8), Some((20, 28)));
        r.insert(30, 40);
        assert_eq!(r.next_gap(40, 100), Some((20, 30)));
        r.insert(20, 30);
        assert_eq!(r.next_gap(40, 100), None);
    }

    #[test]
    fn a_copy_serves_what_it_has_and_finishes_when_full() {
        let dir = temp_dir("copy");
        let copy = FileCopy::create(dir.join("a.bin"), 6).unwrap();
        assert!(copy.read(0, 3).is_none());
        copy.store(0, b"abc");
        assert_eq!(copy.read(0, 3).as_deref(), Some(&b"abc"[..]));
        assert!(!copy.is_complete());
        assert!(
            !dir.join("a.bin").exists(),
            "a partial copy has a hidden name"
        );
        copy.store(3, b"def");
        assert!(copy.is_complete());
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), b"abcdef");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// When the client stops offering its files, finished copies stay and the rest go.
    #[test]
    fn ending_the_offer_keeps_only_finished_copies() {
        let dir = temp_dir("offer");
        let done = Arc::new(FileCopy::create(dir.join("done.txt"), 2).unwrap());
        done.store(0, b"ok");
        let half = Arc::new(FileCopy::create(dir.join("half.txt"), 4).unwrap());
        half.store(0, b"ha");
        let mut tree = Tree::default();
        let inodes = tree.add_paste(
            1,
            vec![
                ("done.txt".into(), 2, Some(done)),
                ("half.txt".into(), 4, Some(half)),
                ("nocopy.txt".into(), 9, None),
            ],
            None,
            true,
        );
        tree.end_live_offer();
        assert!(tree.file(inodes[0]).is_some_and(|f| !f.live));
        assert!(tree.file(inodes[1]).is_none());
        assert!(tree.file(inodes[2]).is_none());
        assert!(
            !dir.join(".half.txt.lamco-partial").exists(),
            "the unfinished copy is deleted"
        );
        assert!(dir.join("done.txt").exists());

        tree.remove_pastes(&[1]);
        assert_eq!(tree.paste_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_named_files_in_two_pastes_are_two_files() {
        let mut tree = Tree::default();
        let a = tree.add_paste(1, vec![("r.txt".into(), 1, None)], None, true);
        let b = tree.add_paste(2, vec![("r.txt".into(), 1, None)], None, true);
        assert_ne!(a, b);
        let folder_1 = tree.folder_by_number(1).unwrap();
        let folder_2 = tree.folder_by_number(2).unwrap();
        assert_eq!(tree.lookup(folder_1, "r.txt").unwrap().ino, INodeNo(a[0]));
        assert_eq!(tree.lookup(folder_2, "r.txt").unwrap().ino, INodeNo(b[0]));
    }
}
