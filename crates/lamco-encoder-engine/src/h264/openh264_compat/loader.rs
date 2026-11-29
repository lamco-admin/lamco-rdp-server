#![expect(
    unsafe_code,
    reason = "dlopen/dlsym for OpenH264 dynamic loading, Send/Sync for library handle"
)]

//! OpenH264 library loading with version detection.
//!
//! Loads the OpenH264 shared library dynamically, queries its version via
//! `WelsGetCodecVersion()`, and determines the correct ABI generation.

use std::{
    ffi::OsString,
    os::raw::c_int,
    path::{Path, PathBuf},
};

use tracing::{debug, info, warn};

use super::ffi_types::{ISVCEncoder, OpenH264Version};

/// ABI generation determined from runtime version detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbiGeneration {
    /// OpenH264 2.3.1 through 2.5.x (soname .so.7)
    Abi7,
    /// OpenH264 2.6.0+ (soname .so.8)
    Abi8,
}

impl std::fmt::Display for AbiGeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AbiGeneration::Abi7 => write!(f, "ABI 7"),
            AbiGeneration::Abi8 => write!(f, "ABI 8"),
        }
    }
}

/// Detected OpenH264 capabilities based on version.
#[derive(Debug, Clone)]
pub(crate) struct OpenH264Capabilities {
    pub version: (u32, u32, u32),
    pub abi: AbiGeneration,
    #[expect(dead_code, reason = "informational capability field")]
    pub supports_psnr: bool,
    pub library_path: String,
}

impl std::fmt::Display for OpenH264Capabilities {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "OpenH264 {}.{}.{} ({}) from {}",
            self.version.0, self.version.1, self.version.2, self.abi, self.library_path,
        )
    }
}

/// Resolved function pointers from the loaded library.
pub(crate) struct OpenH264Api {
    pub capabilities: OpenH264Capabilities,
    /// The file the library was loaded from, for a failure message that names it.
    path: PathBuf,
    _library: libloading::Library,
    pub create_encoder: unsafe extern "C" fn(*mut *mut ISVCEncoder) -> c_int,
    pub destroy_encoder: unsafe extern "C" fn(*mut ISVCEncoder),
}

// The library handle and function pointers are safe to send between threads.
// The library remains loaded for the lifetime of the OpenH264Api.
unsafe impl Send for OpenH264Api {}
unsafe impl Sync for OpenH264Api {}

impl OpenH264Api {
    /// Create a new encoder via the loaded library.
    ///
    /// Returns a raw encoder pointer that must be destroyed via `destroy_encoder`.
    pub(crate) unsafe fn create_encoder_instance(&self) -> Result<*mut ISVCEncoder, String> {
        let mut encoder_ptr: *mut ISVCEncoder = std::ptr::null_mut();
        let ret = unsafe { (self.create_encoder)(std::ptr::addr_of_mut!(encoder_ptr)) };
        if ret != 0 || encoder_ptr.is_null() {
            return Err(format!(
                "WelsCreateSVCEncoder failed with code {ret} in {}{}",
                self.path.display(),
                placeholder_hint(&self.path)
            ));
        }
        Ok(encoder_ptr)
    }

    /// Destroy an encoder instance.
    pub(crate) unsafe fn destroy_encoder_instance(&self, encoder: *mut ISVCEncoder) {
        unsafe { (self.destroy_encoder)(encoder) }
    }
}

/// A library smaller than this isn't an encoder. Cisco's builds are over a megabyte; Fedora's
/// stand-in, the `noopenh264` package, is about 11 KB.
const SMALLEST_REAL_LIBRARY: u64 = 256 * 1024;

/// What to tell the user when the library that failed is a stand-in.
///
/// Fedora installs `noopenh264` under the real library's name so that packages built against
/// OpenH264 resolve. It loads and exports every symbol, and its `WelsCreateSVCEncoder` returns an
/// error, so the failure looks like a broken codec when the codec just isn't there.
fn placeholder_hint(path: &std::path::Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() < SMALLEST_REAL_LIBRARY => format!(
            ". That file is {} KB, a placeholder with no encoder in it (Fedora installs one as \
             noopenh264). For software H.264 install Cisco's OpenH264; on Fedora: sudo dnf swap \
             noopenh264 openh264",
            meta.len().div_ceil(1024)
        ),
        _ => String::new(),
    }
}

/// The system directories to scan for `libopenh264.so*` at runtime, after the sandbox's own
/// folder ([`search_dirs`]).
const SEARCH_DIRS: &[&str] = &[
    "/app/lib/openh264/extra",
    "/app/lib/openh264/extra/lib",
    // Flatpak runtime extension (older runtimes)
    "/usr/lib/extensions/openh264/extra",
    "/usr/lib/extensions/openh264/extra/lib",
    // Debian/Ubuntu multiarch
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    // Fedora/RHEL
    "/usr/lib64",
    // Arch/generic
    "/usr/lib",
];

/// Where a user puts Cisco's OpenH264 for a sandboxed install, which can't see the system's: The
/// Flatpak's data folder (the sandbox's `$XDG_DATA_HOME`), or the Snap's folder that is kept across
/// refreshes. Cisco covers the H.264 royalties only for copies downloaded from Cisco, so neither
/// package can carry the library itself.
pub(crate) fn sandbox_openh264_dir() -> Option<PathBuf> {
    sandbox_openh264_dir_from(
        std::env::var_os("SNAP_USER_COMMON"),
        Path::new("/.flatpak-info").exists(),
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("HOME"),
    )
}

fn sandbox_openh264_dir_from(
    snap_user_common: Option<OsString>,
    in_flatpak: bool,
    xdg_data_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    if let Some(common) = snap_user_common {
        return Some(PathBuf::from(common).join("openh264"));
    }
    if !in_flatpak {
        return None;
    }
    let data = xdg_data_home.map(PathBuf::from).or_else(|| {
        home.map(|home| PathBuf::from(home).join(".var/app/io.lamco.rdp-server/data"))
    })?;
    Some(data.join("openh264"))
}

/// The directories to scan for OpenH264, in order: The sandbox's own folder, then the system's.
///
/// `pub(crate)`: The self-test decoder (`encode_diagnostics.rs`) uses the same list, so a new
/// path or SONAME generation only ever needs adding once.
pub(crate) fn search_dirs() -> Vec<PathBuf> {
    sandbox_openh264_dir()
        .into_iter()
        .chain(SEARCH_DIRS.iter().map(PathBuf::from))
        .collect()
}

/// Load the OpenH264 library, detect its version, and resolve symbols.
///
/// Search order:
/// 1. `OPENH264_LIBRARY_PATH` environment variable
/// 2. [`search_dirs`]: the sandbox's own folder, then the system's
/// 3. `LD_LIBRARY_PATH` directories
pub(crate) fn load_openh264() -> Result<OpenH264Api, String> {
    // Allow explicit path override
    if let Ok(explicit_path) = std::env::var("OPENH264_LIBRARY_PATH") {
        match try_load(&explicit_path) {
            Ok(api) => return Ok(api),
            Err(e) => {
                warn!("OPENH264_LIBRARY_PATH={explicit_path} set but failed: {e}");
            }
        }
    }

    for dir in search_dirs() {
        if let Some(lib_path) = find_openh264_in_dir(&dir) {
            let path_str = lib_path.display().to_string();
            match try_load(&path_str) {
                Ok(api) => return Ok(api),
                Err(e) => {
                    debug!("Found {path_str} but failed: {e}");
                }
            }
        }
    }

    // Scan LD_LIBRARY_PATH
    if let Ok(ld_path) = std::env::var("LD_LIBRARY_PATH") {
        for dir in ld_path.split(':') {
            if dir.is_empty() {
                continue;
            }
            if let Some(lib_path) = find_openh264_in_dir(Path::new(dir)) {
                let path_str = lib_path.display().to_string();
                match try_load(&path_str) {
                    Ok(api) => return Ok(api),
                    Err(e) => {
                        debug!("Found {path_str} in LD_LIBRARY_PATH but failed: {e}");
                    }
                }
            }
        }
    }

    let hint = match sandbox_openh264_dir() {
        Some(dir) => sandbox_hint(&dir),
        None => "install Cisco's OpenH264 binary separately: libopenh264 (Debian/Ubuntu \
                 non-free), openh264 from the fedora-cisco-openh264 repo (Fedora), or \
                 openh264 (Arch). See https://github.com/cisco/openh264/releases"
            .to_string(),
    };
    Err(format!("OpenH264 library not found. {hint}"))
}

/// What a sandboxed install says when it has no OpenH264: Where to put Cisco's, and to unpack it
/// when only the download is there.
fn sandbox_hint(dir: &Path) -> String {
    let packed = std::fs::read_dir(dir).ok().and_then(|entries| {
        entries.filter_map(Result::ok).find(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("libopenh264") && name.ends_with(".so.bz2"))
        })
    });
    if let Some(packed) = packed {
        return format!(
            "{} is still compressed: Unpack it there with bunzip2, then start the server again.",
            packed.path().display()
        );
    }
    format!(
        "Software H.264 needs Cisco's OpenH264, which this package can't include: Download \
         libopenh264-2.6.0-linux64.8.so.bz2 (or the newest release) from \
         https://github.com/cisco/openh264/releases, unpack it with bunzip2 into {}, and start \
         the server again. Hardware encoding (VA-API, NVENC, Vulkan Video) needs none of this.",
        dir.display()
    )
}

/// Whether `name` is an OpenH264 library: A distribution's `libopenh264.so` or `libopenh264.so.N`,
/// or Cisco's `libopenh264-2.6.0-linux64.8.so`, but not Cisco's compressed download.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "library names are case-sensitive here: the dynamic loader wouldn't take a .SO"
)]
fn is_openh264_library(name: &str) -> bool {
    if !name.starts_with("libopenh264") {
        return false;
    }
    if name.ends_with(".so") {
        return true;
    }
    name.rsplit_once(".so.").is_some_and(|(_, version)| {
        !version.is_empty() && version.chars().all(|c| c.is_ascii_digit() || c == '.')
    })
}

/// Scan a directory for OpenH264 libraries ([`is_openh264_library`]).
#[expect(
    clippy::unwrap_used,
    reason = "file_name/to_str guaranteed by filter; vec non-empty after early return"
)]
pub(crate) fn find_openh264_in_dir(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;

    let mut candidates: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_openh264_library)
        })
        .collect();

    if candidates.is_empty() {
        return None;
    }

    // Prefer unversioned, then higher versions
    candidates.sort_by(|a, b| {
        let a_name = a.file_name().unwrap().to_str().unwrap();
        let b_name = b.file_name().unwrap().to_str().unwrap();
        let a_ver = a_name.strip_prefix("libopenh264.so.").unwrap_or("");
        let b_ver = b_name.strip_prefix("libopenh264.so.").unwrap_or("");
        match (a_ver.is_empty(), b_ver.is_empty()) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => b_ver.cmp(a_ver),
        }
    });

    Some(candidates.into_iter().next().unwrap())
}

/// Load a specific library path, detect version, resolve symbols.
fn try_load(path: &str) -> Result<OpenH264Api, String> {
    // Safety: loading a system-managed library binary (distro package or
    // Flatpak extension), not an arbitrary blob.
    let lib =
        unsafe { libloading::Library::new(path) }.map_err(|e| format!("dlopen {path}: {e}"))?;

    // Resolve version function first
    let get_version: libloading::Symbol<'_, unsafe extern "C" fn() -> OpenH264Version> =
        unsafe { lib.get(b"WelsGetCodecVersion\0") }
            .map_err(|e| format!("symbol WelsGetCodecVersion: {e}"))?;

    let version = unsafe { get_version() };

    // Determine ABI generation from version
    let abi = classify_abi(version.uMajor, version.uMinor)?;

    info!(
        "Loaded OpenH264 {}.{}.{} ({abi}) from {path}",
        version.uMajor, version.uMinor, version.uRevision
    );
    info!("{}", crate::third_party::OPENH264_ATTRIBUTION);

    // Resolve encoder creation/destruction symbols
    let create_encoder: libloading::Symbol<
        '_,
        unsafe extern "C" fn(*mut *mut ISVCEncoder) -> c_int,
    > = unsafe { lib.get(b"WelsCreateSVCEncoder\0") }
        .map_err(|e| format!("symbol WelsCreateSVCEncoder: {e}"))?;

    let destroy_encoder: libloading::Symbol<'_, unsafe extern "C" fn(*mut ISVCEncoder)> =
        unsafe { lib.get(b"WelsDestroySVCEncoder\0") }
            .map_err(|e| format!("symbol WelsDestroySVCEncoder: {e}"))?;

    let capabilities = OpenH264Capabilities {
        version: (version.uMajor, version.uMinor, version.uRevision),
        abi,
        supports_psnr: version.uMajor > 2 || (version.uMajor == 2 && version.uMinor >= 6),
        library_path: path.to_string(),
    };

    // Leak the symbols to get 'static function pointers, then forget them.
    // The Library will be kept alive in the OpenH264Api struct.
    let create_fn = *create_encoder;
    let destroy_fn = *destroy_encoder;

    Ok(OpenH264Api {
        capabilities,
        path: PathBuf::from(path),
        _library: lib,
        create_encoder: create_fn,
        destroy_encoder: destroy_fn,
    })
}

/// Map a version number to an ABI generation.
fn classify_abi(major: u32, minor: u32) -> Result<AbiGeneration, String> {
    if major < 2 {
        return Err(format!(
            "OpenH264 {major}.{minor} is too old (minimum 2.3.1)"
        ));
    }
    if major == 2 && minor < 3 {
        return Err(format!(
            "OpenH264 2.{minor} is too old (minimum 2.3.1, ABI 7)"
        ));
    }
    if major == 2 && minor < 6 {
        Ok(AbiGeneration::Abi7)
    } else {
        // 2.6.0+ or 3.x+: ABI 8 (forward-compat assumption)
        Ok(AbiGeneration::Abi8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tiny_library_is_named_a_placeholder_and_a_real_one_is_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        let stub = dir.path().join("libopenh264.so.8");
        std::fs::write(&stub, vec![0u8; 11_120]).expect("write stub");
        let hint = placeholder_hint(&stub);
        assert!(hint.contains("11 KB"), "{hint}");
        assert!(hint.contains("dnf swap noopenh264 openh264"), "{hint}");

        let real = dir.path().join("libopenh264.so.2.6.0");
        std::fs::write(&real, vec![0u8; 1_500_000]).expect("write real");
        assert_eq!(placeholder_hint(&real), "");
        assert_eq!(placeholder_hint(&dir.path().join("missing.so")), "");
    }
}

#[cfg(test)]
mod sandbox_folder_tests {
    use std::ffi::OsString;

    use super::*;

    #[test]
    fn the_snap_uses_its_folder_kept_across_refreshes() {
        let dir = sandbox_openh264_dir_from(
            Some(OsString::from("/home/greg/snap/lamco-rdp-server/common")),
            false,
            None,
            Some(OsString::from("/home/greg")),
        );
        assert_eq!(
            dir,
            Some(PathBuf::from(
                "/home/greg/snap/lamco-rdp-server/common/openh264"
            ))
        );
    }

    #[test]
    fn the_flatpak_uses_its_data_folder() {
        let dir = sandbox_openh264_dir_from(
            None,
            true,
            Some(OsString::from(
                "/home/greg/.var/app/io.lamco.rdp-server/data",
            )),
            Some(OsString::from("/home/greg")),
        );
        assert_eq!(
            dir,
            Some(PathBuf::from(
                "/home/greg/.var/app/io.lamco.rdp-server/data/openh264"
            ))
        );
        let without_xdg = sandbox_openh264_dir_from(None, true, None, Some("/home/g".into()));
        assert_eq!(
            without_xdg,
            Some(PathBuf::from(
                "/home/g/.var/app/io.lamco.rdp-server/data/openh264"
            ))
        );
    }

    #[test]
    fn a_native_install_has_no_sandbox_folder() {
        assert_eq!(
            sandbox_openh264_dir_from(None, false, Some("/x".into()), Some("/home/g".into())),
            None
        );
    }

    #[test]
    fn cisco_and_distribution_names_are_libraries_and_the_download_is_not() {
        for name in [
            "libopenh264-2.6.0-linux64.8.so",
            "libopenh264-2.4.1-linux64.7.so",
            "libopenh264.so",
            "libopenh264.so.8",
            "libopenh264.so.2.6.0",
        ] {
            assert!(is_openh264_library(name), "{name}");
        }
        for name in [
            "libopenh264-2.6.0-linux64.8.so.bz2",
            "libopenh264-2.6.0-linux64.8.so.signed.md5.txt",
            "libopenh264.a",
            "libx264.so.164",
        ] {
            assert!(!is_openh264_library(name), "{name}");
        }
    }

    #[test]
    fn cisco_s_file_is_found_in_the_folder_and_the_download_is_named_when_alone() {
        let dir = std::env::temp_dir().join(format!("lrs-openh264-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let packed = dir.join("libopenh264-2.6.0-linux64.8.so.bz2");
        std::fs::write(&packed, b"x").unwrap();
        assert_eq!(find_openh264_in_dir(&dir), None);
        assert!(
            sandbox_hint(&dir).contains("is still compressed"),
            "{}",
            sandbox_hint(&dir)
        );

        let library = dir.join("libopenh264-2.6.0-linux64.8.so");
        std::fs::write(&library, b"x").unwrap();
        assert_eq!(find_openh264_in_dir(&dir), Some(library));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(sandbox_hint(&dir).contains("Download"));
    }
}
