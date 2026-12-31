# lamco-rdp-server

### Wayland-native RDP server for Linux desktop sharing

Connect to your Linux desktop from any RDP client (Windows, macOS, Linux, iOS, Android). Built in Rust on [IronRDP](https://github.com/Devolutions/IronRDP) with native Wayland support via XDG Desktop Portal and PipeWire.

**[Product Page](https://lamco.ai/products/lamco-rdp-server/)** &nbsp;|&nbsp; **[Download](https://lamco.ai/download/)** &nbsp;|&nbsp; **[Open Source Crates](https://lamco.ai/open-source/)**

---

## Highlights

- **Sign-in on by default** -- A native install checks the desktop user's own system password
  (PAM), and a client without saved credentials gets a login screen the server draws itself. The
  Flatpak and the Snap sign in with NLA. Failed sign-ins are rate limited for each address and
  each account.
- **Safe to leave running** -- The server listens as soon as it starts and tells a client what
  it's waiting for, reopens a lost desktop session with the client still connected, and keeps
  remote access through a GNOME screen lock.
- **Wayland-native on every major desktop** -- GNOME, KDE Plasma, COSMIC and the wlroots
  compositors (Sway, Hyprland, niri, labwc, Wayfire), each through its own route, with no X11
  anywhere.
- **H.264 over EGFX** -- AVC420 and AVC444, with hardware encoding on by default: VA-API, NVENC
  and Vulkan Video, built into every package. Adaptive bitrate is on by default too.
- **RemoteFX Progressive** -- Clients that can't decode H.264, such as Android's RD Client and web
  clients built on IronRDP, get a compressed picture instead of raw pixels.
- **UDP transport** -- With Windows Remote Desktop, the picture can move to RDP's UDP side channel.
- **Clipboard in both directions, now in the Flatpak and the Snap too** -- Text, HTML, rich text,
  images and files.
- **Sound and microphone** -- Desktop audio plays on the client, and a client's microphone is
  heard on the desktop.
- **Monitors and resizing** -- Several monitors, and the desktop follows the client's window size
  where the compositor allows it.
- **Configuration GUI** -- A graphical settings tool for every option.
- **Every major package format** -- Flatpak, Snap, deb with an APT repository, RPM through RPM
  Fusion and the openSUSE Build Service, AUR, a Nix flake and a Gentoo overlay.

## Downloads

Pre-built packages are available from [GitHub Releases](https://github.com/lamco-admin/lamco-rdp-server/releases) and [lamco.ai/download](https://lamco.ai/download/).

### Community Edition (free to use)

| Format | Distro | Install |
|--------|--------|---------|
| **Flatpak** | Any Linux | `flatpak install --user lamco-rdp-server-*.flatpak`, or Lamco's repository: `flatpak install --user https://flatpak.lamco.ai/io.lamco.rdp-server.flatpakref` |
| **Snap** | Any Linux | `sudo snap install lamco-rdp-server` |

The Community Edition runs sandboxed and signs clients in with NLA.

**New in 1.4.6: The clipboard works in both directions in the Flatpak and the Snap.** Through
1.4.5 it went only from the client to Linux, and the other direction needed a native install. Text,
HTML, rich text, images and files now cross both ways: in the Flatpak on GNOME 45 and later and on
KDE Plasma, and in the Snap on GNOME and on Sway. Files pasted from the client reach the desktop
too. The Flatpak has keyboard and mouse on GNOME, KDE Plasma and COSMIC, and the Snap on every
supported desktop. See [Clipboard](#clipboard-flatpak-vs-native) below, and the
[release notes](release-notes/1.4.6.md) for what each package does on each desktop.

**Before the first start, set the NLA password.** The sandbox can't check the system password, so a client signs in with the desktop user's name and a password you set in the NLA section of the GUI's Security tab, and the server doesn't start without one. The Flatpak keeps the password in the desktop's secret store, so that has to be set up first, with a password of its own. The Snap does the same where its confinement lets it reach the secret store. On Ubuntu it doesn't in 1.4.6, and the Snap keeps the password in an encrypted file in its own folder, which only your user can read; a later release moves it to the secret store through the desktop's portal. To set up the secret store: On KDE Plasma, KDE Wallet asks how to encrypt the wallet (choose Blowfish unless you have a GPG key for it) and for a wallet password; on GNOME, a new keyring asks for a password. In the client, sign in with that username and password, not a Windows or Microsoft account. The release notes walk through the first start step by step.

**H.264 needs a GPU that encodes it.** The Flatpak and the Snap use VA-API, NVENC or Vulkan Video, but can't see the system's software H.264 library from their sandbox. On a machine without such a GPU, which includes most virtual machines, they send RemoteFX Progressive, which takes more bandwidth and processor time, and moving video falls behind. Use a native package there, or put Cisco's OpenH264 in the Flatpak's or the Snap's own folder: The release notes ("By GPU") have the four commands.

### Native / Distribution Packages

| Format | Distro | Install |
|--------|--------|---------|
| **DEB** | Debian 13, Ubuntu (amd64, arm64) | `sudo apt install ./lamco-rdp-server_*_amd64.deb`, or Lamco's APT repository, [apt.lamco.ai](https://apt.lamco.ai) |
| **RPM** | Fedora | `sudo dnf install lamco-rdp-server` from RPM Fusion nonfree, or the [openSUSE Build Service](https://download.opensuse.org/repositories/home:/lamco-development/) repository |
| **RPM** | openSUSE Tumbleweed, Leap 16.0 | the [openSUSE Build Service](https://download.opensuse.org/repositories/home:/lamco-development/) repository, then `sudo zypper install lamco-rdp-server` |
| **RPM** | AlmaLinux 10 (RHEL 10 family) | the [openSUSE Build Service](https://download.opensuse.org/repositories/home:/lamco-development/AlmaLinux_10/) repository, then `sudo dnf install lamco-rdp-server` |
| **AUR** | Arch Linux | `yay -S lamco-rdp-server` |
| **Nix flake** | NixOS | `lamco-rdp-server-nix-*.tar.gz` as a flake input; see [packaging/nix](packaging/nix/README.md) |
| **Overlay** | Gentoo | `lamco-rdp-server-gentoo-overlay-*.tar.gz`; see [packaging/gentoo](packaging/gentoo/README.md) |
| **Source** | Any (Rust 1.95+) | `cargo build --release --offline` |

The release notes give each repository's commands.

Native installs sign clients in with the system password (PAM), carry the clipboard on every supported desktop, and reach every desktop directly. They're free for a single server instance, for non-profits, and for non-commercial education or research; other production use needs a license from lamco.ai.

The source tarball on the Releases page includes vendored dependencies for offline builds.

## Platform Support

| Desktop Environment | Video | Input | Clipboard | Deployment |
|---------------------|:-----:|:-----:|:---------:|------------|
| **GNOME 45+** (Ubuntu 24.04, Fedora 42) | AVC444 | Portal+EIS | Portal | Flatpak or native |
| **GNOME 40-44** (RHEL 9, AlmaLinux 9) | AVC444 | Portal+EIS | -- | Flatpak or native |
| **KDE Plasma 6.3+** (openSUSE TW, Debian 13) | AVC444 | Portal+EIS | Klipper | Flatpak or native |
| **Sway / River** (wlroots) | AVC444 | wlr-direct | wl-clipboard | Native or Snap; Flatpak on hosts with Flatpak 1.14 or older |
| **Hyprland** (with xdg-desktop-portal-hyprland, recommended) | AVC444 | wlr-direct | wl-clipboard | Native or Snap; Flatpak on hosts with Flatpak 1.14 or older |
| **Hyprland** (with the hypr-remote community portal, not recently tested) | AVC444 | Portal | Portal | Flatpak or native |
| **COSMIC** (System76) | AVC420 | Portal+EIS | data-control | Native or Snap; Flatpak without clipboard |

**Notes:**
- GNOME 40-44 (RHEL 9) lacks Portal clipboard because RemoteDesktop v1 predates the clipboard API.
- KDE Portal clipboard has a known bug ([KDE#515465](https://bugs.kde.org/show_bug.cgi?id=515465)) on Plasma 6.3.90-6.5.5; fixed in 6.6+. Klipper D-Bus cooperation works on all KDE versions as a fallback.
- On wlroots compositors the server drives the compositor's own capture, virtual input and clipboard protocols. The native install and the Snap see them. Whether the Flatpak does depends on the host's Flatpak: from 1.16 on, Flatpak gives the app a Wayland security context and Sway and Hyprland then hide those protocols from it, so the Flatpak is view-only there (we measured 40 of Hyprland's 73 globals visible from the Flatpak with Flatpak 1.18). With Flatpak 1.14 and older, as on Ubuntu 24.04 and Debian 12, nothing is hidden and the Flatpak has input and clipboard too.
- The two Hyprland rows depend on which portal is installed. Hyprland's own portal (xdg-desktop-portal-hyprland) shares the screen but has no RemoteDesktop, so the server drives Hyprland directly over its Wayland protocols for capture, input and clipboard; that's the setup we test. The community hypr-remote portal adds RemoteDesktop, so the server can go through the portal for everything, the Flatpak included.
- COSMIC has had a RemoteDesktop portal since epoch 1.7, and the server uses it for capture, keyboard and pointer. Its portal has no clipboard, so the clipboard goes through the compositor's data-control protocol, which the Flatpak's sandbox can't reach. `prefer_no_dialog = true` in `[server]` takes the older route, which never asks for permission: keyboard injection plus a `/dev/uinput` pointer, which needs a native install.

For the full compatibility matrix with portal versions, session persistence, and deployment recommendations, see the [product page](https://lamco.ai/products/lamco-rdp-server/).

## Quick Start

```bash
# Start the server (native install). On the first start it makes a self-signed TLS certificate
# if none exists, in the configured location or, if that isn't writable, in your config folder.
lamco-rdp-server -vv

# Or use the GUI, which can also start the server at login
lamco-rdp-server-gui
```

Then connect from any RDP client (Windows Remote Desktop, FreeRDP, Remmina, etc.) to port 3389 and
sign in with the desktop user's password. For the Flatpak and the Snap, set the NLA password first
(see [Community Edition](#community-edition-free-to-use)). `scripts/generate-certs.sh` makes a
certificate by hand, for a name or a validity you choose.

## Starting with Nobody at the Screen

The server listens as soon as it starts. Until the desktop has given it a session, a client that
signs in sees a screen saying what the server is waiting for, and on the same connection that
screen becomes the desktop once permission is given. If someone at the computer declines, the
client is told so and the server stops; start it again to be asked again.

Whether the desktop asks for permission depends on the desktop and how the server is installed:

| Desktop | Native install | Flatpak or Snap |
|---------|----------------|-----------------|
| GNOME 46 and later | No dialog: the server uses Mutter's own remote desktop interface | The screen-sharing dialog at the first start; allow it with remembering on |
| KDE Plasma 6 | The Remote Control dialog at the first start; tick Allow restoring on future sessions. Or turn on "KDE: start without the permission dialog" on the GUI's Server tab, and it never asks | The dialog, as natively. For none at all, run `flatpak permission-set kde-authorized remote-desktop io.lamco.rdp-server yes` on the host |
| COSMIC | The Allow remote control dialog at the first start: pick the screen in it, then choose Always allow, since Allow once lasts only until the server stops. Or set `prefer_no_dialog = true` for a route that never asks (needs /dev/uinput access) | The dialog, as natively |
| Sway, niri, labwc, Wayfire, Hyprland | No dialog | Depends on what the sandbox can reach; the screen-sharing dialog or picker if it needs the portal |

On niri the Flatpak can show the desktop but not control it: niri hides its capture and input
protocols from Flatpak's sandbox and has no remote control behind the portal yet. niri up to 26.04
also shares its screen only as GPU buffers, so on a machine where the CPU can't read those (most
virtual machines) the Flatpak has no picture and tells the client so. A native install on niri
has neither limit.

Once permission is remembered, later starts need nobody at the screen. To have the server ask
the desktop only once a client has signed in, set `desktop_session = "on-connect"` in `[server]`
(or the matching switch on the GUI's Server tab). That needs a sign-in (PAM or an NLA password)
unless the server listens on localhost. Once asked, the session stays for later connections, so a
client that reconnects finds the desktop at once. To have it let go a minute after the last client
leaves, so the desktop shows no sharing indicator while nobody's connected, also set
`release_when_idle = true`; each connection after that waits for a new session.

To start the server only when a client connects (native packages), enable its socket:
`systemctl --user enable --now app-io.lamco.rdp-server.socket`, and disable the service if you
enabled it yourself. systemd holds port 3389, starts the server for the first connection and
leaves it running after; the desktop is asked only once a client has signed in, as with
`on-connect`. The Debian and Ubuntu packages start the service at every login for every user;
with the socket enabled as well, that service takes the socket's port at login and likewise
waits for a sign-in before asking the desktop. Change the address with
`systemctl --user edit app-io.lamco.rdp-server.socket`.

Someone at the computer can stop the sharing from the desktop's indicator (KDE's Remote Control
notification, GNOME's sharing indicator). The client is told, and the server stops with status
77, which the packaged service doesn't restart; start it again to share again. A portal that
crashes is different: The server rebuilds its capture, or exits with status 75 so the service
starts a fresh one. A configuration under which no client could sign in (NLA with no password,
PAM that can't authenticate here, or asking on connect with no sign-in on a routable address)
stops the server at start with status 78, which the service doesn't retry either.

GNOME stops sharing the screen while it's locked, so the server keeps the desktop from idling
and locking while a client is connected. If it locks anyway (locked at the computer, or by the
idle lock once nobody's connected), the server keeps listening and shows clients that the desktop
is locked. A client that signs in (with PAM or the NLA password) unlocks it, and the desktop comes
back; a client that was already connected when it locked is asked to reconnect and sign in, so a
lock made at the computer isn't undone behind anyone's back. After "Switch user" GNOME also
paints nothing for the desktop while another session is on screen: A sign-in switches back to it
from the login screen, and while another person's session is on screen the client is told so and
the desktop comes back when someone switches back to it at the computer. The Snap needs two
interfaces connected for this, which snapd doesn't connect by itself:
`sudo snap connect lamco-rdp-server:login-session-observe` and
`sudo snap connect lamco-rdp-server:login-session-control`. Without them it tells clients to unlock
the desktop at the computer. Turn that off with
`unlock_on_sign_in = false` in `[server]`; the desktop then comes back when it's unlocked at the
computer. KDE, COSMIC and Sway keep sharing through a lock, so a client sees the lock screen
there and unlocks it by typing the password.

## Building from Source

**Requirements:** Rust 1.95+, OpenSSL dev, PipeWire dev, `nasm` (optional, 3x faster OpenH264)

```bash
cargo build --release                                    # software H.264
cargo build --release --features gui                     # with configuration GUI
cargo build --release --features "gui,vaapi"             # with VA-API hardware encoding
cargo build --release --features "gui,wayland,libei"     # full-featured for wlroots
```

| Feature flag | What it enables |
|-------------|-----------------|
| `gui` | Graphical configuration tool (iced) |
| `vaapi` | VA-API hardware encoding (Intel/AMD) |
| `nvenc` | NVENC hardware encoding (NVIDIA) |
| `wayland` | Native wlroots protocol support (wlr-direct) |
| `wl-clipboard` | Clipboard via wl-data-control for wlroots compositors |
| `libei` | Portal + EIS input for Flatpak on wlroots |
| `pam-auth` | PAM authentication (native only, not in Flatpak or Snap) |

A source build that uses PAM (the default `auth_method`) also needs the PAM service
file for your distribution in `/etc/pam.d/lamco-rdp-server`; without it the server
refuses to start. The files are in `packaging/pam/`, and
[packaging/README.md](packaging/README.md#pam-service-file) lists which one each
distribution uses.

## Architecture

```
lamco-rdp-server/
  src/
    server/         RDP listener, TLS, session management
    rdp/            Channel multiplexing (EGFX, clipboard, audio, input)
    egfx/           H.264 encoding pipeline (OpenH264, VA-API, NVENC)
    clipboard/      Clipboard orchestration (Portal, Klipper, wl-clipboard)
    health/         Session health monitor and D-Bus signal relay
    audio/          Audio capture and encoding (PCM, Opus)
    damage/         SIMD tile-based frame differencing
    session/        XDG Desktop Portal strategies and persistence
    gui/            Configuration GUI (iced)
  bundled-crates/
    lamco-clipboard-core/     Clipboard protocol core
    lamco-rdp-clipboard/      IronRDP clipboard backend
  packaging/        Flatpak manifest, systemd units, polkit, D-Bus config
```

## Open Source Foundation

lamco-rdp-server is built on a set of published Rust crates available on [crates.io](https://crates.io/search?q=lamco):

| Crate | Purpose |
|-------|---------|
| [lamco-portal](https://crates.io/crates/lamco-portal) | XDG Desktop Portal integration |
| [lamco-pipewire](https://crates.io/crates/lamco-pipewire) | PipeWire screen capture with DMA-BUF |
| [lamco-video](https://crates.io/crates/lamco-video) | Video frame processing |
| [lamco-rdp](https://crates.io/crates/lamco-rdp) | Core RDP protocol types |
| [lamco-rdp-input](https://crates.io/crates/lamco-rdp-input) | Input event translation (200+ key mappings) |
| [lamco-wayland](https://crates.io/crates/lamco-wayland) | Wayland protocol bindings |

These crates are MIT/Apache-2.0 licensed. See [lamco.ai/open-source](https://lamco.ai/open-source/) for documentation and details.

The server also depends on a [fork of IronRDP](https://github.com/lamco-admin/IronRDP) that carries my own IronRDP work before it is published upstream, and the `ironrdp-egfx` crate that Devolutions does not yet publish to crates.io. 1.4.6 builds on upstream master as of 2026-11-20 plus five of my pull requests still in review there: [#2452](https://github.com/Devolutions/IronRDP/pull/2452), [#2465](https://github.com/Devolutions/IronRDP/pull/2465), [#2466](https://github.com/Devolutions/IronRDP/pull/2466), [#2470](https://github.com/Devolutions/IronRDP/pull/2470) and [#2553](https://github.com/Devolutions/IronRDP/pull/2553). Contributions to upstream IronRDP are ongoing.

## Troubleshooting

**First connection fails, second succeeds** -- Normal TLS behavior. The RDP client rejects the self-signed certificate on first attempt, then retries after accepting it. The acceptance is cached for subsequent connections.

**Clipboard not working (Flatpak)** -- The server's log says at start when a session has no clipboard. On COSMIC the Flatpak has none: COSMIC's portal has no clipboard and the sandbox can't reach the compositor's. On Sway, Hyprland and niri with Flatpak 1.16 or later the Flatpak is view-only. On RHEL 9 and other distributions whose RemoteDesktop portal is version 1 (GNOME 40 to 44), the portal predates the clipboard. A native install has the clipboard in all three cases except the last.

**Permission dialog on every start** -- The desktop didn't remember the permission. Allow it with remembering on (GNOME's portal), or choose Always allow (COSMIC); see [Starting with Nobody at the Screen](#starting-with-nobody-at-the-screen). A native install on GNOME 46 and later needs no permission at all.

**A client sees "Waiting for permission"** -- The server is up, and the desktop's permission dialog is waiting for someone at the computer. The screen says what to do there.

**The server is running and no client can connect** -- A firewall on the desktop is the usual cause: Omarchy and CachyOS, for two, ship `ufw` enabled, and the server's log shows nothing because no connection ever reaches it. Open the server's port for TCP and UDP, 3389 unless you changed it: `sudo ufw allow 3389`, or `sudo firewall-cmd --permanent --add-port=3389/tcp --add-port=3389/udp && sudo firewall-cmd --reload` with firewalld.

**"WelsCreateSVCEncoder failed" and the picture comes as RemoteFX (Fedora)** -- Fedora installs `noopenh264`, a placeholder for OpenH264 with no encoder in it; the server's warning names the file and its size. For software H.264 install Cisco's build: `sudo dnf swap noopenh264 openh264`. A GPU encoder (VA-API) needs neither.

**Resizing the client window doesn't resize the desktop (labwc 0.8)** -- labwc 0.8.1, which openSUSE Leap 16.0 ships, refuses every output mode change, so the desktop keeps the size it started with and the session carries on at that size. labwc 0.20 accepts the same request. This is a limit of that labwc version; the server logs "configuration rejected by compositor" once for each request.

## Clipboard: Flatpak vs Native {#clipboard-flatpak-vs-native}

Text, HTML, rich text, images and files cross in both directions wherever the server has a clipboard.

| Desktop | Native install | Flatpak | Snap |
|---------|----------------|---------|------|
| GNOME 45 and later | Yes | Yes, through the portal | Yes, through the portal |
| GNOME 40 to 44 (RHEL 9) | No: the portal predates the clipboard | No | No |
| KDE Plasma 6 | Yes | Yes | Not tested |
| COSMIC | Yes | No: the portal has no clipboard | Not tested |
| Sway, Hyprland, niri and other wlroots desktops | Yes | With Flatpak 1.14 or older on the host; otherwise the Flatpak is view-only | Yes |

A file pasted from the client is kept for 24 hours whatever the client does, in memory by default (`clipboard.pasted_files`, `clipboard.pasted_file_hours`).

## License

[Business Source License 1.1 (BSL)](LICENSE)

**Community Edition** (Flatpak, Snap): **Free to use** -- no license purchase required.

**Native / distribution packages:** Free for a single server instance, for non-profit organizations, and for non-commercial education or research. A competing product or service isn't covered by any of these.

| Plan | Price | Servers | Applies To |
|------|-------|---------|-----------|
| Community Edition | Free | Unlimited | Flatpak, Snap |
| Single Instance | Free | 1 | Any |
| Non-profit | Free | Unlimited | Any |
| Personal | $4.99/mo or $49/yr | 1 | Native/distro |
| Team | $149/yr | Up to 5 | Native/distro |
| Business | $499/yr | Up to 25 | Native/distro |
| Corporate | $1,499/yr | Up to 100 | Native/distro |
| Enterprise | Custom | Unlimited | Native/distro |

**Converts** to Apache License 2.0: Version 1.4.6 on 2029-12-01. Each release has its own date, about three years after it was published.

See [lamco.ai](https://lamco.ai) for full pricing and licensing details.

## Contributing

Contributions welcome. Please open an issue before starting significant work.
