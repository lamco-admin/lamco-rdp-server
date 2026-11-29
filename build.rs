//! Build script for lamco-rdp-server
//!
//! Records the build's identity for `src/build_info.rs`, so every build says which release and
//! which source it came from without anyone editing anything:
//!
//! - `LAMCO_BUILD_COMMIT`, `LAMCO_BUILD_DIRTY`, `LAMCO_BUILD_DESCRIBE`: from git in a checkout,
//!   otherwise from the `SOURCE-IDENTITY` file the release tarball carries (the Flatpak, Snap and
//!   distribution builds start from that tarball), otherwise "unknown".
//! - `LAMCO_BUILD_TIME`: `SOURCE_DATE_EPOCH` when set, so reproducible builds stay reproducible,
//!   otherwise now, in UTC.
//! - `LAMCO_BUILD_PACKAGE`: `LAMCO_PACKAGE` when the packaging sets it, otherwise "rpm" or "deb"
//!   when rpmbuild or dpkg-buildpackage runs the build, otherwise empty (built from source).
//!   Flatpak and Snap are told apart at run time, from the sandbox.
//! - `LAMCO_BUILD_EDITION`: `LAMCO_EDITION`, which the Flatpak manifest and snapcraft.yaml set to
//!   "community". The server confirms it at run time against the package's embedded marker.

use std::process::Command;

fn run_command(program: &str, args: &[&str], fallback: &str) -> String {
    match Command::new(program).args(args).output() {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => fallback.to_string(),
    }
}

/// Reads the resolved version of a dependency straight from Cargo.lock, so
/// diagnostics report what this build actually linked rather than the
/// (possibly range-based) requirement in Cargo.toml.
fn cargo_lock_pkg_version(name: &str) -> String {
    let Ok(lock) = std::fs::read_to_string("Cargo.lock") else {
        return "unknown".to_string();
    };
    let needle = format!("name = \"{name}\"");
    lock.split("[[package]]")
        .find(|block| block.contains(&needle))
        .and_then(|block| {
            block
                .lines()
                .find_map(|line| line.trim().strip_prefix("version = \"")?.strip_suffix('"'))
        })
        .unwrap_or("unknown")
        .to_string()
}

/// Where the source came from: commit (short), whether tracked files had uncommitted changes, and
/// `git describe` against the release tags.
struct Source {
    commit: String,
    dirty: bool,
    describe: String,
}

fn source_from_git() -> Option<Source> {
    if !std::path::Path::new(".git").exists() {
        return None;
    }
    let commit = run_command("git", &["rev-parse", "--short=9", "HEAD"], "");
    if commit.is_empty() {
        return None;
    }
    let status = run_command(
        "git",
        &["status", "--porcelain", "--untracked-files=no"],
        "",
    );
    let describe = run_command(
        "git",
        &[
            "describe",
            "--tags",
            "--long",
            "--match",
            "v[0-9]*",
            "--abbrev=9",
        ],
        "",
    );
    Some(Source {
        commit,
        dirty: !status.is_empty(),
        describe,
    })
}

/// The release tarball's record of its source: `key=value` lines written by the tarball script.
fn source_from_identity_file() -> Option<Source> {
    let text = std::fs::read_to_string("SOURCE-IDENTITY").ok()?;
    let get = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    let commit = get("commit");
    if commit.is_empty() {
        return None;
    }
    Some(Source {
        commit: commit.chars().take(9).collect(),
        dirty: get("dirty") == "true",
        describe: get("describe"),
    })
}

fn build_time() -> String {
    let epoch = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .filter(|e| e.chars().all(|c| c.is_ascii_digit()) && !e.is_empty());
    let at = epoch.map_or_else(|| "now".to_string(), |e| format!("@{e}"));
    run_command("date", &["-u", "-d", &at, "+%Y-%m-%d %H:%M UTC"], "unknown")
}

fn package_kind() -> String {
    if let Ok(kind) = std::env::var("LAMCO_PACKAGE")
        && !kind.trim().is_empty()
    {
        return kind.trim().to_string();
    }
    if std::env::var_os("RPM_PACKAGE_NAME").is_some() {
        return "rpm".to_string();
    }
    if std::env::var_os("DEB_HOST_ARCH").is_some() || std::env::var_os("DEB_BUILD_ARCH").is_some() {
        return "deb".to_string();
    }
    String::new()
}

fn main() {
    let source = source_from_git()
        .or_else(source_from_identity_file)
        .unwrap_or(Source {
            commit: "unknown".to_string(),
            dirty: false,
            describe: String::new(),
        });
    println!("cargo:rustc-env=LAMCO_BUILD_COMMIT={}", source.commit);
    println!("cargo:rustc-env=LAMCO_BUILD_DIRTY={}", source.dirty);
    println!("cargo:rustc-env=LAMCO_BUILD_DESCRIBE={}", source.describe);
    println!("cargo:rustc-env=LAMCO_BUILD_TIME={}", build_time());
    println!("cargo:rustc-env=LAMCO_BUILD_PACKAGE={}", package_kind());
    println!(
        "cargo:rustc-env=LAMCO_BUILD_EDITION={}",
        std::env::var("LAMCO_EDITION").unwrap_or_default().trim()
    );
    // Kept for the startup banner's older lines.
    println!("cargo:rustc-env=GIT_HASH={}", source.commit);

    let pipewire_crate_version = cargo_lock_pkg_version("lamco-pipewire");
    println!("cargo:rustc-env=LAMCO_PIPEWIRE_VERSION={pipewire_crate_version}");
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-changed=SOURCE-IDENTITY");
    for var in [
        "SOURCE_DATE_EPOCH",
        "LAMCO_PACKAGE",
        "LAMCO_EDITION",
        "RPM_PACKAGE_NAME",
        "DEB_HOST_ARCH",
        "DEB_BUILD_ARCH",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    // Re-run when HEAD or the resolved ref target changes.
    //
    // HEAD is a symbolic ref on a branch (e.g. "ref: refs/heads/main") and its
    // file contents do not change between commits — only the resolved target
    // (refs/heads/<branch> for loose refs, packed-refs after gc) does. Watching
    // only HEAD leaves the commit stale across same-branch commits. The index and
    // the sources are watched too, so the modified flag follows edits. In a
    // worktree `.git` is a file, so the real directories come from git: a path
    // that doesn't exist would rerun this script, and recompile, on every build.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=crates");
    println!("cargo:rerun-if-changed=Cargo.toml");
    let git_dir = run_command("git", &["rev-parse", "--absolute-git-dir"], "");
    let common_dir = run_command(
        "git",
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        "",
    );
    if !git_dir.is_empty() {
        let git_dir = std::path::PathBuf::from(git_dir);
        let common_dir = if common_dir.is_empty() {
            git_dir.clone()
        } else {
            std::path::PathBuf::from(common_dir)
        };
        let watch = |path: std::path::PathBuf| {
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        };
        watch(git_dir.join("HEAD"));
        watch(git_dir.join("index"));
        watch(common_dir.join("packed-refs"));
        if let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD"))
            && let Some(ref_path) = head.trim().strip_prefix("ref: ")
        {
            watch(common_dir.join(ref_path));
        }
    }
}
