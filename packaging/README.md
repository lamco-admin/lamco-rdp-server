# Lamco RDP Server Packaging

This directory contains packaging resources for various distribution methods.

## Directory Structure

```
packaging/
├── aur/                           # Arch User Repository
│   └── PKGBUILD                           # AUR package build script
├── obs/                           # openSUSE Build Service (OBS)
│   ├── lamco-rdp-server.spec              # OBS-specific RPM spec
│   └── obs-initial-setup.sh               # Initial home project setup script
├── dbus/                          # D-Bus service files
│   ├── io.lamco.RdpServer.service         # Session bus activation (native)
│   ├── io.lamco.RdpServer.service.flatpak # Session bus activation (Flatpak)
│   └── io.lamco.RdpServer.System.conf     # System bus policy
├── debian/                        # Debian non-free packaging
│   ├── changelog                          # Debian changelog (dch format)
│   ├── control                            # Package metadata and dependencies
│   ├── copyright                          # DEP-5 license declaration
│   ├── rules                              # Build rules (dh + cargo)
│   ├── watch                              # Upstream version tracking
│   └── source/format                      # Source format (3.0 quilt)
├── gentoo/                        # Gentoo overlay, published with each release
│   ├── lamco-rdp-server.ebuild            # The ebuild (versioned when the overlay is made)
│   ├── lamco-rdp-server.pamd              # PAM service file
│   └── metadata.xml                       # Maintainer and USE flags
├── nix/                           # Nix flake, published with each release
│   ├── package.nix                        # The package expression
│   ├── source.nix                         # The release's version and tarball hash
│   ├── flake.nix                          # Package and NixOS module
│   └── flake.lock                         # The nixpkgs revision it was validated with
├── flatpak/                       # Flatpak packaging
│   ├── io.lamco.rdp-server.yml            # Flatpak manifest
│   ├── io.lamco.rdp-server.dbus-service   # D-Bus session service (Flatpak)
│   └── (desktop + metainfo in data/)      # Sourced from upstream tarball per Flathub policy
├── polkit/                        # PolicyKit authorization
│   └── io.lamco.RdpServer.policy          # System service authorization
├── rpmfusion/                     # RPM Fusion nonfree packaging
│   └── lamco-rdp-server.spec              # RPM spec file
├── snap/                          # Snap Store packaging
│   └── snapcraft.yaml                     # Snapcraft manifest
└── systemd/                       # Systemd service units
    ├── app-io.lamco.rdp-server.service    # User service
    └── lamco-rdp-server-system.service    # System service
```

## Installation Methods

### 1. Flatpak (Recommended for Desktop Users)

Build and install locally:

```bash
# Install Flatpak SDK
flatpak install flathub org.freedesktop.Platform//25.08
flatpak install flathub org.freedesktop.Sdk//25.08
flatpak install flathub org.freedesktop.Sdk.Extension.rust-stable//25.08

# Build and install
cd packaging/flatpak
flatpak-builder --user --install build-dir io.lamco.rdp-server.yml

# Run
flatpak run io.lamco.rdp-server
```

**Note:** PAM authentication is not available in Flatpak or Snap: the sandbox cannot
use the host's PAM stack. A sandboxed install that keeps the default
`auth_method = "pam"` refuses to start; set `auth_method = "none"` explicitly and
connect from trusted networks only, or use NLA (`security_mode = "hybrid"` with
`credssp_credentials`).

### 2. Native Installation (Full Features)

Install binaries and service files:

```bash
# Build
cargo build --release --features gui

# Install binaries
sudo install -Dm755 target/release/lamco-rdp-server /usr/bin/
sudo install -Dm755 target/release/lamco-rdp-server-gui /usr/bin/

# Install D-Bus service (for auto-start)
sudo cp packaging/dbus/io.lamco.RdpServer.service /usr/share/dbus-1/services/

# Install desktop entry
sudo cp data/io.lamco.rdp-server.desktop /usr/share/applications/

# Install icon
sudo install -Dm644 data/icons/io.lamco.rdp-server.svg \
    /usr/share/icons/hicolor/scalable/apps/io.lamco.rdp-server.svg
```

Install the PAM service file for your distribution (see
[PAM service file](#pam-service-file)). `auth_method = "pam"` is the default,
and without this file the server refuses to start:

```bash
sudo install -Dm644 packaging/pam/lamco-rdp-server /etc/pam.d/lamco-rdp-server         # Debian, Ubuntu
sudo install -Dm644 packaging/pam/lamco-rdp-server.fedora /etc/pam.d/lamco-rdp-server  # Fedora, RHEL
sudo install -Dm644 packaging/pam/lamco-rdp-server.suse /etc/pam.d/lamco-rdp-server    # openSUSE
sudo install -Dm644 packaging/pam/lamco-rdp-server.arch /etc/pam.d/lamco-rdp-server    # Arch
```

### 3. Systemd User Service

Run as a user service (starts with your session):

```bash
# Install user service
mkdir -p ~/.config/systemd/user
cp packaging/systemd/app-io.lamco.rdp-server.service ~/.config/systemd/user/

# Enable and start
systemctl --user daemon-reload
systemctl --user enable app-io.lamco.rdp-server
systemctl --user start app-io.lamco.rdp-server

# View logs
journalctl --user -u lamco-rdp-server -f
```

For auto-start on boot (before login):

```bash
sudo loginctl enable-linger $USER
```

### 4. Systemd System Service (Headless/Server)

Run as a system service with dedicated user:

```bash
# Create service user
sudo useradd -r -s /sbin/nologin lamco-rdp

# Install service files
sudo cp packaging/systemd/lamco-rdp-server-system.service /etc/systemd/system/
sudo cp packaging/dbus/io.lamco.RdpServer.System.conf /etc/dbus-1/system.d/
sudo cp packaging/polkit/io.lamco.RdpServer.policy /usr/share/polkit-1/actions/

# Reload and start
sudo systemctl daemon-reload
sudo systemctl enable lamco-rdp-server-system
sudo systemctl start lamco-rdp-server-system
```

**Note:** System service requires additional setup for graphical session access.

## PAM service file

`auth_method = "pam"` is the default. PAM looks up the service
`lamco-rdp-server` in `/etc/pam.d/` (or the vendor directory `/usr/lib/pam.d/`).
Without that file PAM applies the `other` service, which denies every login on
most distributions, so the server treats PAM as unavailable at startup and falls
back to no authentication with a warning naming the missing file. Every native
installation method therefore installs one:

| Installation method | PAM file | Installed to |
|---|---|---|
| APT (`.deb`, `packaging/debian`) | `pam/lamco-rdp-server` (`common-*`) | `/etc/pam.d/lamco-rdp-server` |
| RPM Fusion (`packaging/rpmfusion`) | `pam/lamco-rdp-server.fedora` (`system-auth`) | `/etc/pam.d/lamco-rdp-server` |
| OBS, Fedora and AlmaLinux targets | `pam/lamco-rdp-server.fedora` | `/etc/pam.d/lamco-rdp-server` |
| OBS, openSUSE targets | `pam/lamco-rdp-server.suse` (`common-*`) | `/usr/lib/pam.d/lamco-rdp-server` |
| AUR (`packaging/aur`) | `pam/lamco-rdp-server.arch` (`system-remote-login`) | `/etc/pam.d/lamco-rdp-server` |
| Gentoo ebuild | `files/lamco-rdp-server.pamd` (`system-remote-login`), `USE=pam` | `/etc/pam.d/lamco-rdp-server` |
| NixOS flake | `nixosModules.default` declares `security.pam.services.lamco-rdp-server` | generated by NixOS |
| Source build | install by hand, see [Native Installation](#2-native-installation-full-features) | `/etc/pam.d/lamco-rdp-server` |
| Flatpak, Snap | not applicable: sandboxed, PAM unavailable | none |

## D-Bus Service Activation

The D-Bus service file enables automatic server startup. When the GUI connects
to `io.lamco.RdpServer`, D-Bus will automatically launch the server if not running.

**Session Bus** (default): Used by user services and Flatpak.
- Service name: `io.lamco.RdpServer`
- Object path: `/io/lamco/RdpServer`

**System Bus**: Used by system service for multi-user access.
- Service name: `io.lamco.RdpServer.System`
- Requires polkit authorization

## Feature Availability by Installation Method

| Feature              | Flatpak | Native | Systemd User | Systemd System |
|---------------------|---------|--------|--------------|----------------|
| GUI                 | Yes     | Yes    | No*          | No*            |
| PAM Authentication  | No      | Yes*** | Yes***       | Yes***         |
| Hardware Encoding   | Yes**   | Yes    | Yes          | Yes            |
| Wayland Portals     | Yes     | Yes    | Yes          | Limited        |
| Credential Storage  | Yes     | Yes    | Yes          | Manual         |
| Auto-start          | Yes     | Yes    | Yes          | Yes            |

\* GUI runs separately and connects via D-Bus
\** Requires GPU passthrough configuration
\*** Needs the PAM service file, see [PAM service file](#pam-service-file)

## Troubleshooting

### D-Bus service not starting

Check if the service file is installed correctly:

```bash
# Session bus
dbus-send --session --print-reply \
    --dest=org.freedesktop.DBus /org/freedesktop/DBus \
    org.freedesktop.DBus.ListActivatableNames | grep lamco
```

### GUI can't connect to server

Ensure the server is running or D-Bus activation is configured:

```bash
# Check if server is running
pgrep -f lamco-rdp-server

# Try manual D-Bus activation
dbus-send --session --print-reply \
    --dest=io.lamco.RdpServer /io/lamco/RdpServer \
    org.freedesktop.DBus.Peer.Ping
```

### Systemd service fails to start

Check logs for details:

```bash
# User service
journalctl --user -u lamco-rdp-server -e

# System service
sudo journalctl -u lamco-rdp-server-system -e
```
