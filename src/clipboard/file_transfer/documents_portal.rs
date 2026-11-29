//! Handing staged files to the desktop from inside a Flatpak.
//!
//! The Flatpak has no access to the user's files, so a file it stages exists only where the
//! sandbox can write. It stages in a folder of its own that the host sees at the same path (see
//! `retention`), and each finished file is exported through the Documents portal
//! (org.freedesktop.portal.Documents). The portal answers
//! with a document ID, and the file appears to the desktop at `<mount point>/<id>/<name>`, typically
//! `/run/user/<uid>/doc/<id>/<name>`. That path is what the paste hands over: file managers on the
//! host read it like any file, and the portal can grant other sandboxed apps access to it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use tracing::{debug, warn};

const DOCUMENTS_NAME: &str = "org.freedesktop.portal.Documents";
const DOCUMENTS_PATH: &str = "/org/freedesktop/portal/documents";

/// Exports each file through the Documents portal and returns the paths the desktop sees. Each
/// document is recorded in its file's paste folder, so removing the paste removes the document.
/// `persistent` documents outlive the desktop session, which disk storage needs and session storage
/// (files in memory, gone at logout) doesn't.
pub async fn export_for_host(paths: &[PathBuf], persistent: bool) -> Result<Vec<PathBuf>> {
    use std::os::unix::fs::OpenOptionsExt;

    let connection = zbus::Connection::session()
        .await
        .context("Couldn't connect to the session bus")?;
    let documents = zbus::Proxy::new(&connection, DOCUMENTS_NAME, DOCUMENTS_PATH, DOCUMENTS_NAME)
        .await
        .context("Couldn't reach the Documents portal")?;
    let mount_point: Vec<u8> = documents
        .call("GetMountPoint", &())
        .await
        .context("The Documents portal gave no mount point")?;
    let mount_point = mount_point_path(&mount_point)?;

    let mut exported = Vec::with_capacity(paths.len());
    for path in paths {
        // The portal takes an O_PATH descriptor and checks it names a file the host can see.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
            .open(path)
            .with_context(|| format!("Couldn't open {}", path.display()))?;
        // reuse_existing false: the portal lets the creator delete only a document it doesn't share
        // with an earlier Add of the same file, and the server deletes each one with its paste.
        // With true, every Delete was refused "Not enough permissions" (KDE and RHEL 10, 2026-11-21).
        let doc_id: String = documents
            .call("Add", &(zbus::Fd::from(&file), false, persistent))
            .await
            .with_context(|| format!("The Documents portal refused {}", path.display()))?;
        let host_path = document_path(&mount_point, &doc_id, path)?;
        debug!("Exported {} as {}", path.display(), host_path.display());
        if let Some(paste_dir) = path.parent() {
            super::retention::record_document(paste_dir, &doc_id);
        }
        exported.push(host_path);
    }
    Ok(exported)
}

/// Removes these documents from the Documents portal, in the background, when their paste goes.
pub fn forget(ids: Vec<String>) {
    if !crate::config::is_flatpak() {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    runtime.spawn(async move {
        if let Err(e) = delete_documents(&ids).await {
            warn!(
                "Couldn't remove {} document(s) from the Documents portal: {e:#}",
                ids.len()
            );
        }
    });
}

async fn delete_documents(ids: &[String]) -> Result<()> {
    let connection = zbus::Connection::session().await?;
    let documents =
        zbus::Proxy::new(&connection, DOCUMENTS_NAME, DOCUMENTS_PATH, DOCUMENTS_NAME).await?;
    for id in ids {
        documents
            .call::<_, _, ()>("Delete", &(id.as_str(),))
            .await
            .with_context(|| format!("Delete {id}"))?;
        debug!("Removed document {id} from the Documents portal");
    }
    Ok(())
}

/// The mount point arrives as a NUL-terminated byte string.
fn mount_point_path(raw: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;

    let bytes = raw.strip_suffix(&[0]).unwrap_or(raw);
    if bytes.is_empty() {
        return Err(anyhow!("The Documents portal gave an empty mount point"));
    }
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
}

/// `<mount point>/<document id>/<file name>`, the path the document has outside the sandbox.
fn document_path(mount_point: &Path, doc_id: &str, file: &Path) -> Result<PathBuf> {
    if doc_id.is_empty() || doc_id.contains('/') || doc_id == ".." {
        return Err(anyhow!(
            "The Documents portal gave an unusable document ID {doc_id:?}"
        ));
    }
    let name = file
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", file.display()))?;
    Ok(mount_point.join(doc_id).join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mount_point_drops_its_nul() {
        assert_eq!(
            mount_point_path(b"/run/user/1000/doc\0").expect("path"),
            PathBuf::from("/run/user/1000/doc")
        );
        assert!(mount_point_path(b"\0").is_err());
    }

    #[test]
    fn a_document_is_its_id_then_its_name() {
        let path = document_path(
            Path::new("/run/user/1000/doc"),
            "a1b2c3d4",
            Path::new("/run/user/1000/app/io.lamco.rdp-server/clipboard-files/3/report.pdf"),
        )
        .expect("path");
        assert_eq!(
            path,
            PathBuf::from("/run/user/1000/doc/a1b2c3d4/report.pdf")
        );
        assert!(document_path(Path::new("/run/user/1000/doc"), "../x", Path::new("/a/b")).is_err());
        assert!(document_path(Path::new("/run/user/1000/doc"), "", Path::new("/a/b")).is_err());
    }
}
