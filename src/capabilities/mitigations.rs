//! Automatic mitigations for known-risky capability combinations.
//!
//! These are startup-time, best-effort fixes for problems the capability
//! probes already diagnose but cannot fix by reprobing alone (environment
//! variables only take effect for future process launches). Each mitigation
//! is applied at most once per server startup, gated by its own config
//! toggle, and logs what it did at `info!` -- this is an action taken, not
//! just a detection.

use std::path::Path;

use tracing::{info, warn};

/// Filename for the environment.d drop-in written by
/// [`apply_gsk_renderer_workaround`].
const GSK_RENDERER_DROPIN_NAME: &str = "99-lamco-no-3d-gpu-mismatch.conf";

/// Contents of the environment.d drop-in.
const GSK_RENDERER_DROPIN_CONTENT: &str = "GSK_RENDERER=cairo\n";

/// Apply the `GSK_RENDERER=cairo` workaround for the GTK4-crash risk named by
/// the "Hardware encoding GPU" capability degradation: the encoding GPU's 3D
/// driver support lags its video support, so GTK4's default GL/Vulkan
/// renderer can crash apps launched inside the session.
///
/// Writes an environment.d drop-in (protects future logins/app launches) and
/// calls `systemctl --user set-environment` (protects new app launches in the
/// *current* session, mirroring the manual fix exactly). Does not affect
/// already-running apps or the compositor's own rendering path -- those are
/// different problems this mitigation does not target.
pub fn apply_gsk_renderer_workaround() {
    // Neither half reaches the desktop from a sandbox: Its config directory is the app's own,
    // which the session never reads, and it has no way to the user's service manager. Trying
    // only warned at every start, so name the command for the host instead.
    if crate::config::is_sandboxed() {
        info!(
            "The encoding GPU differs from the display GPU, which can crash GTK4 apps started in \
             this session. A sandboxed server can't set the session's environment; if that \
             happens, run on the host: systemctl --user set-environment GSK_RENDERER=cairo"
        );
        return;
    }

    let Some(config_dir) = dirs::config_dir() else {
        warn!("GSK_RENDERER mitigation skipped: could not resolve user config directory");
        return;
    };

    if let Err(e) = write_environment_dropin(&config_dir) {
        warn!("GSK_RENDERER mitigation: failed to write environment.d drop-in: {e}");
    }

    match std::process::Command::new("systemctl")
        .args(["--user", "set-environment", "GSK_RENDERER=cairo"])
        .status()
    {
        Ok(status) if status.success() => {
            info!(
                "Auto-mitigation: applied GSK_RENDERER=cairo (encoding GPU differs from \
                 display GPU -- protects GTK4 apps from a known crash risk)"
            );
        }
        Ok(status) => {
            warn!("GSK_RENDERER mitigation: systemctl --user set-environment exited with {status}");
        }
        Err(e) => {
            warn!("GSK_RENDERER mitigation: failed to run systemctl --user set-environment: {e}");
        }
    }
}

fn write_environment_dropin(config_dir: &Path) -> std::io::Result<()> {
    let dir = config_dir.join("environment.d");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join(GSK_RENDERER_DROPIN_NAME),
        GSK_RENDERER_DROPIN_CONTENT,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_environment_dropin_creates_expected_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_environment_dropin(tmp.path()).expect("write dropin");
        let written = std::fs::read_to_string(
            tmp.path()
                .join("environment.d")
                .join(GSK_RENDERER_DROPIN_NAME),
        )
        .expect("read back dropin");
        assert_eq!(written, "GSK_RENDERER=cairo\n");
    }

    #[test]
    fn write_environment_dropin_creates_missing_parent_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let nested = tmp.path().join("does-not-exist-yet");
        write_environment_dropin(&nested).expect("write dropin");
        assert!(nested.join("environment.d").is_dir());
    }
}
