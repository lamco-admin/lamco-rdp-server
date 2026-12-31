# Changelog

All notable changes to lamco-rdp-server will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed
- Direct Wayland capture skips queued pictures when the encoder falls behind and passes the
  compositor's damage rectangles to the encoder on consecutive frames.
- EGFX uses the configured stream rate when estimating how many frames fit in a round trip.

## [1.4.6] - 2026-11-29

This release makes the server safe to leave running: Sign-in is on by default, the server
listens while it waits for the desktop's permission and tells a client what it's waiting for, a
lost desktop session is reopened with the client still connected, and remote access survives a
screen lock on GNOME. Hardware encoding now produces a picture every client can decode and is on
by default, the Flatpak and the Snap do nearly everything the native packages do, and clients that
can't decode H.264 get a compressed picture instead of raw pixels. The release notes
(`release-notes/1.4.6.md`) say what to expect on each desktop, package, GPU and client.

### Upgrading from 1.4.5

What changes without being asked for. Each item has its entry below.

- **Clients must sign in.** `security.auth_method` now defaults to `"pam"`: A config file that
  doesn't set it asks for the desktop user's system password. The Flatpak and the Snap sign in
  with NLA and won't start until a password is set (GUI, Security tab, or
  `lamco-rdp-server --set-nla-password`). To keep serving without a sign-in, set
  `auth_method = "none"`.
- **COSMIC asks for permission at the first start.** The server now uses COSMIC's RemoteDesktop
  portal: Pick the screen in the dialog and choose "Always allow".
  `server.prefer_no_dialog = true` keeps the old route.
- **The mouse wheel's direction is corrected.** It was inverted; undo any setting made on the
  client to compensate.
- **A one-monitor client on a host with several outputs sees the primary output only.**
  `display.monitors = "all"` shows them all, as before.
- **A second connection no longer waits for the first to end.** With no sign-in it takes the
  desktop over, with NLA it takes over once signed in, and with PAM it's refused at once.
- **Stopping the share from the desktop's indicator stops the server**, and so does declining
  the permission dialog. The packaged service doesn't restart it; start it again to share again.
- **On GNOME, signing in unlocks a locked desktop** (`server.unlock_on_sign_in = false` turns
  that off), and the desktop doesn't idle-lock while a client is connected.
- **Hardware encoding and adaptive bitrate are on by default.** A host with no usable hardware
  encoder keeps encoding in software. A config file that turns either off keeps it off.
- **Pasted files are kept for 24 hours** in the user's runtime directory, in memory, and are
  gone at logout (`clipboard.pasted_files`, `clipboard.pasted_file_hours`).
- **`cursor.auto_mode` is off by default**, and `damage_tracking.method` defaults to
  `"hybrid"`, which is what the server always did.
- **`[security]` can no longer be set from `LAMCO_` environment variables.**
- **The Snap is built on core26 and the Flatpak on the freedesktop 26.08 runtime.** For sound
  and for unlocking at sign-in the Snap needs interfaces connected by hand (see Fixed and
  Added).
- **Packagers:** Rust 1.95; a PAM service file, a socket unit (installed, not enabled) and a
  user unit whose only hardening is `UMask`, `LimitCORE` and `KeyringMode`; the encoders are a
  workspace crate, and the packages build with `vaapi`, `nvenc` and `vulkan-video`.

### Added

#### Signing in

**A login screen drawn by the server, for PAM sign-in.** Without NLA, mstsc sends no password unless
one is saved for the server, and expects the server to show its own logon screen; with PAM it got
"Username cannot be empty" and a protocol error. A connection whose credentials are missing or
rejected now sees a login form drawn by the server in the configuration GUI's style, with the
server certificate's SHA-256 fingerprint at the bottom to compare with the client's certificate
dialog. Until PAM accepts the desktop owner the client gets no desktop frames, cursor, clipboard,
audio or microphone path, and its keyboard and mouse reach only the form. Typing follows the
client's keyboard layout and its Num Lock and Caps Lock state, and the form shows a plain arrow
pointer for clients that draw none of their own. Extra PAM prompts (a one-time code, an expired
password) are shown on the screen and answered there, which the Client Info path could never do.
Five failed attempts or three minutes without signing in close the connection, and attempts count
toward the sign-in limits (see Security). Nothing is stored. The form's font comes from
fontconfig, so it appears on hosts whose default sans font is a single variable-font file, as on
RHEL 10. A view-only server offers no form, since nobody could type into it: A client with saved
credentials signs in, and one without is refused with the reason.

**The Flatpak and the Snap sign clients in with NLA.** PAM can't work inside either sandbox, so
`auth_method = "pam"` there, whether it comes from the default, a generated file or one written by
hand, now means NLA with the desktop user's name and a password kept in the sandbox's secret
store. Set the password on the GUI's Security tab, which has a new NLA section showing the
username and whether a password is stored, or with `lamco-rdp-server --set-nla-password`. Until
one is stored the server refuses to start and names both ways to set it; it never falls back to
no sign-in, and it refuses before any permission dialog is raised on the desktop. An explicit
`auth_method = "none"` is left alone.

#### Starting up and staying connected

**The server listens from the moment it starts, and tells a client what it's waiting for.** The
server used to create the desktop session before it opened its port, so while the desktop's
permission dialog waited, for minutes or forever on an unattended machine, every client was
refused and couldn't tell a waiting server from a broken one. It now listens at once. A client
that signs in before the desktop is there sees a notice drawn like the login screen: "Starting
the remote desktop", then after 10 seconds "Waiting for permission on HOST's screen" with what
someone has to do there. When permission is given, the same connection becomes the desktop. If
it's declined, the client is told so and the server stops with status 77. The GUI's Status tab
and the packaged units' `systemctl status` line show the same waiting and listening states, and
`lamco-rdp-server --grant-permission` asks for the permission without waiting for a client.

**The desktop can be asked for its session only once a client has signed in**
(`server.desktop_session = "on-connect"`, also a switch on the GUI's Server tab). The default,
`"at-start"`, asks as the server starts, as before. With `"on-connect"` nothing is asked for or
shared until the first client has signed in; a bare TCP connection or a client still on the login
screen never raises a dialog. Once asked for, the session stays for later connections, so a client
that reconnects finds the desktop at once. `server.release_when_idle = true` (off by default)
lets the session go a minute after the last client leaves, so the desktop shows no sharing
indicator while nobody's connected, and asks again at the next sign-in. With no sign-in configured
on an address other machines can reach, `"on-connect"` would let anyone who reaches the port put a
dialog on the host's screen, so the server refuses to start that way and says what to change.

**systemd can start the server for the first connection.** Every native package installs
`app-io.lamco.rdp-server.socket` beside the service, without enabling it. Enabled, systemd holds
port 3389, starts the server when a client connects and leaves it running after. Started this
way the server asks the desktop only once a client has signed in, as with
`desktop_session = "on-connect"`. Change the address with
`systemctl --user edit app-io.lamco.rdp-server.socket`.

**Ways to start with nobody at the screen, for each desktop.** On KDE Plasma the GUI's Server tab
has "KDE: start without the permission dialog", which records the server as authorized for
remote desktop in KDE's permission store so the Remote Control dialog never appears; the Flatpak
can't reach that store and shows the command to run on the host instead. On COSMIC,
`server.prefer_no_dialog = true` (off by default, also on the Server tab) keeps the server on
the route that never asks: The compositor's own screen capture, a virtual keyboard and a pointer
through `/dev/uinput`. That route needs access to `/dev/uinput`, places the pointer on the
focused output when there are several, and carries the clipboard through data-control instead of
the portal. The README's new section "Starting with Nobody at the Screen" says what each desktop
asks for each kind of install and what to answer so it isn't asked again.

**The desktop doesn't suspend or idle-lock while a client is connected.** The server takes an
inhibitor through the Inhibit portal when a client connects and releases it when the client
leaves, natively, in the Snap and in the Flatpak. GNOME ends a remote session when the screen
locks, so idle is held off along with suspend. On Debian 13 (GNOME 48) the portal accepts the
request and registers nothing, so on GNOME the server checks that an inhibitor arrived and takes
GNOME's own where none did; where that is refused too, it warns and says what to change in the
desktop's settings. Desktops whose portal has no Inhibit backend (xdg-desktop-portal-wlr) go on
without one.

**Clients reconnect on their own after a dropped connection.** The server never handed out an
auto-reconnect cookie, so after any network drop mstsc and other clients ended the session instead
of reconnecting. A client now gets a cookie once it is signed in (at once with no login required,
after the login screen or saved credentials otherwise, never while it is still on the login screen,
where it could otherwise use the cookie to skip the login). Coming back with that cookie goes
straight to the desktop. If a client's UDP transport dies after its graphics moved onto it, the
server now ends the connection at once instead of sending the graphics over TCP, which mstsc does
not accept: The screen froze until mstsc gave up about 19 seconds later. Now the client reconnects
immediately.

**UDP transport for graphics (`[udp_transport]`, off by default).** With `enabled = true`, also a
switch on the GUI's Server tab, the server offers a client the RDP-UDP side channel after its TLS
or NLA handshake and moves graphics onto it once the client confirms, which keeps the picture
moving on a lossy link where TCP would stall. `bind_addr` sets the UDP address; left empty, the
socket binds to the address the client reached over TCP, which mstsc needs on a host with several
addresses. A client that declines, or whose UDP handshake fails, stays on TCP. If the UDP
transport dies after graphics moved onto it, the server ends the connection so the client
reconnects at once, since mstsc doesn't accept graphics moved back to TCP. The transport and its
handshake log at the configured log level. The transport itself is IronRDP's, where our fixes for
mstsc over IPv6 and for a late UDP confirmation were merged.

**The GUI can start the server when you log in** (Server tab, "Start the server when I log in"). The
server starts without a window, from the saved configuration, and the GUI finds it when opened. The
Flatpak asks the Background portal for it, the Snap uses snapd's autostart, and a native install
enables its systemd user unit.

**The Snap and the Flatpak tell the person at the desktop who's connected.** A notification says
when a client has connected, once it has stayed 2 s and logged in (so mstsc's probes and failed
logins say nothing), and when it leaves, with how long it stayed (`notifications.on_connect`, on by
default, also in the GUI's Status tab). Another says when the server is waiting on the
screen-sharing permission dialog, and goes away once it's answered. Error notifications, which only
the Flatpak sent, now come from the Snap too.

#### Display

**A client resize changes the output mode on KDE Plasma too.** `display.resize_drives_output_mode`
only worked on wlroots compositors; on KWin a resize request re-created the capture stream and the
desktop kept its size, with nothing logged, so a phone asking for a portrait 800x1280 desktop got a
scaled-down landscape one. The server now also drives KWin's `kde_output_management_v2`: it switches
to an advertised mode of the requested size, or adds a custom mode for it (KWin whose output
management is version 18 or later, on outputs that allow custom modes, such as virtual GPUs) and
switches once KWin announces it. When the
client leaves, the original mode comes back and the output's custom-mode list is put back as the
user had it. The protocol XML is vendored from plasma-wayland-protocols (MIT-CMU).

**A client resize changes the output mode on COSMIC too, where COSMIC allows it.** cosmic-comp
implements the wlroots output management protocol, but the server only used it on wlroots desktops
and KWin. It now drives COSMIC's outputs as well. COSMIC releases up to Pop!_OS 26.04's keep a screen
capture at the size it started with (fixed upstream in pop-os/cosmic-comp#3085), which would leave
the client a corner of the bigger desktop. So when the capture is still at the old size 3 seconds
after the output changed, the server puts the output back, says so once in the log, and leaves the
output alone for later resizes. With a COSMIC that carries the fix, resizing simply works.

**A headless GNOME session can follow the client's display scale** (`display.dpi_aware`, off by
default). The client's desktop scale becomes the virtual monitor's on GNOME 50 and later, at
connection and when it changes. A real monitor keeps the local user's scale.

**The server works out the picture's orientation where the compositor doesn't say.** KWin's
virtual output can deliver frames flipped and mirrored with nothing in the stream saying so. With
`display.frame_transform = "auto"`, the default, and no hint from the compositor, the server
moves the desktop pointer to a known point on the first connection, finds where it shows up in
the frame, and corrects the orientation from that. The result is kept under
`~/.local/share/lamco-rdp-server/calibration/`, so later starts don't repeat it. It's skipped when
the pointer isn't drawn into the frames, and it takes at most five samples.

#### Video

**NVENC and Vulkan Video encode desktop sessions, AVC444 included, and every package has them.**
In 1.4.5 the packages were built with VA-API alone, and even a source build with NVENC or Vulkan
Video still encoded desktop sessions in software, because only VA-API was reached from one. Both
now serve AVC420 and AVC444, in full-range BT.709 like the other encoders, and follow adaptive
bitrate (NVENC live, Vulkan Video with a new session when the rate moves a lot). A build with
NVENC loads NVIDIA's library when it's needed, so the same binary starts on hosts without the
NVIDIA driver. NVENC's quality preset runs without lookahead, which a live capture can never
fill. When no Vulkan adapter can encode, the error names each adapter it found and says that
Intel Arc needs VA-API. The Vulkan instance is made once per process and the encoder thread is
stopped before the process exits, which ends a silent fall to software after about 33 sessions
and a crash at exit on NVIDIA.

**The hardware encoder is chosen for the GPU that's there.** An empty
`hardware_encoding.backend_priority`, now the default, is automatic among the encoders the build
has: NVIDIA gets NVENC first, Intel VA-API, and AMD Vulkan Video, with the others after. The old default order sent every AVC444
session on an NVIDIA GPU to software encoding. A list written in the config is used as written,
and the list older versions saved as their default is treated as automatic. `vaapi_device =
"auto"`, the new default, takes the first render node that can encode H.264, where the old default
of `/dev/dri/renderD128` fell back to software without a word on hosts whose encoder sits on
another node. `vulkan_device`, which nothing read, now selects the adapter (`"auto"`,
`"discrete"`, `"integrated"`, an index or a name). `fallback_to_software = false` is honored: A
host whose hardware encoder can't be opened sends RemoteFX Progressive instead of encoding with
OpenH264.

**Mixed-codec frames: Lossless text beside H.264 (`[egfx.multicodec]`, off by default).** Each 64x64
tile is routed on its own: Text and flat UI go lossless with ClearCodec, content that keeps moving
or looks like a photo goes H.264, and a frame carries both, with H.264 painted only over the tiles it
owns. A large change (window switch, scrolling) goes out as H.264 at once, and tiles are then
replaced with lossless ones as they settle, text first, within a bandwidth budget and only while the
client keeps up. What is stale is decided by comparing each tile with what the client was last
sent, not by compositor damage. On a KDE test desktop with xfreerdp3 the client's picture matched the VM's own
screendump exactly once settled, against a mean difference of 1.2 per pixel with AVC444, and typed
text arrived exactly. Needs a client at EGFX 10.4 or later; others get H.264 only. Settings are in
the config file and the GUI's EGFX tab.

**Planar for EGFX 8.0 clients.** A client that negotiates EGFX 8.0 alone decodes neither H.264 nor
RemoteFX Progressive and got raw pixels. It now gets each update as RDP 6.0 Planar when that's
smaller. A whole 1280x800 desktop went from 4.1 MB to 94 KB, and a session with a full-screen
animation from 507 MB to 102 MB for the same frames, at about half as much CPU again. The picture
is lossless and decodes the same in FreeRDP and IronRDP.

**A minimized client costs nothing to serve.** A client that asks for no output (Suppress Output)
gets no frames until it asks again, and then a full picture, instead of having a picture it can't
show encoded and sent. It takes effect once a connection has been sent a frame and the request has
held for a second, because mstsc also sends it during its handshake and clients pulse it under
load. With a full-screen animation, 8 s minimized went from 172 frames and 1.86 s of server CPU to
none and 0.48 s.

**`egfx.h264_content_mode` selects OpenH264's content tuning, and defaults to `"camera"`.** Screen
mode, the only behavior until now, favors sharp text but codes every switch between AVC444's main
and aux pictures as a keyframe, because the two pictures share one encoder and look nothing alike.
Camera mode keeps those switches as P-frames: With mstsc on a KDE desktop it cut keyframes from
10.8% to 4.4% of frames and keyframe bytes from 40% to 13% of the video, with no visible
difference in text. A comparison at 2x zoom measured text 1.9 dB lower (PSNR), so set `"screen"`
if text sharpness matters more than keyframe cost. The setting is in the config file and the
GUI's EGFX tab, and applies to the software encoder only.

**A warning when Mesa's AMD VA-API driver is known to corrupt hardware H.264 encoding.** Mesa
26.0.0 through 26.2.0 has a regression, fixed in 26.2.1, that corrupts VA-API encode output on AMD
(radeonsi) GPUs; Ubuntu 25.10 and 26.04 shipped inside that range. The VA-API encoder checks the
driver at start and logs a warning naming the Mesa version it found, the version with the fix and
the ways around it. The automatic encoder order puts Vulkan Video first on AMD, so this matters
where VA-API was chosen by hand or Vulkan Video can't encode. Intel's driver is a separate
codebase and isn't affected.

#### Audio

**Microphone redirection** (`[audio_input]`, on by default). A client that offers its microphone
is heard on the desktop through a virtual source, "Lamco RDP Microphone". While the client
records, that source is the desktop's default microphone, so applications that use the default
hear the remote user; the user's own default comes back when the recording stops, and a
microphone chosen explicitly in the sound settings stays the default. `enabled` only offers the
channel, and the client still decides whether to send its microphone; one that doesn't offer it
isn't asked to record. `sample_rate` (48000), `channels` (1) and `frame_ms` (20) are in the
config file and behind "Show Expert Settings" on the GUI's Audio tab.

**The client's audio choices are honored.** A client that asks for its sound to stay on the remote
computer, or for no sound at all, gets no audio stream; before, its audio was captured, encoded
and thrown away. A client that doesn't offer its microphone isn't asked to record, and the log
says once per connection whether it offered one.

#### Clipboard and files

**Files pasted from the client are kept where applications can still find them**
(`clipboard.pasted_files`, `clipboard.pasted_file_hours`, also on the GUI's Clipboard tab). A
pasted file used to exist only while the client offered it, so an application that kept pointing
at it instead of copying it lost it when the client disconnected or copied something else.
Pasted files are now kept for `pasted_file_hours` (24 by default) whatever the client does.
`pasted_files = "session"`, the default, keeps them in the user's runtime directory, which is in
memory, readable only by the user and emptied at logout, so nothing pasted reaches the disk;
`"disk"` keeps them in the cache folder so they outlive a logout. Each paste has its own folder,
so a later file of the same name never replaces an earlier one. A file is kept only while the
folder has room; the oldest pastes go first, and a paste too big to keep can be read only while
the client offers it. On a native install the files appear under one mount point that is the
same for every run, so a path left on the desktop's clipboard still works after a restart.

#### Pointer

**The pointer cache uses the size the client offers** (mstsc 21, FreeRDP 128, at most 256) instead
of a fixed 8, so a desktop with many cursor shapes re-sends fewer of them.

#### GUI and diagnostics

**GUI controls for settings that could only be set in the config file.** The Audio tab now has
microphone redirection on/off, with its sample rate, channels and frame length behind "Show Expert
Settings". The EGFX tab has the hardware backend order (`hardware_encoding.backend_priority`,
reorder, remove or add backends) in place of the "Prefer NVENC" switch, which nothing read, and the
adaptive QP range (`encoding_adaptation.base_qp`, `min_qp`, `max_qp`). The Performance tab has
"Back Off When Unhealthy" (`performance.health_aware_backoff`) and the Display tab "Resize Changes
Output Mode" (`display.resize_drives_output_mode`).

**The GUI and the server say which release and build they are.** Every build records its release
number, commit, build date and how it's installed, also when built from the release tarball,
which used to report its commit as unknown. `lamco-rdp-server --version` prints it, the server
logs it at start, and the GUI's header shows its own build and the running server's and says
when they differ. The Flatpak and the Snap show "Community Edition, free to use under the
BUSL-1.1 Additional Use Grant".

**The server says what the machine can't do well, and adapts where it can.** Each reduced
capability found at start is logged on its own line and listed live on the GUI's Status tab. Two
are new. A compositor that renders in software is detected, and while it or the session's health
is degraded the frame rate is held at `performance.adaptive_fps.min_fps`
(`performance.health_aware_backoff`, on by default), since more encoding only starves a
compositor that's already short of CPU. And when the GPU that encodes isn't the one that drives
the desktop, which can crash GTK4 applications started in the session, the server says so and
sets `GSK_RENDERER=cairo` for the session (`capabilities.auto_mitigate_gpu_mismatch`, on by
default). A Flatpak or Snap can't set the session's environment and names the command to run on
the host instead.

**The metrics endpoint exists** (`monitoring.metrics_endpoint`, off by default). The `/metrics`
and `/health` endpoint that 1.4.5's documentation described was never started. The new switch
starts it at `monitoring.metrics_bind` (127.0.0.1:9100 by default); it's a separate switch
because existing config files already carry `metrics_bind`, and keying on that would have opened
a port on upgrade. It's in the GUI's Performance tab too.

**One log line per connection says what the client told us:** Its address, keyboard layout, type
and subtype, IME, desktop and device scale, performance flags and monitor count.

### Changed

#### Defaults and behavior

**New defaults: PAM sign-in, hardware encoding and microphone redirection are on.**
`security.auth_method` now defaults to `"pam"`, so a fresh install asks for the desktop user's
system password instead of serving the desktop to anyone who can reach port 3389. A native install
without a PAM service file refuses to start and names the file; the Flatpak and the Snap, which
can't use PAM, sign in with NLA instead (see Added). `auth_method = "none"` has to be set
explicitly. `hardware_encoding.enabled` now defaults to `true`; with `vaapi_device = "auto"` and
software fallback on, a host without a usable hardware encoder keeps encoding with OpenH264.
`audio_input.enabled` now defaults to `true`; this only offers the channel, and the client still
decides whether to send its microphone. A config file keeps whatever it sets, and a setting it
leaves out takes the new default.

**COSMIC is driven through its RemoteDesktop portal.** COSMIC has had the portal since epoch 1.7,
and the server now uses it there for capture, keyboard, pointer and clipboard, where 1.4.5 used
the compositor's own protocols with a `/dev/uinput` pointer. The portal asks for permission at
the first start, and again whenever it can't restore what it remembered: Pick the screen in the
dialog, then choose "Always allow". `server.prefer_no_dialog = true` keeps the old route, which
never asks (see Added).

**A connection that arrives while a session is live is handled at once instead of waiting.** With
`auth_method = "none"` the newcomer takes the desktop over, as on a Windows console: The current
client is told it was disconnected by another connection, so it doesn't reconnect into a loop,
and the newcomer is served. With NLA the newcomer takes over once it has signed in, so a client
that fails the sign-in leaves the session alone. With PAM the newcomer is refused at once, so it
fails fast instead of hanging until the session ends. A newcomer that never completes its
handshake (a port scan, a half-open socket) doesn't cost the current client its session, the
client just replaced can't retake the session by reconnecting within 5 seconds, and a newcomer
that arrives in a session's first 5 seconds waits for them to pass; mstsc opens two connections
1 ms apart and abandons one, so acting sooner could end the session the real one belongs to. A
client that reconnects in the instant a session is ending is now served instead of reset.

**A client sees as many of the host's outputs as it has monitors** (`display.monitors`, new).
The server sized the picture to the box around every output it captured, so a one-monitor client
on a two-output host got a canvas twice its size, saw the left half, and never saw a window that
opened on the second output. With `"client"`, the default, each connection is shown as many
outputs as the client announces monitors, the primary alone for a client that announces none.
`"primary"` shows the primary alone whatever the client has, and `"all"` is the old behavior. The
server doesn't act on a layout change that names more monitors later in a connection.

**Stopping the share at the computer stops the server.** KDE's Remote Control indicator has an End
item and GNOME's sharing indicator a stop button. The server took the closed session for a lost
one and rebuilt it within a fraction of a second, or dropped the client only for it to reconnect
at once, overriding the person who had just ended it. A session closed at the host now ends
remote access: The client sees "Remote desktop was stopped on HOST's screen" and the server stops
with status 77, which the packaged service doesn't restart. Start it again to share again. A
portal that crashes sends no such close and is still recovered from (see Fixed).

**The server's exit status says why it stopped, and the packaged units restart only where that
helps.** 69: This desktop can't be shared at all. 75: The desktop session was lost and couldn't
be reopened in place, so a fresh server should take over. 77: Permission was declined, or the
share was stopped at the computer. 78: No client could sign in with this configuration (NLA with
no password stored, PAM that can't authenticate here, or `"on-connect"` with no sign-in on a
routable address). The units restart after 75 and not after 69, 77 or 78, and the GUI shows the
reason for each. A stop on SIGTERM exits 0; it used to print a panic and exit 101.

**Adaptive bitrate is on by default.** `[egfx.encoding_adaptation] enabled` now defaults to `true`,
so QP and bitrate follow the client's queue depth, round-trip time and bandwidth estimate without
editing the config. A config file that sets `enabled = false`, which includes one saved by an
earlier GUI, keeps it off. The rate moves between `min_bitrate_kbps` (1000) and
`max_bitrate_kbps` (10000) from `base_bitrate_kbps` (5000), and each new client starts over
instead of inheriting the last one's ceiling.

**`cursor.auto_mode` is off by default.** Clients that draw the cursor themselves, mstsc and the
Android client among them, show it where the user points, and positions predicted from the
server's older view pull it back. A config saved by the GUI keeps its explicit `auto_mode = true`
until changed.

**GNOME records the monitor again where Mutter has the fix for the fullscreen freeze.** 1.4.5
recorded an area of the desktop on every GNOME to get around Mutter stopping a monitor recording
under a fullscreen window. With `capture.gnome_record_mode = "auto"`, the default, the server now
records the monitor on the versions that carry Mutter's fix (49.8, 50.5 and later, and 51) and an
area on the others. A distribution that backported the fix to another version needs
`gnome_record_mode = "monitor"` to get the same.

**A client that vanishes without closing (a dropped network, a suspended laptop) is noticed within
about 30 s**, through TCP keepalive and `TCP_USER_TIMEOUT`, which frees the session for the next
connection; before, that took the kernel's default of two hours or more. TCP connections also now
set `TCP_NODELAY`, which the accept path had never done, so small writes such as cursor updates are
no longer held back by Nagle's algorithm.

#### Performance

**Encoding a frame allocates almost nothing.** The buffers a frame passes through, from the copy
out of the capture stream to the color planes and the hardware encoder's input, are kept from one
frame to the next instead of being allocated for each. Per frame at 1280x800, H.264 went from
12.0 MB to 0.2 MB on OpenH264, from 12.6 MB to 0.6 MB on NVENC and from 12.5 MB to at most 0.6 MB
on Vulkan Video; VA-API at 1920x1080 went from 31.9 MB to under 4 MB, nearly all of it the Intel
driver's own image. Over two hours of a full-screen animation on OpenH264 the server settled at
122 MB instead of 163 MB.

**Clients that take no H.264 get RemoteFX Progressive.** A client that negotiates the graphics
pipeline without AVC (the Android RD Client, which sets AVC_DISABLED, xfreerdp with `/gfx:rfx`,
ironrdp-web) was sent H.264 anyway in 1.4.5 and showed a black screen, and a host with no H.264
encoder sent every frame uncompressed: About 4 MB at 1280x800 and 8 MB at 1920x1080. Such frames
now carry only the 64x64 tiles that changed since what the client holds, encoded with RemoteFX
Progressive, which Windows servers send too and IronRDP-based clients decode. A client limited to
EGFX 8.0, which predates Progressive, gets Planar (see Added). The startup banner, the GUI's EGFX
switch and the OpenH264 guide now say what is actually sent.

**A client that decodes no compressed codec gets only the part of the screen that changed.** An
EGFX client with neither H.264 nor RemoteFX Progressive (EGFX 8.0 clients, some embedded and web
clients) received every captured frame as raw pixels, 8 MB at 1920x1080, whether or not anything on
screen had moved. The server now compares each frame with the last one it sent, skips a frame that
is identical, and sends the rectangle around the change through the new IronRDP region sender
(#2125); a change that covers nine tenths of the frame, the first frame, and the frame after a
dropped send still go out whole. The comparison reports every changed pixel, because nothing
refreshes a raw-pixel client later.

**A still desktop no longer costs a copy and a comparison per frame.** COSMIC sends about 47 frames a
second whether or not anything changed, and the server copied each one, compared it, and dropped
96 percent of them (10 percent of a core on COSMIC against 3 on GNOME). After eight frames in a
row with nothing changed, the capture now takes one frame per `performance.idle_capture_interval_ms`
(default 100) and declines the rest before their pixels are copied. It goes back to full rate at the
first frame with damage, at any client input, and at a new connection, and a frame whose cursor moved
is always taken. A compositor that sends only on damage never produces the run of unchanged frames,
so it is never throttled. The direct wlroots and ext capture path copies the frame
in its own backend before the server sees it, so there the server saves only the work after the copy.

**A server with no client connected uses almost no CPU.** Timers that fired into empty queues
kept an idle server at about 1.2% of a core. They now wait until there is something to do, and on
a still desktop the display loop waits for the next frame instead of looking every 5 ms.

**The PipeWire stream states a maximum frame rate.** Both format offers now carry
`SPA_FORMAT_VIDEO_maxFramerate` as a range topped by the pipeline's own maximum (30 by default,
`performance.adaptive_fps.max_fps`), where the stream asked for 60 fps with no ceiling; the display
handler passes the same rate wherever it creates a stream. COSMIC ignores it and still streams every
refresh (47 fps on the test VM), which the frame governor then drops, so COSMIC's and wlroots's CPU use
is unchanged; GNOME and KDE send on damage and need no limit. The negotiation line in the log now
shows the rate the producer agreed to.

#### Logging

**Log messages say what they mean, and warnings are kept for faults.** The pipeline line read
"Processing frame 58" with a number that never changed (it was the PipeWire node id); it now reads
"Processing frames from stream 58". A TLS certificate that can't be written to the system path falls
through to a user path on every user-session start, so that's a debug line unless no path works. No
ScreenCast or RemoteDesktop portal on a wlroots desktop, the switch to pixel-diff damage when the
compositor's hints disagree with the picture, and a FUSE mount limited to the current user are info
lines that name the consequence. An encoded frame that meets the EGFX channel a disconnect has just
closed is a debug line. zbus's "Failed to populate properties cache" warning for portal objects that
are already gone is filtered out, as rustls's SNI warning already is.

**A clean start has no warnings, and a client leaving isn't an error.** A machine that runs on
software encoding (a VM, or no GPU) logged the reduced-capability notices at warning level on every
start, and so did "VA-API device: auto, but no encoder found". Only a loss the user can't work around
(Major) is a warning now; the rest are info. A client that closes its window resets the connection,
which was logged at error level as "active session lost"; it's info now.

**The display heartbeat now says why frames were dropped.** The dropped-frame count covered nine
different causes: EGFX not ready, a stalled client, frame-ack throttling, a DMA-BUF frame on a CPU
path, a malformed buffer, the latency governor, sender backpressure, the encoder's own rate control,
and encode or send errors. The heartbeat log now breaks the total down by cause, for example
`dropped 165 (governor=120 backpressure=40 encoder_skip=5)`. No decision changes; the stress-keyframe
detector still reads the total.

**A rejected H.264 frame is logged for what it was.** IronRDP now says why it refused a frame, and the
server used to report every refusal as a client that was behind on acknowledgements, at debug level.
A frame for a surface that no longer exists, or one that breaks a framing rule, now shows as a
warning, and only a full acknowledgement window still counts as backpressure.

#### Configuration

**`damage_tracking.method` now does what it says, and defaults to `"hybrid"`.** It was validated
but never read: The server always used compositor damage hints checked against a pixel diff. That
behavior is now `"hybrid"`, the new default, so nothing changes for existing setups that never set
it. `"pipewire"` trusts the compositor's hints without the cross-check, and `"diff"` ignores them and
pixel-diffs every frame. `"diff"` was the old default and the GUI wrote it into every config it
saved, so on load a file from before this change (`config_version` 1 or absent) with `method =
"diff"` is carried over as `"hybrid"`, the behavior it always had, and `config_version` becomes 2.

**A config section that sets only some of its keys loads again, with defaults for the rest.** Every
section but `[logging]` needed all its keys, so a hand-written `[egfx]` with only `h264_bitrate`
failed to load. Missing keys, like missing sections, now take their defaults, as the loader was
designed to do.

**The config loader names what it ignores.** A misspelled or removed setting was dropped without a
word; any key in the file that the server doesn't have is now named in a warning at start.
`--generate-config` prints the commented example file, as its help promised, instead of a bare
dump. `hardware_encoding.enable_dmabuf_zerocopy`, which nothing read, is gone from the file and
the GUI.

**`security_mode = "auto"` now does what its documentation says.** It resolves to hybrid (NLA) only
when `credssp_credentials` are configured and the auth method is not PAM, and to TLS otherwise.
Previously it chose hybrid for any auth method other than `"none"`, which for PAM is a combination
config validation rejects, so `auth_method = "pam"` needed an explicit `security_mode = "tls"`. PAM is
now accepted with `"tls"` or `"auto"`.

**The two cursor settings are labeled by what they do: "Capture cursor as" (Video tab,
`video.cursor_mode`) and "Send cursor to client as" (Input tab, `cursor.mode`).** The GUI and the
server log warn about pairs that leave the client without a usable pointer, such as capturing
embedded and sending metadata.

#### License

**This version converts to the Apache License 2.0 on 2029-12-01.** Each release carries its own
Change Date, about three years after it's published (LICENSE, "Standing policy"); 1.4.5's stays
2029-06-01. The terms are otherwise those of 1.4.5.

### Fixed

#### Starting up, permissions and sessions

**Remote access survives a screen lock on GNOME.** GNOME closes every remote desktop and screen
cast session when the screen locks and allows none until it's unlocked. The server took that for
someone stopping the share and stopped too, so a lock ended remote access until the server was
started again. It now keeps listening and shows clients that the desktop is locked. A client that
signs in with PAM or the NLA password unlocks the desktop through logind and gets it back
(`server.unlock_on_sign_in`, on by default, never with no sign-in configured). A client that was
already connected when the desktop locked is asked to reconnect and sign in, so a lock made at
the computer isn't undone behind anyone's back, and an unlock at the computer resumes a connected
client in place. After "Switch user", GNOME paints nothing for a session that isn't on screen: A
sign-in switches the seat back from the login screen to the desktop's session, and while another
person's session is on screen the client is told "The desktop on HOST isn't on screen". The
Flatpak reaches logind for this. The Snap needs two interfaces that snapd doesn't connect by
itself: `sudo snap connect lamco-rdp-server:login-session-observe` and
`sudo snap connect lamco-rdp-server:login-session-control`; without them it tells clients to
unlock the desktop at the computer. KDE, COSMIC and Sway keep sharing through a lock, so a client
there sees the lock screen and types the password.

**A server started while GNOME is locked waits for the unlock instead of going view-only.**
GNOME refuses a new session while the screen is locked or another session is on screen. A server
started then, by its socket at a client's connection or by its service after a restart, fell
back to a view-only share whose dialog waited behind the lock, and after the unlock it gave a
share with no keyboard or mouse, even when a client's sign-in had unlocked the desktop. It now
shows clients that the desktop is locked, waits until it's unlocked, at the computer or by a
client's sign-in, and opens the desktop through its usual route. A start that takes more than 10
seconds no longer tells clients it's waiting for permission while the desktop is locked or not on
screen; they're told which it is.

**A client stays connected when the desktop's screen-sharing portal crashes or closes its
session.** When the portal behind the capture died (xdg-desktop-portal-cosmic did, before
pop-os/cosmic-protocols#92), the server ended the client's connection and exited so a fresh
server could start. Where the session can be opened again with the permission already granted,
the server now does that in place, on every portal route and on the wlroots capture route: The
client sees "Reconnecting to the desktop", then the picture comes back and keyboard and mouse
reconnect, with the connection kept. A sandboxed server can't see a portal backend disappear, so
there a capture that streamed and then stays paused for 5 seconds counts as lost too. When the
compositor itself has gone, the session can't be reopened within 30 seconds, or it has been lost
three times in ten minutes, the server closes the connection the way a network drop would and
exits with status 75. Its supervisor (the user service, or the GUI for a server it started)
starts a fresh one from the stored permission, and FreeRDP, Remmina and Windows clients reconnect
to it on their own.

**The kernel no longer kills the server when it runs as a user service.** The screen-capture
stream handled each frame on PipeWire's real-time thread, where only real-time-safe work is allowed;
the server maps buffers, copies whole frames and logs there. A process the user's service manager
starts is granted real-time scheduling for that thread, and with it a 200 ms limit the kernel enforces
with SIGKILL. On Fedora 44 with Plasma 6.8 and an Intel GPU the first copy out of a new buffer ran
past it, and three of eight starts as a service died within a second; a server started from a shell
or over ssh never got the real-time grant, so it never showed. Frames are now handled on the normal
thread (lamco-pipewire 0.10.3, which the server now requires). The same VM then started twenty times
out of twenty.

**Cinnamon is recognized, and a desktop with nothing to capture is told so plainly.** On Linux
Mint's Cinnamon Wayland session the server took the desktop for GNOME, tried GNOME's interface, and
stopped with "Mutter Direct API only available on GNOME". Cinnamon is now its own desktop. Its
Wayland session has no ScreenCast or RemoteDesktop portal and no capture or input protocol, so the
server stops at once with one sentence that names the desktop and says it can't be shared. Weston
gets the same sentence. The server exits with status 69 there, which the service doesn't retry.

**The screen-sharing permission is remembered.** Under the Snap or the Flatpak the permission
dialog came back at every server start, on every desktop: The server asked the portal to remember
the choice in a way the portal refuses for a remote desktop session, retried without asking, and
never got a restore token. The dialog now offers "Remember This Selection", and the next start
restores the session with no dialog. The view-only and wlroots screen-sharing routes asked the
portal not to remember at all and showed their dialog or chooser at every start; they now keep
the permission too. A remembered permission the portal no longer takes costs one more dialog,
never the start.

**A declined permission is final.** When the Remote Desktop dialog was answered with Cancel, the
server fell back to plain screen sharing and put a second dialog up for a view-only session;
canceling that ended the start with an error, and the packaged service brought the server and
its dialog back up to three times a minute. On Hyprland, closing the share picker brought it
straight back, again and again. A Cancel, or a picker that's closed, now stops the server with
status 77, which the service doesn't restart, and the GUI says the permission was declined.

**A permission dialog confirmed with no screen selected no longer strands the server.** GNOME's
portal, up to GNOME 50, never answers a Remote Desktop dialog confirmed with no screen selected,
and the server waited on it without limit. It now waits five minutes, then closes the request and
asks again. COSMIC's "Allow remote control?" dialog lets Allow through with no screen picked and
returns a session with nothing to show: The server saved that session's restore token, and the
portal then restored the empty selection silently at every later start, across reboots, so the
server ran view-only for good. The server now asks again once, tells a waiting client to pick the
screen, saves a token only once the session has a screen, and deletes a stored one that restores
none. `--clear-tokens` also removes the token of the keyboard-and-pointer route, and
`--persistence-status` lists what is stored.

**A locked keyring no longer holds up the start, or costs the remembered permission.** On a
desktop that logs in automatically, such as COSMIC or GNOME with autologin, the login keyring
stays locked. Reading the remembered permission from it raised the keyring's unlock dialog on the
desktop, which nobody was there to answer, and the server sat at start-up for as long as the
session lasted. A permission granted then went into a part of the keyring that lives in memory
only, so after a reboot the desktop asked again. The server no longer asks a locked keyring to
unlock: It keeps the permission in its encrypted file, which survives a reboot, and
`--persistence-status` says which permissions are held where. The Flatpak, which never used the
desktop's keyring at all, now encrypts that file with a key from the Secret portal where the
desktop provides one, and re-encrypts a token stored by an earlier version the first time it's
read. `security.secret_portal` sets how: `"auto"`, the default, waits 5 seconds at start and
otherwise goes on with the machine's key, taking the keyring's key over when the keyring is
unlocked later; `"always"` waits for the keyring; `"never"` doesn't ask. Without the keyring's
key, the file's key comes from `/etc/machine-id`, which any local user can read, so the file is
protected by its permissions and the encryption only covers a copy taken off the machine.

**A second server is refused before it does anything.** A second start wrote its PID over the
first server's file, raised the permission dialog, failed to bind the port, and then removed the
PID file, so the GUI lost track of the running server. The server now refuses to start when its
PID file names another live lamco-rdp-server or when its listen address can't be bound, before it
touches D-Bus or the desktop.

**A screen-sharing permission without the keyboard and pointer is recognized.** When remote
interaction was turned off in the desktop's permission dialog, or a permission saved that way was
restored, the portal refused every key and pointer event, each refusal was logged as a warning, and
the server's health read degraded. The server now says once that the session can be watched but not
controlled and how to change it (`--clear-tokens`, then leave remote interaction on), drops the
client's input quietly, and reports input as not available. Needs lamco-portal 0.5.4.

**Dialogs name the server when it isn't started from the packaged unit.** The portal takes an
unsandboxed process's application ID from an `app-` systemd unit and an installed desktop file. A
server started from a terminal, a script or an ssh session had neither, so COSMIC's dialogs read
"Unknown Application" and its grants shared one bucket with every other such process. The server
now registers `io.lamco.rdp-server` through the portal's host registry before its first portal call,
and the packaged unit keeps working as before. Portals older than 1.19 have no registry (Pop!_OS
24.04's is one); there the packaged unit is what names the server, and the registration is skipped.

**GNOME's direct route records the primary monitor, by Mutter's name for it.** The kernel calls an
HDMI connector `HDMI-A-1` and Mutter calls it `HDMI-1`, and a name Mutter doesn't know made the
session fall back to view-only (GitHub issue #76). The monitor, and which one is primary, now
come from Mutter's own display configuration, and the kernel's names are translated where they're
used as the fallback.

#### Connections

**The UDP side channel survives the start of a session, and the log says when the picture moves
to it.** Every connection began with a resize to the size the client had just been given, which
IronRDP carries out by deactivating and reactivating the session. A UDP side channel still being
set up at that moment, as it is for the first second or so, was dropped as soon as it came up, so
the session stayed on TCP although the client had been told UDP was ready. The server no longer
resizes to the size the client already has, and the IronRDP the server is built on now keeps a side
channel still being set up across a real resize too (Devolutions/IronRDP#2553). IronRDP logs the side channel's steps only at debug
level, so the server now reads them and says at INFO when it asks the client to move the picture
to UDP and when the picture goes over it (with the RDP-UDP version and packet size), and warns
when the side channel is dropped while the session goes on. One closed with the connection is said
at INFO. Likewise the screen capture's stream closing when the server stops is no longer reported as
"PipeWire stream disconnected - screen capture unavailable".

**A client that answers the graphics pipeline quickly gets it.** The server reset the pipeline's
state twice for each connection: once when it built the connection's channels, and again when it
set up the display. A client whose graphics capabilities arrived between the two, as mstsc's did
0.2 seconds after the channel opened in one test on Hyprland, had its readiness wiped. The server
then waited out the 5-second limit and sent the whole session as plain bitmaps over TCP, with no
H.264 and nothing on the UDP side channel. The second reset now runs only for a client that
didn't offer the pipeline.

**FreeRDP 3.32.2 and later show a picture.** That FreeRDP refuses a ResetGraphics message that
lists no monitor and closes the graphics channel, after which the session shows nothing; 3.32.1
and earlier accepted it. The server now names the monitor in the first ResetGraphics of a
connection, as it did on a restart.

**Clients without the graphics pipeline keep a full, live picture.** A client that takes classic
bitmap updates:
- was disconnected within seconds of a full-screen animation starting, because an update whose
  width wasn't a multiple of 4 was refused. Updates now go as 64x64 tiles with odd edges padded,
  and compressed where the client shares a codec (fixed in IronRDP).
- got no picture at all on Hyprland, whose capture delivers a pixel format the bitmap path
  refused to convert.
- connecting to an idle KDE desktop was sent only the strip that changed last. Its first frame is
  now the whole desktop.
- waited 5 seconds for a new picture after every resize.

**mstsc no longer reports a fast link as a few hundred Kbps and warns that the network might be
slow.** The bandwidth the server reports to the client, and feeds to adaptive bitrate, was timed
over a fixed window of ordinary traffic, so a quiet desktop measured how little was sent instead
of what the link could carry: 360 Kbps on a 2 ms LAN. The measurement now brackets a single large
graphics frame (10 KiB or more, at most once a second), which times a burst the link actually
carried. The fix is in IronRDP.

**The default listen address `[::]` takes IPv4 clients on every host.** The server left dual-stack
to the host's `net.ipv6.bindv6only` setting; with it set to 1, `[::]:3389` accepted IPv6 only. The
listener now clears `IPV6_V6ONLY` itself.

#### Display and resize

**Maximizing or restoring the client window no longer freezes the picture.** Every client resize
that changed the capture ended in a deactivation and reactivation. FreeRDP renegotiates its graphics
channel afterwards, but mstsc keeps the channel it has, as it may, and the server, having discarded
its graphics state, waited for a renegotiation that never came, then fell back to bitmaps and froze.
MS-RDPEDISP 1.3 has a server whose graphics pipeline is in use answer a layout change by restarting
the pipeline, not by reactivating, and the server now does that: ResetGraphics with the new size, the
old surface deleted, a new one created under a new id. Checked on a KDE desktop with a fixed-size capture,
with 8 resizes: No reactivation, picture live after each. The per-connection reset also no longer
depends on catching a reactivation in the act (a counter now marks each connection), and the task
feeding bitmap updates no longer exits when a session ends, which had left every later session
without them.

**A client's resize works on Hyprland 0.56 and 0.57, and on niri.** On Hyprland 0.56, the
compositor announced the new buffer size while a capture frame was still pending, the capture
code asked for a second frame beside it, and Hyprland closed the whole Wayland connection: The
picture stayed at the old size until the server was restarted (seen on Omarchy 4.5.0). On 0.57 a
mode change wasn't applied until something drew, which could take 51 seconds on a still desktop,
and the client gave up after 3; the server now asks for a frame right after changing the mode.
niri held the first frame after a resize until something else on the screen moved, 5.5 seconds on
a still desktop, and a client's resize now changes niri's output mode too.

**A desktop a client resized gets its own size back.** On Sway, Hyprland and the other wlroots
desktops, 1.4.5 left the desktop at the size the last client asked for. The server now puts the
output back five seconds after the last client leaves and before it exits, so a stop or restart
inside those five seconds doesn't leave the client's size behind. It finds an output whose
current mode the desktop doesn't list, such as a resolution a Hyprland user configured, and
returns it to the size it had when the server started. A resize uses a mode the desktop lists
when there is one, and gives a custom mode an explicit refresh rate.

**On COSMIC the screen capture is rebuilt around an output change, so the client gets the whole
desktop at its new size.** COSMIC keeps a screen capture at the size it started with, so after the
output changed the client saw only a corner of the bigger desktop. Now, when a client resizes, the
server stops the capture, changes the output, and starts a new capture with the permission already
granted, so no dialog appears. The new capture comes at the new size, and keyboard and mouse
reconnect to it. The same happens when the output is put back after the client leaves, and when
someone changes the resolution on the machine itself. Stopping the capture first also keeps older
COSMIC portals from losing their screen sharing during the change. On any other desktop where a
capture is seen not to follow an output change, the server rebuilds it the same way, if the
session can open a new capture without asking.

**A client that has resized can resize back.** The server compared each resize request with the
size the desktop session started at, not the size in force. After one resize, a request for that
first size was skipped as already current: The client waited, gave up after 3 seconds and
reconnected, and was still shown the size it was leaving. A request for the size already in force
ran a whole resize. The size a resize ends on is now recorded.

**On COSMIC, a resize no longer takes six seconds when the keyring is unlocked.** Each resize
rebuilds the capture, and the server saved the new session's permission token to GNOME Keyring
before asking the desktop's portal to open the stream. That write closed a D-Bus connection just as
the portal began the call, which sets off a fault in xdg-desktop-portal 1.21 (it stops answering
for 6 seconds; flatpak/xdg-desktop-portal#2091, fixed in 1.22.1). The client gave up after 3
seconds and reconnected. On Pop!_OS 26.04 that happened in 19 to 23 of 30 resizes. The stream is
now opened first and the token saved after, and it happened in 2 of 30: COSMIC restarts its panel
applets when the output changes, and their leaving the bus can set off the same fault until the
desktop has the fixed portal. The release notes give a PipeWire setting that removes it
meanwhile.

**A client is offered resizing only where a resize can be carried out.** Where nothing can change
the desktop's size (GNOME mirroring a real monitor, or a sandboxed server on GNOME's portal), the
server no longer offers the Display Control channel: A client asked for a size, never got it, and
timed out or stayed at its old size. Where it is offered, it reports the host's real monitor
count.

**A resize the compositor didn't carry out still restarted the graphics pipeline, and mstsc reset
its graphics channel once in response.** On a desktop whose output can't change mode (a fixed
virtual display), every client resize came back at the old size, but the server
deleted and recreated the surface and sent ResetGraphics anyway. The first time, mstsc answered by
re-advertising its capabilities, which forces a full re-initialization and drops a frame. A surface
that already matches is now kept and only a keyframe is sent. The requested size is also logged.

**The size a client ends a resize on is the one applied.** Resize requests waited in a queue of
four, and one that arrived while it was full was dropped. A client that kept resizing while a resize
was still being applied could end at a size the server never set, until its next request. The server
now keeps only the newest request that hasn't been applied.

**The desktop size follows an output mode changed on the host.** Changing the resolution locally
(for example with `swaymsg output … mode`) left the server reporting the old size, so the next client
was told the wrong desktop size and the frames no longer matched it. A change in frame size on a
single-monitor stream is now handled like a finished client resize: A connected client is
reactivated at the new size, and an idle server reports it to the next client.

**Multi-monitor sessions after a client resize got the monitors' startup geometry.** When a client
resized a monitor, the wlroots output changed mode, and the compositor may move the outputs beside
it. The next client was still given surfaces and a layout at the sizes and positions captured when
the server started, while that output sent frames at its new size: Its first frame overran the
surface and H.264 decoding failed. Each monitor's position and size now come from the output's
current state. The resize also found its output by its position in an unordered map, so on a
multi-output desktop it could change the wrong one; outputs are now matched to streams by name.

**Each monitor is captured as itself on niri and the other wlroots compositors (GitHub issue
#70).** With more than one output, every capture stream was set up from the first output: Each
carried that output's name and size and no position, and on a layout with outputs placed away
from the desktop's origin the client saw a blank region with no monitor behind it. Each output is
now bound on its own.

**Capture targets a portal's stream by its PipeWire serial where the portal gives one.** From
ScreenCast version 6 a portal names each stream's node by a serial that's never reused as well as
by its id, which PipeWire can hand to a new node once the old one is gone, as it can when a session
is re-established for the next client. The serial now reaches every capture stream, the rebuilt and
rebound ones included (lamco-pipewire 0.10).

**The client is told when the desktop's stream can't be read.** When the capture stream and the
server share no picture format (niri in a Flatpak on a virtual GPU, which offers only GPU buffers
the CPU can't read), the client got a black picture. A warning now names the formats offered,
and the client sees a notice saying why there's no picture.

**Session health reports what is actually wrong.** The health state shown in the GUI and on D-Bus
raised false alarms:
- An idle desktop that sends frames only when something changes was called a dead capture after
  ten seconds, and so was a reconnect, 30 ms into the session.
- Every normal disconnect flashed "degraded", and a departed client's trouble (a closed graphics
  channel, a stalled acknowledgement) stayed in the state until a later client connected.
- Every resize, and some connects, logged "Video stream paused" as a warning: A new capture
  stream passes through that state for a few tens of milliseconds. A pause is now reported only
  if it lasts a second.
- A stall was reported about 9 seconds after a client had left, with nobody connected.
- A display that delivers no frames is degraded, with one warning, not failed, with an error; and
  on a wlroots desktop whose output is powered off, the capture counts as paused.
- "EGFX not ready after N s" counted from the wrong moment; one long session reported 603.9 s.

**A screen capture that runs and delivers nothing is opened again with memory buffers.** On
COSMIC with an Intel GPU the desktop agreed to hand over the picture in GPU buffers (DMA-BUF) and
then filled none: The client connected, keyboard and mouse worked, and the screen stayed black
(GitHub issue #86). When a client has waited 10 seconds for a first frame from such a capture,
the server now opens the capture again asking for memory buffers, and keeps to them for as long
as it runs once a frame has arrived that way. If memory buffers bring nothing either, as with a
display that's switched off, that's reported as before and later captures ask for GPU buffers
again. `performance.zero_copy = false` asks for memory buffers from the start. Tested on COSMIC
with a build that discards every frame from a GPU-buffer capture; no machine here has the
desktop and GPU the report came from.

#### Video and encoding

**VA-API hardware encoding produces a picture clients can decode.** 1.4.5 introduced it, off by
default, and on the drivers we've since tested it didn't work:
- On Intel every keyframe went out without its parameter sets, which any decoder rejects: A black
  screen. The server now writes them itself.
- On AMD (Mesa) the stream had no slice headers, which decoders refuse; the header is now packed
  where the driver expects the application to.
- Keyframes repeated their identifier, picture order never restarted at a keyframe, and the stream
  didn't declare that frames are never reordered, so OpenH264 held frames back and mstsc showed
  the two halves of an AVC444 picture from different frames.
- No rate-control mode was named, so the configured bitrate was ignored (a 150 kbps target gave
  269 to 529 kbps). The driver is now asked for capped variable bitrate.
- A keyframe was forced every 15 or 30 frames by the preset and at every bitrate or QP step: On
  an Intel Arc B60 with AVC444, 12.4% of frames were keyframes and they took 42% of the video
  bytes. Keyframes are now made only when asked for, and rate changes go out with the next
  picture.
- Frame numbers and picture order counts were 8 bits and wrapped after 256 pictures; both are 16
  bits now.

**Software H.264 no longer repeats half the pixels of every group of eight.** On x86_64 CPUs with
AVX2, which is nearly all of them, the color conversion wrote the first four pixels of each eight
twice and dropped the other four, so every software-encoded frame was subtly doubled
horizontally and text looked soft.

**Black is black and white is white with H.264.** MS-RDPEGFX has AVC420 and AVC444 carry
full-range BT.709. The software AVC420 path converted with a limited-range matrix, AVC420 streams
carried no color description at all, and AVC444 could declare one range over pixels in the other,
so clients showed lifted blacks and dimmed whites, or crushed them. Every encoder now converts
and declares full-range BT.709.

**H.264 frames repaint everything they decode, at the desktop's exact size.** The region a frame
told the client to apply came from the compositor's damage hints, which can under-report, so
pixels outside it stayed stale on the client. Each frame now covers the whole picture. The
surface is also the desktop's own size, with H.264's padding to a multiple of 16 cropped by the
frame's region; at 1920x1080 FreeRDP had drawn the picture squeezed by 8 rows.

**A client that falls behind no longer gets smeared, doubled text.** The AVC444 encoder ran
before the server checked whether the client could take a frame. A frame the client never
received still became the encoder's reference, so every later frame built on a picture the
client didn't have, until the next keyframe seconds later. The check now comes first.

**On GNOME, the second and later connections get a live picture.** A reconnect on GNOME's direct
route makes a new capture stream, and its frames were dropped as belonging to no monitor: Every
connection after the first froze on the last picture of the one before, while keyboard and
clipboard kept working. Each reconnect also logged "PipeWire stream disconnected" as a warning.

**COSMIC shows video, in the right colors.** Two defects in the PipeWire stream. It was connected
with the DRIVER flag, which only helps when this process triggers graph cycles; COSMIC's screencast
node is a passive producer and never ran, so every client saw a black screen. And frames were
labeled with the format the server asked for (BGRx), not the one the stream negotiated: COSMIC
offers only RGBA, so red and blue were swapped. Frames now carry the negotiated format, and RGBx and
RGBA frames are put in BGR order before the pipeline. Measured against a screendump of the VM, the
mean color difference went from 8.7 to 1.6.

**Small changes on a still screen are no longer lost.** When a frame was held back to be sent
with the next one, the comparison had already moved past it, so a single typed character, or the
last frame before the desktop went still, never reached the client until something else on screen
changed. On the login screen the password dots stopped after the first. The change in a held
frame is now carried until a frame goes out, and the newest held frame is sent once the desktop
goes still.

**Colors no longer stay wrong after a small colored change with AVC444.** The color-detail picture
is sent at most every 10 frames, and a change that arrived inside that window was dropped; on a
still screen no later frame came to deliver it, so text could stay tinted. A frame sent without
its color detail now gets it sent after, on its own.

**The periodic keyframe refresh (every 5 s by default) now also runs on a still screen.** It rode on
new frames from the compositor, so once the screen stopped changing it stopped too, and anything the
client had wrong (such as leftovers of a dragged window) stayed until something else moved; on a quiet
test desktop it ran once a minute, when the panel clock changed. The server now re-sends its latest frame
as a full refresh whenever one is due.

**`egfx.avc444_aux_change_threshold` takes effect, and aux changes anywhere in the frame are
seen.** The setting was stored and shown in the GUI but nothing read it: The aux (color-detail)
picture was re-sent on any change to a hash that sampled only the first 131,072 bytes of the aux
plane, the top 68 rows at 1920x1080. A change below that waited for the forced refresh. The encoder
now compares 16x16 block signatures over the whole aux plane and re-sends early once the changed
fraction exceeds the threshold (default 5%); smaller changes follow at `avc444_max_aux_interval`.

**Adaptive bitrate no longer works against a healthy connection.** It was off by default in 1.4.5
and had these faults when turned on:
- A single round-trip spike counted as congestion and cut the bitrate by 30%, recovering 5% per
  healthy tick; on a busy host that drove a session from 5 Mbps to about 1.2 Mbps with 5.5 Mbps
  available. The round trip must now stay high for `congestion_persistence` evaluations in a row
  (default 3) and above `congestion_rtt_floor_ms` (default 20), and
  `congestion_signal = "client-bandwidth"` turns round-trip cuts off.
- The client's bandwidth estimate measures what the server sent, so as a ceiling it fed back on
  itself and held a session near 2.4 Mbps for its first minute. It now caps the rate only while
  the link is congested, after `bandwidth_min_samples` windows (default 4), and is smoothed over
  `bandwidth_window_samples` (default 8).
- The rate rose about 1% every half second: One ramp from 5 to 10 Mbps took 72 changes, each
  reconfiguring the encoder. A change is now at least 2% (100 kbps minimum), and the same ramp
  takes 30.
- Every change restarted OpenH264's stream with a keyframe. The rate now goes in through
  OpenH264's bitrate options, which rate control follows without a restart.
- The QP computed from the client's backlog was written only into a field decoders ignore. While
  the client is backlogged the encoder's minimum QP is now raised in steps of 4 above `base_qp`
  (OpenH264 and VA-API) and restored once it catches up. `min_qp <= base_qp <= max_qp <= 51` is
  checked at start.
- The client's queue depth and decode times were read in the wrong units (frames and
  microseconds, where MS-RDPEGFX defines bytes and milliseconds), so a 30 ms "client is
  struggling" threshold meant 30 seconds. A queue depth of 0, which FreeRDP always sends, now
  counts as not reported instead of caught up.

**The display loop spun while the client was behind.** The five-second refresh of a still screen is
not paced by the frame rate, and it stays due until it is sent. When it came due while the encoder
was held back (the flow controller waiting for acknowledgements, or IronRDP's limit on frames in
flight), it was dropped and offered again immediately, thousands of times a second: 16,553 times in
three bursts during one mstsc session, which is also why that session reported 16,650 frames
dropped. The refresh now waits until a frame can actually be sent.

**One lost acknowledgment no longer freezes the picture for five seconds.** The server records each
frame it sends so that it can hold the encoder back while the client is behind. It made that
record once the send returned, and a client on a fast network can acknowledge the frame before
then: The acknowledgment found nothing to match and was dropped, and the frame then counted as
unacknowledged for good. Once the flow controller held the encoder back, it waited for that frame
until its 5-second timeout and then sent a keyframe, so the picture stood still meanwhile. Seen
once in a 7-minute session with mstsc on COSMIC, where the client had in fact acknowledged every
frame within 40 ms. An acknowledgment that arrives first is now kept until its frame is recorded.

**Capture uses memory buffers where DMA-BUF can't work, and `performance.zero_copy = false` forces
them.** A machine with no GPU render node (Hyper-V's display driver and other display-only ones)
now gets memory buffers (MemFd), as plain virtio-gpu already did: On Hyper-V with KDE, DMA-BUF
capture delivered no frames at all and the screen stayed black (GitHub issue #75). The
`zero_copy` setting, which did nothing before, now turns DMA-BUF off for any other GPU or driver
that misbehaves, and the log says which reason chose memory buffers.

**`egfx.enabled = false` turns the graphics pipeline off.** The switch changed only the startup
banner; every client that asked for the pipeline still got it, with H.264. With it off, clients
now get bitmap updates.

#### Pointer, keyboard and mouse

**The mouse wheel scrolls the right way, one notch at a time.** RDP counts wheel-forward as
positive and the Linux input paths count scroll-down as positive, so vertical scrolling was
inverted on every desktop. FreeRDP clients that send the wheel over their extended input channel
also had one notch turned into 65,536.

**Keyboard and mouse stay alive on KDE and GNOME.** On the input path these desktops use (EIS):
- After KWin dropped the input connection, keyboard and mouse stayed dead until the server was
  restarted. The server now opens it again after three failed events in a row.
- Messages the compositor sent after setup (a device paused, replaced or removed) were never
  read, so input could go on to a device that was gone.
- A client's first keys, typically the lock-key state sent right after connecting, could arrive
  before the compositor was ready and were dropped. Input now waits up to 500 ms for it.
- Pointer positions at the far right and bottom edges of the screen were refused on KDE.
- On GNOME the desktop's pointer disappeared at every connect, because the server bound a touch
  device it didn't use.

**A client shown several outputs can point at all of them.** With `display.monitors` set to `all`, or
a client announcing more than one monitor, the pointer reached only the first output. Client
coordinates were scaled by the primary output's size but placed on the whole desktop, so a click at
a quarter of the way across arrived halfway, the cursor came back at half its position, and nothing
named the output a position fell on. The pointer mapping (the bundled `lamco-rdp-input`) now works on
the whole presented desktop, and each position is sent to the output it falls in, with the position
within that output, to every input path (portal, Mutter, libei, wlr-direct, portal-generic) and for
touch. Relative movement crosses from one output to the next and stops at the far edge of the last. A
position in a gap of an L-shaped layout stays on the nearest output.

**The pointer lands on the output the client sees, on a host with two outputs (Sway and the other
wlroots compositors).** Absolute pointer positions were spread over the whole layout, so a click at
70% of the first output's width arrived on the second output. The server now maps each position to
the output its stream shows, rebuilds the mapping when a client resize changes an output's size,
and gives a client shown one of several outputs pointer coordinates within that output wherever it
sits on the host.

**The pointer lands in the right place on a scaled GNOME monitor.** With Mutter Direct at 200%, a
click on pixel (200,100) arrived at (400,200) and the far half of the screen was out of reach. A
single monitor at any scale is now right, for pointer and touch. Several scaled monitors are
unchanged and untested.

**A client resize on a headless GNOME session no longer loses the pointer.** Mutter replaces its
pointer device when the monitor changes, and the server had stopped listening, so it went on
sending motion to the old one.

**The pointer changes shape on KDE.** Pointer shapes were cached by the compositor's cursor id, and
KWin reports every shape (arrow, text beam, hand, resize) under the same id, so after the first
shape every change was answered with that first shape from the cache: One Android session sent one
shape and 2,772 references to it. Shapes are now cached by what they look like. A pointer update is
sent only when the shape the client shows changes, rather than on every frame, and a client that
connects, or whose pointer was hidden, is sent the current shape at once instead of waiting for the
next change.

**KDE cursor movement no longer counts as a corrupted frame.** KWin sends cursor-only
PipeWire buffers with the full chunk size and only the corrupted flag set, so they were
dropped as bad frames and the cursor update was lost. lamco-pipewire now recognizes them,
and the display loop forwards the cursor update without touching video. Damage metadata is
also negotiated for up to 32 rectangles per frame, which Mutter supports, instead of 16.

**A high-latency client's cursor no longer jumps to the corner.** With `cursor.auto_mode` on, a
round trip over `cursor.predictive_latency_threshold_ms` (100 ms, often crossed on phone WiFi)
switched the cursor to predictive mode with a predictor that had no position yet, and its (0, 0)
went to the client. The Android RD Client moved its cursor there, and when zoomed in, panned the
view with it. The predictor now starts from the current cursor position, and nothing is predicted
before the compositor has reported one.

**`cursor.mode` and `video.cursor_mode` take effect on every capture route.** Neither setting
reached the capture: `"painted"` behaved exactly like metadata, and `"hidden"` still had the
compositor paint the pointer into the frames on wlroots and COSMIC desktops served directly
(GitHub issue #83). Each route now asks the compositor for the mode the settings call for and
falls back to what it offers. With `"painted"` or `"hidden"` the client is told to show no pointer
of its own.

**Pointer fixes.**
- A pointer shape sent to one client was remembered for the next, which could be told to show a
  shape it had never been sent; xfreerdp3 dropped the connection about 100 ms after connecting.
- The server sent the client's own pointer movement back to it, up to 78 times a second on KDE,
  and mstsc users saw the pointer dragged back.
- On GNOME a change of pointer shape with nothing else moving on screen didn't reach the client
  until the screen changed.
- A client kept showing the last pointer after the pointer left the shared screen.
- After a client resize, pointer positions were still scaled to the old size.

#### Clipboard and files

**Connecting no longer breaks the clipboard on both sides.** At connect the client sends a list of
what its clipboard holds, and the server was sending the desktop's clipboard at the same moment.
Each side then believed the other owned the clipboard: The desktop's request for the client's text
went unanswered, and every paste on the client failed for the whole session (mstsc asked 136 times
in one 3-minute session and got an error each time). The connecting client now wins, as it does
against a Windows server: The desktop's clipboard is offered only when the client's is empty or the
client sends no list within a second.

**Pasting the client's files works in the Flatpak and the Snap.** It hadn't since 1.4.4: The
files were downloaded, the paste waiting for them was never answered, and they were saved where
the desktop couldn't see them (the sandbox's private copy of `~/Downloads`). The Flatpak now
hands each file to the desktop through the Documents portal, and the Snap keeps them in its own
folder, which file managers on the host can read. Both follow the pasted-file settings above.

**Clipboard data from the client crosses the network only when something pastes it.** Every
client copy was fetched in full as soon as it was announced, so a burst of Windows screenshots
moved 16 MB per screenshot over the session while nothing on the Linux side pasted. Both
data-control clipboard paths (the standalone provider used on KDE and wlroots, and the
portal-generic one) now serve each paste from the client on demand, as MS-RDPECLIP intends; only UTF-8 text is still fetched straight away, because Klipper reads every
new text selection at once. When the client disconnects, the selection it owned is released.

**A copy made right after a copy on the other side gets through.** To avoid sending a copy
straight back to where it came from, the server ignored any desktop copy made within 2 seconds of
a client copy (1 second on KDE's Klipper route), so a real copy made in that time never reached
the client. On GNOME, on KDE and on the wlroots desktops the server now recognizes its own copies
by what they are, not by when they arrive, and a copy held back by the rate limit is sent once
the limit allows.

**The clipboard keeps working after a reconnect on GNOME 51.** From the second client connection
on, a copy made on the desktop didn't reach the client and a file list from the client couldn't be
pasted on the desktop. Mutter 51 sends a session's clipboard signals only to the D-Bus connection
that created the session, where earlier versions broadcast them, and the server made each new
session on a connection of its own while its clipboard listened on the first. Every session is now
made on that first connection. This also lets the server stop the previous session at a disconnect
on every GNOME version, which Mutter had been refusing.

**Clipboard fixes on GNOME.**
- Connecting no longer takes over the desktop's clipboard, which wiped what the local user had
  copied and made pastes fail with "Tried to read own selection".
- After a reconnect, GNOME's echo of the server's own copy was taken for new content, so the
  client's requests for text failed and xfreerdp3 retried them without end.
- Clearing the clipboard on the desktop now clears it for the client too.

**Clipboard formats.**
- HTML copied on the desktop reaches the client in the wrapper Windows applications expect; it
  arrived bare, and FreeRDP couldn't paste it. On KDE it arrived as plain text, because two
  clipboard routes both announced each copy.
- A JPEG or BMP copied on the desktop is read in the type it's offered in; it was asked for as
  PNG, and a failed conversion left the client's paste hanging.
- A bitmap copied on the client can be pasted as `image/bmp` as well as `image/png`, for
  applications that take only BMP.
- A client copy of an image with HTML reached the desktop as the image alone on the wlroots
  desktops.
- A desktop copy offering the same types as the copy before it wasn't noticed on KDE and the
  wlroots desktops.

**Paste requests are answered in order.**
- A request mstsc never answered stayed first in the queue and shifted every later answer onto
  the wrong request, which ended in image decoding errors.
- A request that had been canceled was still sent, and its answer was taken for the next paste.
- After the client copied something, a later desktop copy in the same format reached the client
  as the client's own old content.
- A paste whose text preview in the log cut a multi-byte character crashed the clipboard task,
  and the clipboard stayed dead until the server was restarted.

**`clipboard.allowed_types` and `clipboard.rate_limit_ms` do what they say.** Nothing read
`allowed_types`, so every format crossed whatever it listed. It now filters both directions by
kind (plain text, HTML, RTF, images, files), refuses a client's request for a kind it keeps out,
and logs the kinds kept out; an empty list still allows everything. `rate_limit_ms` applied on
one clipboard route only, and there it dropped a change inside its window, which could leave the
client holding a clipboard the desktop no longer had. It now applies on every route, and the
newest copy inside the window is sent when the window ends.

**A file copied from Linux could reach the client cut short, with nothing in the log.** With the FUSE
file-transfer backend, a failed seek or read of the source file was sent as an empty chunk, which
the client takes as the end of the file, and a short read ended the file early the same way. It now
reads each chunk in full and answers a failure with an error response and an error in the log. Each
chunk sent is logged at debug level, and a line at info level says when a file has gone to the
client in full, so a transfer from Linux can be checked from the log like one from the client.

**Files a client offered stayed readable after it left.** Files copied on the client appear on the
Linux side as virtual files whose contents are fetched from that client when read. After it
disconnected they were still listed, and a read (Klipper previewing its history, for instance) was
forwarded to whichever client connected next, which had never offered them and could only answer
with an error. The virtual files are now removed when the client disconnects, and a read still
waiting on it fails at once.

**A file list the server has already cleared isn't offered to the next client.** After a client
leaves, the server releases the selection and clears its files from the FUSE mount, and KDE's
Klipper puts the last file list back on the selection. The next client to connect was announced a
file that no longer existed, with two warnings and a file format that had no list behind it, which
made a paste fail on the client. Entries of the server's own FUSE mount that are gone, or that
belong to another server process, are now dropped quietly; and when no file is left, the file
formats are left out of the announcement.

**The server says when the screen-sharing permission leaves out the clipboard.** A permission
granted without the clipboard, or one from an earlier version that didn't ask for it, starts the
session with the clipboard off, and every copy and paste failed with an unexplained portal error.
The server now says so once at start, leaves the clipboard off, and names the fix: run
`lamco-rdp-server --clear-tokens` and allow the clipboard when the dialog asks again.

**`clipboard.enabled = false` keeps the clipboard out of the permission dialog.** The server made no
clipboard channel, but the portal session still asked for clipboard access.

**An image copied on a FreeRDP or Remmina client pastes on the desktop.** Those clients offer an
image as PNG and JPEG files as well as a bitmap. The server asked for the JPEG file and then read
it as a bitmap ("DIB header larger than data"), and it refused the bitmap itself because its
header was the 108-byte kind ("Invalid DIBV5 header size: 108"), so no image arrived. The server
now reads what was sent from the data, passes a PNG or JPEG file on as it is, and reads a bitmap
header of any standard size (GitHub issue #85).

#### Audio

**Sound no longer runs seconds behind the picture.** Windows Remote Desktop let its audio queue
grow to 1.6 or 1.7 seconds in the seconds after sign-in, and further after a stall, and never
shortened it again, so the sound ran that far behind the picture for the rest of the session. That
happened in three of six manual test rounds on one day, up to 2.6 seconds in one of them. The
server sends audio in real time, so sending faster can't shorten the queue. It now reads the queue
from the client's two confirmations of each audio block: When it stays over 400 ms for 2 seconds,
the server leaves out enough audio to bring it back to about 150 ms, which is heard as one short
gap. It does this at most once every 10 seconds, and stops for the session if the client builds
the queue back up three times in five minutes after catch-ups had shortened it, or if six in a row
don't shorten it. A client that confirms each block once is left as it is.

**Audio fixes.**
- A client without Opus gets IMA ADPCM, about a quarter of PCM's 1.4 Mbit/s. The server offered a
  format under that name that wasn't it.
- A host with no sound card and no sink of its own gets one from the server at start, so sound
  played on the desktop reaches the client; before, there was nothing to capture.
- The Snap has sound: It now uses the `pipewire` interface, and when that isn't connected it says
  once which `snap connect` command connects it instead of logging an error per capture thread.
- Windows clients and xfreerdp3 confirm each audio block twice; the second confirmation was
  logged as unmatched and the hold time was always zero.

#### Flatpak and Snap

**The Flatpak and the Snap can encode H.264 in software with Cisco's OpenH264.** Neither can carry
the library, since Cisco covers the H.264 royalties only for copies downloaded from Cisco, and
neither can see the system's, so without a GPU that encodes they sent RemoteFX Progressive. Each
now looks for it in its own folder first, `~/.var/app/io.lamco.rdp-server/data/openh264` for the
Flatpak and `~/snap/lamco-rdp-server/common/openh264` for the Snap, and takes Cisco's file name as
downloaded. Until it finds one, the log names that folder, and says to unpack the download when
only the `.bz2` is there. On a 3-core virtual machine the Flatpak with Cisco's OpenH264 2.6.0
encoded a full-screen frame in about 24 ms, against 60 ms on Progressive with stalls of seconds.

**The Snap works.** 1.4.5's Snap had these faults:
- It stopped as soon as the portal handed it the screen, with "Failed to create MainLoop" in its
  log, because PipeWire's plugins, modules and client configuration weren't where PipeWire looks
  inside the Snap.
- On GNOME it had no keyboard or mouse: It took itself for a native install and tried GNOME's
  private interface, which the Snap's confinement refuses. It now goes through the portal, as
  the Flatpak does.
- Checks that listed every name on the session bus, which the confinement refuses, found no
  keyring, clipboard manager or portal backend. They now ask for the names they need.
- Its log level couldn't be raised, because the Snap's own environment fixed it.
- A log folder picked in the GUI was saved as a path that exists only inside the sandbox.

**The Snap and the Flatpak use the compositor's own protocols on Sway, Hyprland, niri and the
other wlroots desktops.** Their portal has no RemoteDesktop, and both packages used only portals,
so on Sway the Snap refused to start with no ScreenCast backend and was view-only with one. Both
now carry the direct route the native build uses there (the compositor's own capture, virtual
input and clipboard protocols) and use it when the portal can't drive a session. The Snap reaches
those protocols. What the Flatpak reaches depends on the host's Flatpak: From Flatpak 1.16 on,
Sway, Hyprland and niri hide them from a sandboxed application, which leaves the Flatpak
view-only there; with Flatpak 1.14 and older, as on Ubuntu 24.04 and Debian 12, nothing is hidden
and the Flatpak has keyboard, mouse and clipboard too. The server decides from the protocols it
actually sees and says in one line what the desktop gives it. On these desktops capture no longer
goes through PipeWire at all, so a native install stops leaving an unused screen-source node in
PipeWire for every captured output.

**The Flatpak knows which desktop it's on.** The desktop was recognized by its process name, which
a sandbox can't see, so the Flatpak ran with "Compositor: Unknown" and without the adjustments
each desktop needs, on GNOME and on Budgie among others. It's now recognized from the session's
environment and the Wayland protocols it offers.

**The Flatpak and the Snap find the GPU's H.264 encoder at start.** The server looks for a hardware
encoder by running `vainfo`, which neither package carried and which can't be installed into a
sandbox. On an Intel or AMD GPU every start said it was using software encoding and to install
libva-utils, and the capability report and the GUI's hardware page showed no encoder, though VA-API
encoded once a client connected. Both packages now have `vainfo`.

**Vulkan Video works in the Snap.** The Vulkan loader and glvnd inside it looked for GPU drivers
only in the base snap, which has none, so with Vulkan Video chosen the Snap found no GPU and sent
RemoteFX Progressive. It now looks where snapd puts the host's NVIDIA driver and where the Snap
keeps Mesa's. On an RTX 4060 the Snap encodes with Vulkan Video when it's chosen; NVENC still comes
first on NVIDIA.

#### GUI and D-Bus

**The GUI's messages are in its log too, and `LAMCO_GUI_START=1` starts the server when the GUI
opens.** What the GUI tells you, such as why the server didn't start, also goes to its log at INFO,
WARN or ERROR, so a report can include it. With `LAMCO_GUI_START=1` in its environment the GUI
presses Start once at launch, which suits an autostart entry, and lets the release test run a
sandbox's first start without driving the mouse.

**The GUI starts in a virtual machine that has neither `glxinfo` nor `lspci`.** The GUI names the
GPU with one of those two tools to decide between GPU and software rendering. On a system with
neither, NixOS's default among them, it couldn't tell a virtual GPU from a real one, chose GPU
rendering, and stopped at its first shader with "GPU Rendering Error". It now reads the display
card's kernel driver as well, so a virtio, QXL, Bochs, Cirrus, VMware, VirtualBox or Hyper-V
display gets software rendering, as it does where the tools are installed.

**When the server won't start, the GUI says why.** A start that no client could sign in to, such
as the Flatpak's or Snap's first one, with no NLA password stored, stopped with "The server didn't
start: With these settings no client could sign in. The log says what to change." The GUI now
shows the server's own reason, which names the fix: For the first start, set the NLA password on
the Security tab.

**The GUI saves what you changed, and only that.**
- A config file that failed to load was silently replaced by the defaults at the next Save. The
  file is now left alone, the reason is shown, and Save is off until the file is fixed or you
  choose Start From Defaults, which keeps a copy of the old file first.
- Save wrote every setting, the values of `LAMCO_` environment variables among them, and dropped
  the file's comments. It now writes only the values that changed.
- Validation never ran. Each edit is now checked, and Save is refused while an error remains;
  typing 5 for the clipboard's maximum size had saved about 5 TiB.
- A save while the server runs says that the new settings apply after a restart, and keeps
  saying so until the server stops.
- The security mode list has Standard RDP, and the keyboard layout list offers the names the
  server takes (`jp`, `kr`, `cn`).
- About thirty settings that the server doesn't read (the video pipeline section and the session
  timeout among them) were shown as working controls. They're shown with their saved value and a
  note saying so, and three that the server does read are no longer marked as unused.
- On first run the footer said the configuration was saved before any file existed, and the TLS
  warning stayed on screen after a certificate was generated.
- The GUI offered to set up a TLS certificate when the configured paths were under `/etc` and
  the server would have found the one in `~/.config/lamco-rdp-server` anyway.

**The D-Bus management interface reports the server's real state.** Its Status, ActiveConnections
and Uptime properties never changed from their defaults, DisconnectClient did nothing, and
ReloadConfig sent a command nothing received. The properties now follow the server, a listening
or waiting server is reported as such instead of stopped, DisconnectClient ends that client's
connection, and ReloadConfig says that a restart is needed.

**The GUI and D-Bus always showed 0 ms latency.** `PerformanceUpdated.latency_ms` read a latency
snapshot that nothing ever filled in. It now carries the average time from sending a frame to the
client acknowledging it (the last second of acknowledgements): Network both ways plus the client's
decode, the delay a user actually sees. The same figure is in the EGFX section of the metrics
snapshot as `frame_ack_rtt_ms`.

**The GUI's logo no longer blinks while the server runs.** The view rebuilt the logo image on every
redraw, which happens every 100 ms while the server is running, so it was decoded again each time.
On a shared desktop the blinking also kept the encoder sending a small update continuously.

**In a narrow window the GUI's buttons stay on screen.** The header held the build line, Start or
Stop, and Import, Defaults, Save and Export on one line about 1,100 pixels wide, and anything past
the window's right edge was cut off. The window asks for at least 700 pixels, but a tiling
compositor sizes it to its layout anyway: Sway gave it 640 beside a terminal, and Save and Start
Server were out of reach. Below 1,200 pixels the header now wraps onto a second line, and so do the
tab rows.

#### Logging and diagnostics

**The log names the encoder that actually runs.** On a host whose display is a virtual GPU, the
start of the log said "using software encoding" because VA-API had nothing to offer there, even
where NVENC then encoded the whole session, and the AVC444 encoder called itself VA-API whatever
the backend was. Seen on a VM with an NVIDIA RTX 4060 behind a virtio display. The first line now
says that NVENC and Vulkan Video are still tried, and the second names the backend.

**A placeholder OpenH264 is named for what it is.** Fedora installs `noopenh264`, a stand-in library
with no encoder in it. The server loaded it and reported only that the encoder couldn't be created.
The warning now names the file and its size and, when the file is too small to be an encoder, says
it is a placeholder and how to install Cisco's build (`sudo dnf swap noopenh264 openh264`). Graphics
still go out as RemoteFX Progressive until then, as before.

**On Fedora with an Intel GPU, the log names the driver package that has H.264 encoding.**
Fedora's `libva-intel-media-driver` leaves out H.264 and HEVC, so the server falls back to software
encoding. The log said to install `mesa-va-drivers-freeworld`, which is the fix for AMD GPUs. It
now names the driver it found and, on an Intel GPU, says to replace `libva-intel-media-driver`
with RPM Fusion's `intel-media-driver`.

**The console copy of the log can't stall the server.** With a log file set, the file was written
from a worker thread but the copy on stdout blocked the calling thread. With stdout going to a file
on a slow disk the whole process, audio capture included, went silent for 100 to 340 ms every 8 MiB
of log, with a dispatch stall warning each time. The console copy now goes through a non-blocking
writer and drops lines under a flood; the file stays complete. Without a log file stdout is the log
and stays synchronous. In a 10 minute soak the stall warnings went from 13 to none.

**OpenH264's log level now actually applies.** The option number for it was wrong (21, which is
"add prefix NAL units", and 30 before that); it is 25 in OpenH264's header.

**The encoder self-test's OpenH264 decoder no longer flushes after every call.** Each mid-stream
flush leaks one picture slot in single-threaded OpenH264 (cisco/openh264#3872), so valid streams
were reported as rejected a few frames into every GOP (the sixth with NVIDIA's three reference
frames). The decoder is built without that flush, and FFmpeg decodes the same bytes either way.

**Start-up and diagnostics.**
- The "Portal Backend" line at start names the backend that is running. It read "GNOME" on
  COSMIC, where GNOME's backend is installed too (GitHub issue #85).
- `--show-capabilities` gives up after 30 seconds instead of waiting forever on a desktop that
  doesn't answer.
- A busy Plasma shell could hold the start for 8 seconds while the server asked for its version;
  it now waits one second.
- The start-up lines say whether a permission dialog will appear on the route actually chosen;
  on GNOME they announced a dialog that route never shows.
- The advice to install `vainfo` appears once, and only on machines with an Intel or AMD GPU.
- Where `vainfo` isn't installed, the start-up lines say that the server can't tell yet whether
  VA-API works and that it's still tried when a client connects. They said no hardware encoder
  had been found.
- A compositor that renders on another GPU is no longer reported as rendering in software.
- An H.264 encoder that keeps failing is reported as a warning, and after 30 failures in a row
  the log says the picture is frozen.
- A session with no clipboard route says so in a warning, once, instead of logging each lost
  copy as normal.
- The "display pipeline iteration slow" warning counted the encoder's own work and appeared on
  every connection, on a host with more outputs than the client is shown the wait of the unshown
  output's pipeline counted as a stall every 100 ms, and without H.264 the RemoteFX Progressive
  or Planar encoding counted as a stall with no encode time. It's now a summary of real stalls,
  and a warning only when ten or more fall inside 30 seconds or one takes a quarter second.

### Security

**Only the desktop owner can log in with PAM.** Any account the PAM stack accepted could log in,
so on a host whose PAM consults a directory (sssd, winbind, LDAP) any directory user with a valid
password got the owner's live desktop. Logins are now limited to the account the server runs as.
The PAM conversation no longer answers a second-factor prompt with the password, and the Fedora
stack uses `password-auth` (as sshd does) instead of `system-auth`, whose fingerprint and smartcard
modules would wait on the local reader. The stacks drop their unused session and password lines.

**Failed sign-ins are limited per address and per account, and 50 in a row disable sign-in until the
server restarts.** The old limit was five failures per address, then five minutes. Now the first
three failures cost nothing, then the wait climbs: 5 s after the fourth, 15 s after the fifth, a
minute after the sixth to ninth, five minutes after the tenth to fourteenth and fifteen minutes from
then on. Failures are remembered for fifteen minutes. The same ladder counts failures against the
account name, so guessing spread over many addresses is held back too. Fifty failures without a
successful sign-in in between disable sign-in for every client until the server is restarted: the
log says so at error level, the login screen shows "Sign-in is disabled", and the GUI's Status tab
shows "Running, sign-in disabled (restart to re-enable)". A successful sign-in resets the count
toward that limit.

**The NLA password moves out of config.toml.** `lamco-rdp-server --set-nla-password` stores it in
the same secret store as the portal restore token (Secret Service, TPM, or machine-bound encrypted
file), and `[security].credssp_credentials` keeps only the username. A password still written in
the config works but the server warns that it is stored in plain text. `--clear-nla-password`
removes it.

**The system service's management interface asks polkit.** On the system bus any local user could
call `io.lamco.RdpServer.System`: read the whole configuration, a stored NLA password among it,
and write a new one, which could turn sign-in off for the next start. Each method now asks polkit
about the caller first, with the actions the package's policy already defines, and is refused
when polkit can't answer. GetConfig no longer returns the password. The session bus, which only
the session's own user can reach, is unchanged.

**`[security]` can't be changed from the environment.** Any `LAMCO_` variable overrode the config
file, so `LAMCO_SECURITY__AUTH_METHOD` could turn sign-in off without a trace. `[security]` is
now never overridden from the environment, only variables of the form `LAMCO_SECTION__KEY`
override anything, and every override applied or refused is logged.

**Dependency security updates.** The release's lockfile clears every RustSec vulnerability
`cargo audit` reported against it. The updates are rustls 0.23.46 (RUSTSEC-2026-0285 and 0346 to 0349, in the TLS
handshake), rustls-webpki 0.103.17 (0382), cryptoki 0.12.1 (0286, an out-of-bounds read),
crypto-bigint 0.7.11 (0387), ctutils 0.4.8 (0385), tokio 1.54.1 (0386) and libz-sys 1.1.33 (0418
and 0544). zstd-safe (0398, 0403) is gone from the build: It came in with two IronRDP codecs the
server never uses. Still open and acknowledged in `.cargo/audit.toml`: RUSTSEC-2023-0071, the rsa
timing side channel reached through IronRDP's NLA code, with no fix upstream, and two quick-xml
advisories reached only at build time.

### Packaging

**Every package is built with all three GPU encoders: VA-API, NVENC and Vulkan Video.** They were
built with VA-API alone, so a machine with an NVIDIA GPU encoded in software. Nothing from NVIDIA
is needed to build: The CUDA version is fixed in the source, and NVIDIA's libraries are loaded
from the driver when the server finds them. The Debian and RPM packages recommend the Vulkan
loader, the AUR package lists `nvidia-utils` as optional, and the Gentoo ebuild has `nvenc` and
`vulkan` USE flags, on by default.

**Packages install the PAM service file.** No package installed `/etc/pam.d/lamco-rdp-server`, so
PAM applied its `other` policy, which denies everything on Arch and Fedora: Every sign-in failed
with correct credentials. The Debian, RPM (RPM Fusion and OBS) and AUR packages now install a
stack for their distribution (`common-*` on Debian, `password-auth` on Fedora, as sshd uses,
`system-remote-login` on Arch, and openSUSE's own `common-*` stack in `/usr/lib/pam.d`). The
Gentoo ebuild installs one, and the NixOS module declares the service. `packaging/README.md`
lists the file each kind of install uses, including the one to install by hand after a build
from source. The server treats PAM as unavailable when neither `/etc/pam.d/lamco-rdp-server` nor
`/usr/lib/pam.d/lamco-rdp-server` exists, and refuses to start with an error naming the file.

**The packaged user service starts everywhere, and PAM and pasted files work under it.** On Ubuntu
26.04 the service failed every start with status 218/CAPABILITIES, because three of its
hardening settings need the user's service manager to drop capabilities, which it can't there.
The rest of its sandboxing kept the server from two of its jobs: PAM's password check couldn't
run, so the default sign-in was refused at every packaged start, and pasted files were mounted
where the desktop couldn't see them. The user unit now carries only what was measured to work
there: It keeps the server's files private (`UMask=0077`), its memory out of core dumps, and
its kernel keyring separate from the user's (`KeyringMode=private`). Every other sandboxing
directive either breaks one of those two jobs or does nothing in a user's service manager.
The system service keeps the full sandbox. The units don't restart the
server after exit statuses 69, 77 and 78 (see Changed).

**A Nix flake and a Gentoo overlay come with each release.** `lamco-rdp-server-nix-VERSION.tar.gz`
is a flake with the package and a NixOS module (`enable`, `autoStart`, `openFirewall`) that
installs the user service, the D-Bus files and the PAM service; use it as a flake input.
`lamco-rdp-server-gentoo-overlay-VERSION.tar.gz` is an overlay with the ebuild. Both build from
the release's source tarball, and their READMEs under `packaging/` have the steps. Neither is in
nixpkgs or the Gentoo repository.

**The Debian package carries the current license.** Its copyright file still had the license text
from before the 2026-06-10 revision (Licensor "Lamco Development", the earlier grant classes and a
Change Date of 2028-12-31), so the 1.4.5 package's `/usr/share/doc/lamco-rdp-server/copyright`
didn't match its LICENSE. The BUSL-1.1 block is now LICENSE's text.

**The Flatpak runs on the freedesktop 26.08 runtime**, with its current Mesa, PipeWire and VA-API
stack, and builds with LLVM 22 and FUSE 3.18.3. Flatpak installs the runtime with the app.

**The Snap is built on core26 (Ubuntu 26.04).** It now carries PipeWire 1.6, OpenSSL 3.5, FUSE
3.18 and current Mesa and Intel media drivers from the base itself, instead of noble's versions and a
PPA for the Intel driver. snapd installs core26 with the Snap where it isn't already there.

**The packages recommend OpenH264.** Debian and Ubuntu recommend `libopenh264-8`, or
`libopenh264-7` on Ubuntu 24.04; the RPMs recommend `openh264` on Fedora and `libopenh264-8` or
`libopenh264-7` on openSUSE. Without the library, and without a GPU encoder, there is no H.264
encoder, and on a stock Ubuntu install, where it is not installed by default, graphics went out
uncompressed at 4 to 8 MB per frame.

**Building the packages.** Every package that builds from source declares libgbm, which the build
needs. The patch for cros-libva is gone from the AUR, OBS, RPM Fusion and Debian packaging: The
fix it carried is in the pinned version, and the patch no longer applied. The `metrics-server`
feature is in the default set and in the Flatpak, Snap and AUR builds. The release tarball ships
`example-config.toml`, which the config tests read, and the test that needs a running compositor
is skipped like the others that need a session, so the tests pass from the tarball and in a
build sandbox (GitHub issue #80).

**Building from source needs Rust 1.95, and the D-Bus stack is zbus 6.** Rust is up from 1.94: The
server and its capture crates use parking_lot 0.13, which requires it, and the packages' build
requirements say so. Every D-Bus and portal path moved to zbus 6 and ashpd 0.14. The release
builds against lamco-pipewire 0.10.3, lamco-video 0.6.2, lamco-portal 0.5.4 and
xdg-desktop-portal-generic 2.0.3 from crates.io; entries above that name an earlier version of
one of these say where a fix was made, and these are the versions the release needs. The H.264
and RemoteFX Progressive encoders moved out of `src/` into a workspace crate,
`crates/lamco-encoder-engine`, built with the server under the same license and not published on
its own; the `h264`, `vaapi`, `nvenc` and `vulkan-video` features are unchanged. IronRDP is
pinned to `lamco-admin/IronRDP` at upstream master plus four pull requests still open upstream
(#2452, #2465, #2466 and #2470); every other IronRDP change this release relies on has merged
there.

**Builds without optional features compile again.** Leaving out `h264` or `portal-generic`
failed to build, and the pure-Rust Opus build (`opus-pure-rust`) failed clippy. Every default
feature except the Opus backend can now be dropped on its own.

## [1.4.5] - 2026-09-02

### Added

**Area capture on GNOME, so a fullscreen video no longer freezes the session.** Mutter stops recording a monitor stream entirely while a fullscreen or maximised surface is handed to direct scanout: its monitor source copies from the scanout buffer and gives up when it cannot, which froze the remote picture for the length of any video (GNOME/mutter#3903; upstream fix mutter!5276 is approved but unreleased). Mutter's area source re-paints the stage into its own framebuffer instead, and carries no such gate on either GNOME 49 or 50. The server now resolves the monitor's rectangle through `org.gnome.Mutter.DisplayConfig` and records that area. Because an area's rectangle is fixed when the stream is created and Mutter never updates it, the session handle records what it captures, and when a client connects to a still-live session the server re-checks the rectangle against the compositor and rebuilds the session if the host's resolution, scale or layout has moved; a compositor that will not answer is treated as no evidence of change rather than a reason to tear down a working session. An area stands in for exactly one monitor, so a multi-monitor layout, and any connector whose rectangle cannot be resolved, fall back to the monitor stream. Selected by `capture.gnome_record_mode`: `auto` (the default: area on a single monitor where a rectangle resolves, which in practice is every released Mutter today), `area` (prefer area, same fallbacks), or `monitor` (always the monitor stream, accepting the freeze). The costs are real: an area stream always re-composites where a monitor stream blits, Mutter's area source runs at a fixed 60 fps, and the rectangle needs rebuild machinery a monitor stream gets for free. Along the way, an area stream was found to report a 0x0 size in its stream parameters, and advertising a 0x0 desktop made a strict client abandon the connection during finalize; a zero dimension is now treated as absent on every Mutter path and the area the server asked for is used instead. The trade-offs, the evidence, and the open question of whether this is a workaround or the right architecture are set out in `docs/decisions/GNOME-CAPTURE-SOURCE-AREA-VS-MONITOR-2026-08-30.md`.

**VA-API hardware encoding is now used for EGFX H.264, both AVC444 and AVC420.** Hardware encoding had been configurable for some time and the encoder factory existed, but the display pipeline never called it, so every EGFX session encoded in software with OpenH264 regardless of the setting; the GUI's own note on the toggle said as much. On a build with the `vaapi` feature and `hardware_encoding.enabled` set (off by default), both the AVC444 encoder, which is the path most Windows clients including mstsc negotiate, and the AVC420 encoder now prefer a VA-API GPU encoder and fall back to software OpenH264 when one cannot be built, whether because there is no VA-API, the driver exposes no H.264 encode entrypoint, or the factory produced a different backend. The decision is made when the encoder is constructed, so a failure falls back before the first frame rather than mid-stream, and the log says which path was chosen. Two constraints shaped the implementation: MS-RDPEGFX requires the AVC444 main and aux subframes to share one encoder and one DPB, so the hardware encoder gained an NV12 entry point that takes a pre-formed view and an explicit keyframe decision; and VA-API handles are thread-affine, so a dedicated encoder thread services BGRA and NV12 requests one at a time in order, which is also what keeps the AVC444 DPB unified. Only VA-API implements the dual-view entry point today, so NVENC and Vulkan Video builds still fall back to software for now. The GUI notes now say the toggle takes effect on the next connection and needs a VA-API driver with H.264 encode plus libva-utils. Performance telemetry and the GUI Performance tab also name the active encoder backend (`openh264` or `vaapi`), where the field was previously always empty.

**Server-driven cursor shape and position, so the client draws the pointer itself.** When the capture stream carries cursor metadata, the server now turns it into RDP pointer updates instead of ignoring it, on both the EGFX and the RemoteFX/bitmap paths. A shape change is detected from the compositor's cursor id, so most frames are position-only; on a real change the bitmap is converted to a New Pointer Update (shapes up to 96x96) or a Fast-Path Large Pointer Update (up to the protocol's 384x384 ceiling, gated by what the client negotiated through the Large Pointer Capability Set), and a round-robin cache of eight slots keyed by cursor id lets a recurring shape go out as a cached pointer instead of a full re-encode. Position is mapped through the same coordinate transformer the input handler uses in the opposite direction, so monitor lookup, DPI scaling and virtual-desktop normalization match input; a hidden cursor sends a single hide per hidden span. The Android Microsoft RD Client renders the spec's bottom-up XOR rows flipped, so shapes appeared upside down there; that client is detected by its `AVC_DISABLED` EGFX capability flag and sent top-down rows. The `[cursor]` config section previously reached nothing outside the GUI editor; it now builds a live cursor strategy. `cursor.auto_mode` was meant to switch to predictive mode once measured latency exceeded `cursor.predictive_latency_threshold_ms` (100 ms by default), but nothing ever fed it a latency; the server now reuses the NetworkAutoDetect round-trip time it already measures, ticks at `cursor.cursor_update_fps` (60 by default), and in predictive mode re-emits the pointer position at the predicted coordinates between real cursor samples, so on a high-latency link the cursor switches to prediction and moves smoothly, and on a low-latency link nothing changes. `cursor.mode = "painted"` (server-side compositing) is accepted but behaves like metadata until compositing exists.

**Real multitouch input over MS-RDPEI on the libei input path, off by default.** Touch from an RDP client previously reached the desktop only as mouse emulation. Touch contact frames from the RDPEI dynamic virtual channel are now queued onto the same batching pipeline the mouse and keyboard use, tracked through a per-contact state machine matching MS-RDPEI's down, hover and engaged model, and injected through the EIS strategy's touchscreen device. Touch frames are never coalesced or dropped, because losing a down or up transition would leave a contact stuck engaged, and touch state is reset on reconnection. Injection works only on the EIS/libei strategy; other strategies keep the no-op default. Gated on `input.enable_touch` (the "Enable Touch Input" GUI toggle, default off): when off the RDPEI channel is not offered to the client at all. Pen input has no injection path in this stack and keeps its log-only default.

**The client's negotiated keyboard layout is applied to the session.** RDP clients announce their keyboard layout during connection and the server ignored it, so every session ran the scancode mapper as a US layout whatever the client had. The layout is now received on connection and applied to the session's keyboard handler for the layouts with real override tables (US, UK, German, French, Belgian, Italian, Spanish, Portuguese); anything else keeps the US default, including CJK, which arrives as Unicode keyboard events rather than scancodes. Separately, the portal-generic strategy never implemented keysym injection, so every non-ASCII Unicode keystroke on that path was silently dropped; it now resolves the keysym through the backend's own keymap. wlr-direct still cannot inject keysyms because `zwp_virtual_keyboard_v1` has no such request, and the strategy now documents that in place.

**Round-trip time and bandwidth are measured and reported to the client.** RDP's NetworkAutoDetect lets a server probe the connection and send the client a Network Characteristics Result, which clients such as mstsc and Remote Desktop Manager use to size their receive and jitter buffers. Nothing in the desktop session paths drove it before, so a desktop session measured nothing and sent nothing. Both desktop session paths now enable auto-detect, share the RTT handle with the EGFX flow controller as a freshness floor for its own estimate, and probe every 250 ms while the EGFX channel is ready. The result carries base RTT, bandwidth and average RTT; the server side of that was filed upstream to IronRDP and is now inherited from upstream master.

**HTML and image pastes from Windows now work on the Wayland data-control clipboard path.** On compositors served by the data-control provider (`ext-data-control-v1` or `wlr-data-control-v1`, no portal involved), the compositor's send is synchronous, so the server must already hold the bytes when asked for them. The eager fetch on a Windows copy covered only plain text and file lists, which left HTML and images announced with an empty source behind them. The announcement now also queues CF_HTML (published as `text/html`) and one image format, preferring PNG, then DIB converted to PNG, then JPEG and GIF as passthrough, chained one request at a time since IronRDP allows one outstanding data request. Both are gated by the HTML and image entries in `clipboard.allowed_types`, which previously nothing consumed, and decoded images larger than `clipboard.max_size` (10 MB by default) are not published rather than served partially.

**Capture protocol, monitoring and notification settings are editable in the GUI.** Three config sections were fully functional server-side but had no GUI representation. `[capture]` (the Wayland capture protocol for the portal-generic strategy, fallback, and handshake timeout) appears on the Video tab; `[monitoring]` (performance snapshots and the Prometheus and `/health` bind address, active only with the `metrics-server` feature) under Performance; `[notifications]` (desktop notifications on server error and on TLS certificate expiry) on the Status tab. `[diagnostics]` stays config-only by design, since the decode self-test and H.264 dump cost real CPU and disk.

**Wayland color and display observers.** Two server-lifetime Wayland clients read live compositor state so the encode and resize paths can act on what the display is doing instead of inferring it. A `wp_color_management_v1` observer binds each output and reads its image description (transfer function SDR, PQ or HLG, primaries, luminances, and mastering-display metadata) into a live per-output snapshot, re-reading on change. A `zwlr_output_management_v1` observer reads every wlroots output head and its modes and can apply a configuration. Both are read-side only: the server captures through PipeWire and owns no surface. The color observer starts only where the compositor advertises `wp_color_manager_v1`, and the output observer only on wlroots-family compositors (Sway, Hyprland, or a generic wlroots detection). Three new `[display]` keys, all defaulting to true, gate them: `color_management`, `output_management`, and `resize_drives_output_mode`. When the H.264 encoder is initialised for a client the server now warns if any observed output is HDR, since those pixels would otherwise be squashed to 8-bit SDR silently. The runtime behaviour was not checked against a real compositor when it landed; `docs/analysis/WAYLAND-COLOR-OUTPUT-HDR-VERIFICATION-2026-07-07.md` records what remains to be confirmed.

**Dynamic resolution on wlroots.** On a client-initiated resize, the server now asks a wlroots-family compositor to switch the first enabled output head to a custom mode of the requested width and height through `zwlr_output_management_v1`, so the physical output changes resolution instead of the server only capturing a scaled region. This applies in direct-channel (portal-generic) mode as well, where the request was previously ignored because the compositor output was fixed. It is best-effort and non-fatal: a missing serial or head is logged at debug and the PipeWire capture-side resize still runs. The target is the first enabled head, not necessarily the one being captured, a known multi-monitor gap. Gated by `display.resize_drives_output_mode` and requires `display.output_management`.

**Experimental HDR to SDR tone-mapping (opt-in, off by default).** A standalone, unit-tested DSP module (PQ/HLG EOTF decode, BT.2020 to BT.709 gamut map, Hable filmic tone-map normalised to the source peak, sRGB re-encode). When `display.hdr_tone_mapping` is enabled and the color observer reports an HDR output, captured PQ/HLG frames are tone-mapped to SDR before damage detection and encode. It is off by default because whether a compositor delivers HDR-encoded pixels over the capture stream is compositor-specific; many tone-map to SDR themselves, and applying this to already-SDR pixels washes the image out. Known limits: the HLG path applies no display OOTF, the trigger reads the output's color state rather than the stream's negotiated encoding, and the conversion is per-pixel on the CPU with no SIMD, so it is costly at high resolutions. Requires `display.color_management`.

**Opt-in pure-Rust Opus audio backend.** The RDPSND Opus encoder is built through opus2, which as of 0.4 offers two mutually exclusive encode backends, and the choice is now a Cargo feature. `opus-libopus`, which joins the default feature set, keeps the C libopus backend compiled from vendored source and statically linked, so a default build produces the same encoder as before. `opus-pure-rust` swaps in mousiki, a pure-Rust port of the Xiph reference, which removes the C toolchain from the build and simplifies cross-compilation and static builds; mousiki is young and has limited x86 SIMD, so it encodes more slowly than libopus on x86 and is offered for evaluation and constrained toolchains rather than as the default. Any build that passes `--no-default-features` must now add one of the two explicitly.

**EIS Unicode input and discrete scroll (reis 0.7).** On the libei and Mutter Direct EIS paths, an RDP Unicode keyboard event for a character with no US-QWERTY evdev keycode (CJK, accented letters, emoji) was silently dropped. reis 0.7 exposes libei's `ei_text` interface, and the server now injects such characters by keysym through it when the compositor advertises the text capability (libei 1.6 and later); older compositors behave exactly as before. A Mutter Direct build without the `libei` feature forwards the keysym over Mutter's D-Bus RemoteDesktop instead. Discrete (notch) scroll is now forwarded as exactly one `ei_scroll.scroll_discrete` detent per RDP notch, where it was previously smoothed into a continuous delta of 15 units, so the compositor sees a wheel detent. An intermediate change that paired each notch with `scroll_stop` was found to make libei drop the whole frame, which left Firefox and GNOME applications unable to scroll, and was removed before release.

### Changed

- **Minimum supported Rust is 1.94, and the IronRDP pin is now a pure mirror of upstream master.** The last two fork-local IronRDP commits, mid-session CapsAdvertise decoder recovery and EGFX diagnostic logging, merged upstream on 2026-08-30, so the `lamco-admin/IronRDP` branch was fast-forwarded onto `Devolutions/IronRDP` master at `fb0c0413` with zero fork-local commits, kept under the fork URL by policy. `rust-version` rises from 1.89 to 1.94 to match the floor IronRDP's crates now declare; distributions whose toolchain has not reached 1.94 cannot build this release. Over the cycle the pin was rebased onto upstream several times, which brought in RemoteFX encoder correctness fixes (three RLGR entropy-encoder fixes, one of which had RLGR1 rendering a black screen on Windows 11 mstsc, masked in practice because the server resolves to RLGR3 against mstsc; a regression fix for a phantom coefficient on a trailing zero-run; and an output-buffer overflow that now returns an error instead of panicking), the ICAP entropy-coder weighting fix, server-configurable RemoteFX quantization, EGFX scaled-surface composition, and the connector auto-detect header fix. Upstream's typed-error migration changed the display and connection handler signatures, and ironrdp-server dropped its `tokio_rustls` re-export, so tokio-rustls 0.26 is now a direct dependency. Upstream also landed the RDP-UDP transport stack and an RD Gateway client stack, none of which is wired into the server yet.
- **Dependency refresh.** lamco-pipewire moves from the 0.5.x line to 0.6.13, which requires libpipewire 0.3.62 or newer at build and run time (up from 0.3.33); the 0.6 line carries the cursor bitmap metadata, the stream-tag read path, the corrupted-frame and mappable-buffer diagnostics, and the fix for the deinit crash described under Fixed. lamco-video 0.3.0, lamco-portal 0.4.5, lamco-rdp 0.8.0, lamco-rdp-input 0.2.0 (position on button events and multitouch), lamco-rdp-clipboard 0.5.0, and xdg-desktop-portal-generic 0.6.1 (capture request pacing, EIS frame atomicity and `ready()` gating) move with it. reis 0.6.1 to 0.7.1 (the binary had been compiling two copies of reis; it now resolves one), opus2 0.3.3 to 0.4.0, the Wayland binding stack to wayland-protocols 0.32.13 (which is what exposes the full `wp_color_management_v1` surface), nix to 0.31, zbus to 5.18, ashpd to 0.13.13 in the lockfile with the `0.13.7` floor unchanged, libloading to 0.9, x509-cert to 0.3.0 (collapsing two copies of x509-cert and der to one), the openh264 and openh264-sys2 floors to 0.9.8, and cudarc to 0.19.9, where 0.19.8 adds CUDA 13.3 toolkit support for `--features nvenc`. Security advisories cleared: rustls-webpki 0.103.13 (RUSTSEC-2026-0104, a reachable panic in CRL parsing, and 0098 and 0099, name-constraint bypasses) on the TLS path, cmov 0.5.4 (GHSA-3rjw-m598-pq24), crossbeam-epoch 0.9.20 (RUSTSEC-2026-0204), and h2 0.4.16 (RUSTSEC-2026-0258, unbounded empty DATA frames); anyhow and memmap2 clear two unsound warnings. Still open and acknowledged in `.cargo/audit.toml`: RUSTSEC-2023-0071, the rsa Marvin timing side channel reached transitively through picky and sspi with no upstream fix since 2023, and two quick-xml advisories that need 0.41 and are blocked on wayland-scanner and iced, build-time only.
- **GNOME now attempts DMA-BUF capture, and virtual GPUs are checked for Venus instead of refused by driver name.** The GNOME compositor profile forced shared-memory buffers, a default that predates lamco-pipewire's fix for the all-zero DMA-BUF data it was working around. The profile now recommends any buffer type, so GNOME sessions request DMA-BUF best-effort with shared memory as the fallback; it is not guaranteed because GNOME's DMA-BUF reliability still trails KDE's across driver and version combinations. Separately, the virtual-GPU gate forced shared memory on any virtio driver, which meant a Venus-capable virtio-gpu could never take the DMA-BUF path even though it can back CPU-readable DMA-BUF. The server now asks the kernel directly whether the connected virtio card supports the Venus capset, the same mechanism Mesa's Venus ICD uses, and only forces shared memory when Venus is confirmed absent; the startup line reads "Virtual GPU without Venus detected" when the fallback engages.
- **The GNOME direct-scanout freeze is now named in the log instead of looking like an idle desktop, and no longer floods it.** While a fullscreen surface is in direct scanout, Mutter marks every screencast buffer corrupted (GNOME/mutter#3903). Those buffers were dropped before a frame existed, so nothing downstream could tell the condition from a static desktop, while the capture crate warned once per buffer, about a thousand lines a minute. lamco-pipewire 0.6.11 counts them at the source and rate-limits that warning to the first and every hundredth. When a client is connected, no usable frame has arrived for 1.5 seconds, and at least ten corrupted buffers have accumulated in two seconds, the server reports a `VideoFramesCorrupted` health event and logs one warning naming the compositor condition and the upstream fix. The rate floor exists because corrupted chunks interleave at a low rate on healthy virtio/Venus sessions and an idle desktop legitimately sends nothing for seconds. With area capture (see Added) the freeze no longer occurs in the default single-monitor configuration; this diagnostic remains for monitor mode and the multi-monitor fallback.
- **The compositor's own output scale is now observable.** PipeWire lets a producer annotate a stream with `SPA_PARAM_Tag` key/value pairs, and Mutter publishes the logical monitor's scale there as `org.gnome.scale`. The server reads it every pass and reports it, which is the first time a compositor-provided scale has been visible from the capture side at all; every previous source left it to be inferred. Mutter sets the tag only on a virtual-monitor stream, so today it appears on headless GNOME sessions and nowhere else. Nothing consumes the value for sizing yet: this closes the observation half of the HiDPI gap, and DPI-aware resize remains deferred.
- **Headless GNOME sessions can present their virtual monitor as a real display.** Mutter's `RecordVirtual` accepts an `is-platform` property, which it documents as the output not being "interpreted as if the screen is shared, but more transparently as if it was a real monitor". For a headless server the virtual monitor is the session's only display, so that is the accurate description of it. Enabled with `capture.gnome_virtual_is_platform`, off by default since it changes how the compositor presents the session. Headless sessions only; it needs ScreenCast API version 3 (GNOME 46 and later), and older Mutter ignores the property rather than failing.
- **Faster BGRA to YUV conversion on the software H.264 path.** The AVC420 software encoder converted each frame through openh264's generic `from_rgb_source`, which reads one pixel at a time through a trait call and converts in floating point. It now uses `from_bgra8_source`, the contiguous route openh264 0.9.8 backs with hand-written AVX2 on x86_64, which accepts our BGRA layout directly with no reordering. Output is unchanged: upstream's own test asserts the two routes agree. The `openh264` and `openh264-sys2` floors are raised to 0.9.8 to match, which resolved to the same versions the build was already using.
- **Capability diagnostics recognize `ext-image-copy-capture-v1` as a dialog-free capture path.** The services registry had no notion of the standardized successor to wlr-screencopy, so the Unattended Access service reported "Basic Portal (dialog each time)" on compositors that implement it but not wlr-screencopy (Mir, phoc, Jay, Treeland, labwc, Wayfire 0.11 and later). Session establishment was never affected, since the strategy selector already checked the protocol directly; only the reported capability was wrong, and it now reads "ext-image-copy-capture (no dialog)" there.
- **Klipper cooperation mode warns when the running Plasma may hit the portal-kde clipboard crash.** KDE bug 515465 crashes xdg-desktop-portal-kde one to two seconds after a SetSelection call whenever Klipper reads the clipboard, on Plasma 6.3.90 through 6.5.x, fixed in 6.6.0 and not backported. The cooperation mode still calls SetSelection and is the branch chosen on KDE when no data-control protocol is available, so there is no safer mode to switch to; mode selection now consults the affected-version check and logs a warning naming the Plasma version, so a portal crash during clipboard sync is explainable from the log.
- **Startup diagnostics report the linked lamco-pipewire crate version and a clean libpipewire line.** Fixes get ported to both lamco-pipewire lines, so a log alone could not tell which one a binary was built against; the build now embeds the resolved crate version and the banner logs it next to the server's own. The `pipewire --version` continuation lines were also being emitted as raw, unprefixed text with no timestamp or level; only the linked libpipewire version is reported now, on one labelled line.
- **GUI settings regrouped by feature, with a new Display tab.** The Advanced tab had grown to more than sixty settings across seven unrelated groups. Damage tracking now lives under Performance, hardware encoding under EGFX as an expert section, cursor and cursor predictor under Input, and display control plus multi-monitor on a new Display tab in the Media category. Advanced keeps video pipeline tuning, advanced video, and logging. No config fields changed, so every control keeps its existing wiring.
- **Supply-chain auditing.** A weekly `cargo audit` CI workflow runs against the lockfile and writes a readable summary to the job, failing only when vulnerabilities are present; Dependabot now covers cargo and GitHub Actions with weekly grouped minor-and-patch updates. Git-pinned forks are outside Dependabot's reach and still need manual bumps.
- **`example-config.toml` matches the current defaults again.** The example had drifted from the defaults across roughly twenty fields and still carried two keys that no longer exist, `input.use_libei` (now `input.input_protocol`) and `display.allow_rotation` (now `display.frame_transform`); the parser does not reject unknown keys, so anyone who copied the example got silently ignored settings. It also showed an IPv4-only `0.0.0.0:3389` listen address while a fresh install defaults to dual-stack `[::]:3389`. The previously undocumented `[diagnostics]` section is added, and a test now fails on a stale value or a renamed key. The file is not installed by any package.

### Fixed

- **A GNOME server could stop accepting connections after a client connect.** The EIS handshake that Mutter Direct runs for every new client used reis's tokio event stream, whose poll returns pending right after clearing readiness without polling the socket again, so no waker was registered. tokio keeps stale readiness on purpose, which makes that sequence routine, and about one activation in fifty then slept forever with the compositor's handshake reply unread on the socket. The handshake runs on the accept task, so every later client sat in the listen backlog until the server was restarted. The server now drives the EI socket with its own stream that re-polls readiness after every drain, and the handshake is bounded by a five-second timeout with one retry on a fresh ConnectToEIS. The same stream serves the Portal RemoteDesktop (libei) path. Present since EIS input was introduced; first caught by the 1.4.5 release tests.
- **The first connection after an audio-enabled client disconnects no longer fails.** IronRDP's server event channel outlives a connection, so an RDPSND wave the previous client's sound handler had already queued became the first event the next connection dispatched, before its own audio channel had negotiated a format. IronRDP treated that as a fatal PDU error and dropped the new client about a millisecond into its session. The fork (b6be611c) now drops waves that arrive before the channel is ready instead of failing the connection. New in 1.4.5, since 1.4.4 never sent waves.
- **The Community Edition GUI can start the server inside the Flatpak and Snap sandboxes.** The GUI launches the server with the D-Bus management interface enabled so it can reconnect to it, and the server refused to run at all when it could not own `io.lamco.RdpServer` on the session bus, which is exactly what both sandboxes deny by default: Snap's AppArmor policy rejected the bind and Flatpak's D-Bus proxy answered "service unknown", so Start Server in the sandboxed GUI produced a dead child and no listener, since at least 1.4.4. The Snap now declares a session-bus `dbus` slot for the name and the Flatpak manifest grants `--own-name`, so the interface works in both, and a refused registration is now a warning rather than a fatal error, so the server keeps running without the interface wherever a sandbox still says no.
- **Desktop audio now reaches the client, at the right pitch and in sync.** The RDPSND handler negotiated a format and constructed an encoder, but nothing ever started PipeWire capture, in any release to date; `audio.enabled` defaults to on, so the client negotiated sound and then heard nothing. Capture now starts with the session, PCM is chunked at `audio.frame_ms`, encoded with the negotiated codec, and delivered as RDPSND waves, and the capture stops with the session so the PipeWire thread does not leak across reconnects. The capture target is the default sink's monitor rather than the ScreenCast video node, which is not an audio node. Two follow-on faults surfaced once audio flowed. mstsc picks the first PCM format it accepts and plays it on its native 44.1 kHz endpoint without resampling, so advertising 48 kHz first dropped pitch about 1.5 semitones and let audio fall behind video by roughly five seconds a minute; 44.1 kHz is now offered first and the whole path runs at the client's rate. And waves were stamped from a per-frame accumulator that lagged whenever capture fell behind real time, so the RDPSND server discarded them as stale (audible as dropouts); each wave is now stamped from wall-clock time since capture started.
- **The server no longer crashes when a client disconnects.** On GNOME with Mutter Direct (reproduced on Fedora 44, GNOME 49.6) the server took a SIGSEGV in the video capture thread on the very first client disconnect, every time. lamco-pipewire called `pipewire::init()` and `deinit()` independently from three uncoordinated threads, and `deinit()` frees process-global library state, so whichever thread stopped first freed memory a still-running sibling was built on. A second, distinct crash then surfaced on COSMIC with audio-only PipeWire use: `pw_deinit()` itself reliably segfaults a PipeWire-internal worker thread even with exactly one user in the process. lamco-pipewire 0.6.9 and later never call the real deinit at all.
- **Blurry, laggy video on GNOME when Mutter over-reports damage.** A user-reported blurry and laggy session traced to Mutter's ScreenCast damage hints claiming 91 to 97 percent of the frame had changed on nearly every frame, while the server's own pixel-diff calibration probe measured true change at 0 to 0.2 percent, for the whole connection. The server trusted the hints, re-encoded almost the entire frame every time, and spread its fixed bitrate over pixels that had not moved. The probe is now load-bearing: after `damage_tracking.compositor_hint_distrust_consecutive_samples` (default 3) consecutive samples diverge by more than `damage_tracking.compositor_hint_distrust_threshold_pp` (default 15 percentage points), the server stops trusting that connection's compositor hints and uses its own SIMD pixel-diff detector for the rest of the connection, reporting an informational `CompositorDamageHintsDistrusted` health event. The decision is sticky per connection and each new connection starts trusted again, so a compositor fixed upstream regains the fast path automatically; compositors whose hints are accurate never cross the threshold. The over-report reproduces on Mutter 50.1, which already contains the fixes for the known upstream damage bugs, so it appears to be a distinct case, most likely specific to virtual-monitor plus llvmpipe capture. The startup banner also now reports EGFX (H.264 AVC420/AVC444) with RemoteFX fallback instead of unconditionally printing "Codec: RemoteFX".
- **A configured listen port no longer resets to 3389 on every launch (#63).** `--port` had a default of 3389, so the argument was always populated and applied unconditionally, silently overwriting whatever port `server.listen_addr` in `config.toml` specified, including a port saved from the GUI. `--listen` and `--port` (and `LAMCO_RDP_PORT`) are now applied only when explicitly given: `--listen` alone keeps the configured port, `--port` alone keeps the configured host, and neither leaves the file authoritative.
- **Clients that never negotiate EGFX get their first picture, and a reconnect burst no longer wedges the listener (#57).** When a client connected, the display loop replayed the last cached frame so there was something to send before live capture produced one, but the replay was gated on AVC support, added to suppress redundant replays during a supposed codec-negotiation window that does not exist. For a RemoteFX or V8 client that gate was permanently false, so on a desktop idle enough that damage-driven capture produced nothing within the ten-second zero-frame window, the session was declared dead before a frame ever went out. This is the mechanism behind #57, confirmed live on Fedora GNOME under Mutter Direct across 40 or more reconnect cycles; the gate now requires only EGFX readiness, and the replay also fires once the five-second EGFX gate deadline passes without readiness, for plain screenshot and automation clients with no DVC channel at all. A follow-on bug then made that legacy replay re-fire on every loop iteration, flooding the graphics queue and starving the connection's own I/O until xfreerdp3 hit a broken pipe within about a second on Debian 13 GNOME; the init flag is now cleared correctly for bypassed clients. Separately, the accept loop serves one client at a time by design, but connection attempts that completed their TCP handshake while it was busy, and whose peer then gave up, sat in the backlog as CLOSE-WAIT sockets until the loop came round; a rapid-reconnect burst reproduced 65 leaked sockets and a full backlog, after which the server accepted nothing. After each session the dispatcher now drains and drops what queued up during it, bounded to 32 attempts per listener, and logs the count; 60 near-simultaneous attempts leave zero CLOSE-WAIT sockets. Mutter session Stop failures, previously discarded, are logged at warn so a leaking session is visible rather than invisible.
- **Video recovers from a client that stops acknowledging frames instead of freezing until disconnect.** When a client stopped acknowledging EGFX frames while frames were outstanding, whether from a decoder stall under sustained motion or a single dropped ack, the flow controller's unacked count never drained, so it held the encoder throttled indefinitely and the picture froze for the rest of the session; the configured `egfx.frame_ack_timeout` never fired because nothing consulted it. The controller now checks the age of the oldest unacked frame every pass, and once it exceeds the timeout (default 5000 ms, unchanged) drops the outstanding frames, resets throttling so the encoder resumes, and forces an IDR so the client's decoder resynchronises. A new `VideoAckStalled` health event marks video degraded with the stall duration and `VideoFrameResumed` clears it.
- **Linux-to-Windows clipboard on GNOME no longer dies after the client's first copy, and the client's own copies are served back correctly.** Announcing the remote's formats makes the server the selection owner, and Mutter refuses to let an owner read its own selection back ("Tried to read own selection"); ownership persists until a local application copies, so every paste for the rest of the session failed. The server now tracks that ownership and answers those requests from its cached copy of exactly what the remote gave it, clearing the flag only once a Linux-side announcement is judged a genuine local copy, because Mutter echoes the server's own SetSelection within a millisecond. Two gaps in the same mechanism were closed during the release pass: the plain-text eager-fetch path used with the data-control providers never wrote the cache, so on Budgie an immediate read-back after a copy always missed; and the request path consulted the cache only while the ownership flag read true, which has its own races, so a paste that arrived alongside an ownership change hit Mutter's refusal on Arch and Fedora GNOME. The cache is now checked first for any format it holds, since it only ever contains this session's own RDP copies. Rapid copies were also being collapsed (copying "a", "b" then "c" left the Linux side serving "b") because a repeated format list was read as an echo by a loop check that could never have caught a real loop; every FormatList from the client is now honoured, while the echo-protection window in the other direction is untouched. On Mutter, a client's disconnect could race the next client's connect 6 ms later, so releasing the old session tore down the stream the new one had just built; establish and release now share a lifecycle lock.
- **Mouse button presses land where the client pressed, and middle-button, horizontal wheel and side buttons are decoded correctly.** IronRDP's mouse button events carried no position, so a press with no preceding move, which is exactly what a touch tap from a tablet client looks like, was injected at whatever stale position the last real move left behind. Button events now carry their own position (fixed upstream in IronRDP and inherited by the pin), and the same conversion layer had never checked the middle-button or horizontal-wheel flags and mapped the X1 and X2 side buttons to left and right. A button event now repositions the pointer before the click, horizontal scroll is injected as a discrete axis event, X1 and X2 map to `BTN_SIDE` and `BTN_EXTRA`, and relative-mode clients (whose button PDUs report the accumulated position a relative delta was applied at) also reposition before the click rather than clicking wherever the compositor's pointer happened to be. Any mouse event variant the handler does not know is logged and ignored rather than failing.
- **Input on GNOME no longer dies in an EIS reconnect storm when one device is slow to appear.** On the Mutter Direct EIS path, the injection macro treated every failure as a dead socket, including the benign case where one device type had not yet appeared in the compositor's device-setup burst. Its answer was a full reconnect, which discards every device rather than only the missing one, so with a real user driving mouse and keyboard together the next event had a good chance of racing the fresh burst and failing the same way: a self-amplifying storm that left input dead for the rest of the session, reproduced on RHEL 10 with 93 full reconnects in eight minutes. Device-readiness failures now carry their own error type and the macro waits up to two seconds for that one device before falling back to a full reconnect; any other error still reconnects immediately. Confirmed fixed on the same VM.
- **EIS input reliability.** Frame timestamps now use CLOCK_MONOTONIC, the clock libei specifies, instead of wall-clock time that can jump backwards on an NTP step. `ei_device.ready()` is sent for v3 devices (libei 1.6 and later), without which every injected event is discarded silently; it had worked only because every compositor tested so far negotiated v2. The absolute-pointer offset now comes from the captured stream's position rather than a region heuristic that matched KDE's layout but misplaced the cursor on single-output desktops and wlroots multi-output layouts. EIS device setup drains on a deterministic `sync()` barrier instead of a 500 ms quiet-timeout heuristic that could cut a slow compositor off mid-burst and proceed with zero devices, the suspected cause of a GNOME 46 zero-events failure, with a 3 s failsafe that warns. Button and scroll events from one 10 ms input batch now reach the compositor as a single EIS frame rather than one frame per event. A session also reports which pointer backend it settled on (`wlr-virtual-pointer`, `uinput` or `none`) through an informational `InputBackendSelected` health event, the `/dev/uinput` fallback now tells a missing kernel module apart from a permissions problem, and Mutter Direct's D-Bus fallback path compiles again without the `libei` feature.
- **libei video persistence on KDE (#51), and libei sessions on newer KDE no longer drop to view-only.** libei previously acquired video through a second standalone Portal ScreenCast session that hardcoded no persistence, so the screen-sharing grant re-prompted on every start on KDE, and on an unattended host `Start()` blocked indefinitely on a dialog nobody would click. Video now runs on the strategy's own RemoteDesktop session: one session, one dialog, and video persists under the same restore token as input; the input-plus-video coupling is a portal constraint, not a design choice. A redundant persist mode on the attached ScreenCast, which xdg-desktop-portal-kde 6.6.3 tolerated, is rejected outright by 6.6.4 ("Remote desktop sessions cannot persist"), which failed the whole strategy and left the session view-only with no input; persistence is now set once at the RemoteDesktop level and the attached ScreenCast inherits it. The strategy also logs what the portal `Start()` call is waiting on, since without a restore token it blocks on a permission dialog before the RDP listener binds.
- **Hyper-V Enhanced Session Mode connectivity (#52).** The vsock transport added in 1.4.4 could not accept a real Enhanced Session (VMConnect) client, which speaks plaintext Standard RDP Security over the hypervisor-isolated vsock transport and never performs a TLS handshake, so the TLS acceptor received raw RDP bytes and failed with "received corrupt message of type InvalidContentType". A new `security_mode = "rdp"` (alias `"none"`) advertises `PROTOCOL_RDP` with no TLS upgrade, and the startup security label names the mode. Because security is global to the one server, plaintext is opt-in and never auto-selected; the deployment layer warns at startup when it coincides with a TCP listener bound to a routable address, and conversely when a vsock listener is active without it. The Hyper-V use case still needs the `vsock` Cargo feature from 1.4.4.
- **Stale pixels after a resolution change on the DMA-BUF capture path (lamco-pipewire 0.6.12).** The capture crate's DMA-BUF mmap cache is keyed by file descriptor and had no per-buffer eviction. An mmap outlives the descriptor that created it and the kernel reuses low descriptor numbers, so once PipeWire destroyed a buffer generation, which it does on every format renegotiation, a descriptor number from the new generation could hit the old cache entry and be served the previous generation's pixels at the previous generation's size. Nothing failed when this happened. A client-initiated resize is the ordinary way to reach it. The capture crate now unmaps those entries on PipeWire's `remove_buffer` notification and rejects a cached mapping too small for the read being asked of it, and warns, rate-limited, when it has to take a CPU copy of a block the producer did not mark mappable, which is how a mapped GPU buffer reads as zeros without any call failing.
- **Corrupted frames are dropped, and a dead Mutter session is no longer reused.** The display loop encoded frames the producer had flagged corrupted, whose pixels and damage metadata are both untrustworthy, so encoding one put garbage on the wire; such frames are now dropped and the ordinary frame-gap handling covers the rest. Mutter Direct reused a session flagged valid without asking the compositor whether it still existed; no Closed signal arrives when the compositor's bus name vanishes outright (a shell still settling at startup, or a shell restart), so video came back on a fresh stream while input went to the dead one: picture, no keyboard. The reuse path now reads the session's `SessionId` property as a liveness check and re-establishes when that fails. A `ConnectToEIS` failure now reports `EisStreamEnded` to health instead of leaving it blind to an input channel that never came up, and after a Mutter session is torn down, queued input batches are discarded in one shot rather than refused one event at a time (#69).
- **HTML pasted from Windows on the request-driven clipboard path is decoded as UTF-8.** The path that answers a provider's on-demand request (Portal Clipboard, Mutter and wl-clipboard providers alike) treated `text/html` the same as `text/plain`, decoding it as UTF-16LE. CF_HTML is UTF-8 with an ASCII offset header, so every HTML paste through that path arrived as mojibake. It now goes through the same CF_HTML converter the data-control path uses, with line-ending sanitization for Linux.
- **One-pixel-thin screen updates are no longer discarded.** EGFX damage rectangles use inclusive right and bottom coordinates, so a region one pixel tall or wide collapsed to a degenerate rect after conversion, which the sender dropped to avoid a rectangle FreeRDP and mstsc reject with ERROR_INVALID_DATA. That discarded real updates: scrolling text rows, progress-bar lines and subtitle strips stayed stale on the client. The rectangle is now expanded by one pixel toward the display interior instead; only a strip on the very last row or column, which has nowhere to expand, is still dropped.
- **Full-frame AVC420 regions now declare the 16-aligned encoded size.** The H.264 bitstream is always padded to a multiple of 16, so at 1920x1080 the bitstream was 1920x1088 while the declared region covered only 1920x1080, which MS-RDPEGFX forbids and strict clients may reject or black-screen. Every initial connection and every periodic IDR refresh on a non-16-aligned resolution now declares the padded area.
- **Capture requests on wlroots-family compositors are paced to the configured frame rate.** On the portal-generic path, the wlr-screencopy and ext-image-copy-capture request loop re-requested the next frame the instant the previous one landed. Compositors that throttle capture to their own repaint cycle hid this, but wayfire services requests as fast as asked, so it did real render-and-copy work for frames the downstream channel had no room for; up to a 43 percent drop rate was observed on a three-core wayfire VM. The higher of `video.target_fps` and `performance.adaptive_fps.max_fps` now bounds the capture request rate (xdg-desktop-portal-generic 0.6).
- **Log file writes no longer stall capture and dispatch on a slow disk.** The file logging layer wrote synchronously from whichever thread emitted the event, so the kernel's periodic dirty-page writeback blocked the next thread to write, freezing the dispatch loop and the PipeWire capture thread together for up to 375 ms at a time at trace level. File output now goes through a non-blocking writer with a dedicated I/O thread, flushed on exit. Console-only logging is unchanged.
- **Startup names the real reason VA-API hardware encoding was not detected.** The probe shells out to `vainfo` for each render node, and when `vainfo` was not installed the spawn error read "vainfo failed for /dev/dri/renderD128: No such file", which looks like a missing device. The probe now emits one categorised line: `vainfo` (libva-utils) not installed, a VA driver present that exposes no H.264 encode entrypoint (with the Fedora `mesa-va-drivers-freeworld` hint), or no GPU render node at all; a successful detection is logged at info.
- **Jay and xfwl4 get their own compositor profiles instead of a shared Smithay guess.** The shared profile undersold Jay (omitting the `ext-image-copy-capture-v1`, virtual-keyboard and virtual-pointer protocols that the embedded portal-generic backend already treats as first-class) and oversold xfwl4 (claiming a clipboard protocol its 4.21.1 preview does not have). Each now gets its own profile, and the generic profile remains for unrecognized Smithay compositors. The niri profile no longer claims RemoteDesktop support via portal-gnome.
- **COSMIC resolves `input.input_protocol = "auto"` to libei (#65).** Today COSMIC is driven by the portal-generic branch with uinput pointer injection, selected before the preference is consulted, so nothing changes on current releases. But that branch is gated on the portal not supporting RemoteDesktop, and the day the COSMIC portal ships it, every remaining strategy is gated on the libei preference, so COSMIC would have dropped silently to view-only. COSMIC exposes no wlr-virtual-pointer and will not gain one, so EIS is the only portal-mediated input path it can get.
- **Capture health no longer reports a failure when nobody is connected.** The zero-frame detector opened a ten second window when a client connected and nothing closed it when that client left, so a client disconnecting before the first frame left the window running against a connection that no longer existed. Ten seconds later the server reported that capture had never delivered frames and drove session health to failed, with nobody watching. An idle server receiving no frames is damage-driven capture working as designed.
- **Session and clipboard robustness.** The EGFX client `queue_depth` is clamped to a plausible maximum before it feeds flow control and telemetry, and the example config's `egfx.max_frames_in_flight` is corrected from 4 to the code default of 3 (#60); stale FUSE paths from a previous server instance are ignored during Linux-to-Windows file resolution, so the client no longer sees a file it cannot fetch (#58); and the "Unknown format ID 0" clipboard warning that some KDE clients trigger is now debug-level (#59). A failed clipboard read logged a full ERROR per retry, and clients retry in bursts (64 requests about 10 ms apart on GNOME 50.4); identical failures inside a five-second window now collapse to debug with a running count. Mutter clipboard errors keep their D-Bus cause instead of reading "Failed to call SelectionRead" with the reason discarded. An idle Mutter session close after a client left is logged as a warning rather than an error, and a client that closes its socket without a Disconnect PDU (scripted clients, and a TLS peer that vanishes without close_notify) is logged at INFO rather than ERROR, with the disconnect line now walking the error's source chain so transport failures carry the detail that identifies them. D-Bus `ReloadConfig` no longer claims success when nothing was reloaded; it reports that hot reload is unavailable and the saved config takes effect on the next connection. The accept dispatcher labels desktop sessions `desktop` rather than `wlr-direct` whatever strategy is in use.
- **Accurate HDR diagnostic.** The color-space service no longer advertises best-effort HDR merely because `wp-color-management` is present; it reports HDR as unavailable with an accurate note, since the server encodes 8-bit SDR (the opt-in tone-mapping under Added is a separate path).
- **Builds against CUDA 13.3 (#56).** cudarc moves to 0.19.9, which knows the 13.3 toolkit; the NVENC path previously failed to compile with "Unsupported cuda toolkit version: 13.3".
- **Korean keyboards no longer break every Windows client (#68).** The IronRDP pin now accepts keyboard type 8 (Korean) in the client core data; before, the connection failed during finalize with "invalid keyboardType" whenever the client reported a Korean keyboard.

### Packaging

- **Minimum Rust is 1.94, and the RHEL 10 family stays at 1.4.4.** All packaging build dependencies now declare `rust >= 1.94` and `cargo >= 1.94`. RHEL 10 and AlmaLinux 10 ship rust-toolset 1.92, so RPM Fusion `el10` and OBS `AlmaLinux_10` do not build this release and their 1.4.4 packages stay in place until a RHEL 10 point release carries Rust 1.94.
- **libpipewire 0.3.62 or newer is required** at build and run time by lamco-pipewire 0.6.x, up from 0.3.33. The declared minimum for `openh264` and `openh264-sys2` is 0.9.8. IronRDP git dependencies now reference `lamco-admin/IronRDP` at upstream master `fb0c0413`, and no `[patch.crates-io]` path overrides remain; vendored source tarballs must be regenerated.
- **The systemd user unit is now `app-io.lamco.rdp-server.service`, so the portal sees a real app id (#66).** xdg-desktop-portal derives an unsandboxed process's app id from its user unit, but only for a unit whose name starts with `app-`; ours did not, so every native install presented the empty string, and portal restore-token scoping keys on that id. The unit is renamed across the native channels with `Alias=lamco-rdp-server.service` so existing `systemctl` invocations keep working, and `SystemdService=` on the D-Bus activation file. Debian's postinst, a new AUR `.install`, and `%posttrans` on both RPM specs migrate the enabled state for users logged in at upgrade time; users not logged in must re-enable by hand or the service silently stops autostarting. Snap and Flatpak are unaffected.
- **Packages enable FUSE `user_allow_other` so pasted files are readable by the file manager.** Clipboard file transfer mounts a FUSE filesystem with `allow_other`, which the kernel only permits when `user_allow_other` is set in `/etc/fuse.conf`, a root-only edit an unprivileged user service cannot make for itself. The Debian postinst and both RPM `%post` steps append it idempotently when absent, and leave it in place on removal. `fuse3` is now a hard dependency on Debian and RPM.
- **Packages recommend the `vainfo` tool the VA-API probe depends on.** Without it an install never detected VA-API and silently fell back to software encoding. Debian Recommends `vainfo`; the OBS and RPM Fusion specs Recommend `libva-utils`.
- **VA-API hardware encoding and the libopus backend on Flatpak, Snap and AUR.** The three manifests were still on the software-only `h264` tier and were missing `opus-libopus`, which is now required explicitly by any build that passes `--no-default-features`. Snap stages its own VA-API driver packages since strict confinement cannot use host drivers; AUR moves `libva` from optdepends to depends. AUR also now builds the portal-generic strategy, which it had never picked up as the default feature set grew; without it, niri fell through to a standalone Portal ScreenCast session whose linear-only DMA-BUF offer NVIDIA's tiled-only producer cannot satisfy, giving a black screen, the path both #64 reporters hit.
- **RPM Fusion, Snap and Flatpak build fixes.** RPM Fusion builds no longer run out of memory: Fedora's `%build` exports codegen flags that override the Cargo profile, so the roughly 900-crate GUI binary was SIGKILLed on Koji builders, always on ppc64le; the spec now uses line-tables debuginfo on every architecture and on ppc64le drops debuginfo, splits codegen, and turns LTO off, and EL and ppc64le builds ship no debuginfo or debugsource subpackage since line-tables debuginfo yields an empty source list EL treats as fatal. Snap gains an arm64 platform built on Launchpad through remote-build, with thin LTO and four codegen units to fit the workers' memory. The Flatpak manifest pinned the checksum of the first 1.4.4 tarball cut rather than the re-cut carrying the aarch64 fix, so building from the manifest failed; it now pins the published SHA.

## [1.4.4] - 2026-07-04



### Added

**Unified multi-transport accept layer.** A `Listener` trait and `AcceptDispatcher` abstract protocol and transport binding behind a uniform interface.

- **AF_VSOCK transport** for Hyper-V Enhanced Session Mode (closes #52). Tri-state config (`auto`, `enabled`, `disabled`) with Hyper-V DMI auto-detection. Activated via the `vsock` Cargo feature.
- **WebSocket and RDCleanPath transport** for browser and WASM clients, removing the separate ws-rdp-proxy from production deployments. Activated via the `websocket` Cargo feature. This transport ships experimental in 1.4.4 (not yet exercised end to end against the WASM client).
- **LISTEN_FDS multi-fd socket activation:** systemd can pass TCP, Unix, vsock, and WebSocket file descriptors together to one binary; descriptors are dispatched by socket name with positional fallback.

**Vulkan Video encoder.** Cross-vendor H.264 encoding via `VK_KHR_video_encode_h264`, working on NVIDIA, Intel, and AMD GPUs with Vulkan Video driver support. Activated via the `vulkan-video` Cargo feature, inside the `hardware-encoding` umbrella alongside VA-API and NVENC.

**HTTP metrics server.** Prometheus `/metrics` and JSON `/health` endpoints on a lightweight tiny-http server. Activated via the `metrics-server` Cargo feature.

**Session health sensor framework.**

- A `HealthSensor` trait with concrete sensors for PipeWire, Portal, Mutter, EGFX, and the active encoder backend.
- A `SensorRegistry` for per-session ownership of active sensors, plus a snapshot collector for periodic state capture.
- Closed-loop signaling: damage detection feeds encoding decisions, and compositor-crash detection cascades through the session lifecycle. MutterSensor and wlr-direct liveness probes, a portal health bridge, and input and clipboard health events all feed the same channel.
- The GUI Status and Performance tabs surface health output, along with live damage-source, FPS, and activity telemetry, for real-time observability.

**Linux-to-Windows clipboard file copy** on native installs, via `initiate_file_copy` with a live RDP sender wired into the FUSE read handler.

**Unicode keyboard input.** XKB keysym mapping for non-ASCII characters.

**COSMIC pointer injection** via `/dev/uinput` as an interim path while the COSMIC input portal matures.

**PAM environment self-check.** At startup the server reads the kernel `no_new_privs` bit from `/proc/self/status`; when it is set, PAM authentication is advertised as unavailable (the sgid-shadow `unix_chkpwd` helper cannot elevate, so every login would fail) and the server falls back loudly to the recommended auth method.

**OpenH264 licensing surface.** A `--licenses` flag prints the third-party license notices, reproducing Cisco's OpenH264 binary license in full. The license text also ships in the package, and in the Flatpak under `/app/share/licenses`. Cisco's attribution now appears in the EGFX codec settings, where H.264 is configured.

### Changed

- **Session lifecycle is now per-connection on GNOME/Mutter.** A `SessionLifecyclePolicy` abstraction (`Persistent` versus `PerConnection`) replaces the single long-lived RemoteDesktop and ScreenCast session. Mutter Direct now creates a fresh, dialog-free session on each connect and releases it on disconnect, so the server serves many sequential RDP sessions without a restart. Previously Mutter's idle timeout reaped the one session about eight seconds after a client left, with no rebuild path.
- **License: BUSL-1.1 revision.** The Licensor is now Lamco Development LLC following LLC formation. The Additional Use Grant is a single conditional grant with four qualifying classes (non-profit, single server instance, non-commercial education or research, and Community Edition), and the Change Date is 2029-06-01, on which this version converts to Apache-2.0.
- **lamco-pipewire de-bundled to crates.io 0.4.4** (was a bundled vendored copy); 0.4.4 carries the DMA-BUF negotiation fix for the zero-data root cause. `xdg-desktop-portal-generic` likewise de-bundled to crates.io 0.4.0.
- **MSRV is 1.89** (was 1.88), on Rust edition 2024.
- **IronRDP fork relocated** from a personal account to the organization-owned `lamco-admin/IronRDP`, and curated-rebased onto upstream master. The accept path migrated to `run_connection_with(stream, TransportTls::AlreadyDone)`, and `RdpsndServerHandler` split into `choose_format` plus `start` to match the rebased fork.
- **Dependency upgrades:** ashpd 0.13.7 (portal notification, background, and secret features), cudarc 0.19 for NVENC, vk-video 0.3.1 (encoder construction adapted to the new API), and the pipewire stack advanced accordingly.
- **ZGFX compression default remains `never`.** An interim change to `always` was reverted: the LZ77 variant degrades to O(N squared) on already-compressed H.264 payloads and stalls the EGFX pipeline on large IDR frames.
- **EGFX gate timer** is now per-connection (was per-server-uptime, which broke multi-connection scenarios), with a gate timeout for clients that never open a DVC channel.
- **libei is the default input** protocol, with touch and relative-pointer support.
- **VA-API hardened:** reference-frame management, rate control, triple-buffered output, and SIMD NV12 conversion.
- **`gui` is now a default Cargo feature.** A plain `cargo build --release` produces both `lamco-rdp-server` and `lamco-rdp-server-gui`; packaging that already opted into `gui` (Debian, RPM Fusion, OBS, Flatpak) is unchanged. Headless, server-only builds must now pass `--no-default-features` and re-enable what they need.
- **OpenH264 on Flatpak reflects the freedesktop extension retirement.** The `org.freedesktop.Platform.openh264` extension is retired and absent on the 25.08 runtime, and `codecs-extra` (x264/ffmpeg) is not a patent-covered substitute. Software H.264 uses Cisco's binary, which the user installs separately per Cisco's license; the app does not bundle or auto-download it, and the not-found guidance now points to hardware encoding, a native package, or Cisco's release list rather than the retired extension.

### Fixed

- **PAM was unusable on the hardened system service.** The system unit's seccomp options imply `NoNewPrivileges`, which the startup self-check read as "PAM unavailable", silently downgrading `auth_method=pam` to unauthenticated in exactly the multi-user case where PAM matters. The system unit now joins the `shadow` group so `pam_unix` reads `/etc/shadow` directly (no sgid `unix_chkpwd` helper), keeping the full seccomp hardening, and the self-check recognizes the direct-read path.
- **Packaged systemd units SIGSYS-killed the server at startup and made PAM authentication impossible.** Both units dropped `NoNewPrivileges=yes` and the `SystemCallFilter=~@privileged @resources` deny: libpipewire's realtime scheduling setup (`sched_setscheduler`, in `@resources`) crashed the server during PipeWire init, the `@privileged` deny killed pam_unix's in-process `setuid`, and `NoNewPrivileges` blocked the sgid-shadow `unix_chkpwd` helper and the setuid `fusermount3` from elevating, so every PAM login failed. The `@system-service` allowlist, `ProtectSystem=strict`, and `RestrictRealtime=yes` remain in place.
- **GNOME served only one RDP session before needing a restart.** Root-caused to the persistent-session model colliding with Mutter's idle-timeout reaping, and fixed by the per-connection lifecycle rework (see Changed) plus its follow-on races: capture-node rebinding is now keyed on session re-establishment rather than PipeWire node-id equality (a reused node id could bind a dead stream and freeze video); the pipeline no longer pauses on unserved or probe disconnects; EGFX shared handler state resets on each new connection; and Mutter clipboard signal listeners re-subscribe after re-establishment.
- **GNOME 49 input** stopped working until a lazy Mutter EIS lifecycle with a correct keep-alive connection was added (closes #45). The EIS capability bind mask is now accumulated from advertised `Seat::Capability` events instead of a blanket union.
- **KDE Windows-to-Linux clipboard file transfer** was broken because Klipper re-announced a file URI as `text/plain` and the cooperation handler forwarded that re-announcement, discarding the portal's block decision; `SendInitiateCopy` is now gated on the portal sync decision. The persistent clipboard monitor also binds `ext-data-control-v1` (which KWin exposes, not `wlr-data-control-v1`), and Klipper empty-selection clearing is gated to KDE.
- **sway and wlroots color skew** (blue rendered as brown): the portal-generic direct-frame bridge defaulted every frame to BGRx, but sway delivers `Xbgr8888` (RGBx byte order) via wlr-screencopy. The bridge now honors the `wl_shm` capture format and swaps the R and B channels in place.
- **COSMIC delivered zero frames** compared with 1.4.2; capture is now routed to the portal-generic embedded strategy via a capture-protocol gate.
- **WebSocket and RDCleanPath listener could drop a connection mid-handshake** when another transport won the shared accept race. The handshake now runs in a background task off the cancellable accept path.
- **SIMD damage detection** corrected on aarch64 (NEON) and AVX2; the AVX2 kernel is now runtime-dispatched (`is_x86_feature_detected!`) so stock baseline-x86_64 packages use it instead of silently falling back to scalar.
- **GUI fixes:** 38 text-input fields that silently discarded typed text now write back to the fields iced renders from; notification messages render; file dialogs degrade gracefully when no FileChooser portal is present; startup skips the wgpu hardware probe on virtual GPUs; `LAMCO_GUI_SOFTWARE` is honored before the GPU probe; "Stop Server" now stops a D-Bus-connected server; and log-directory writability is validated with pre-init failures classified correctly.
- **GUI failed to detect externally-started servers.** The headless server now writes its PID to `$XDG_RUNTIME_DIR/lamco-rdp-server.pid` (the path the GUI's `check_pid_file()` has always expected) at startup and removes it on shutdown, so a server started via systemd, SSH, or any other launcher is now visible to the GUI.
- **TLS material now self-heals** at startup, after logging init, and Snap sandboxing is detected, fixing a confusing headless-start failure after a user config was removed.
- **Health monitoring** no longer flags an idle static desktop as a video stall (health is driven by authoritative stream-state events, not frame timing), reports an idle capture stream as healthy between clients, and gates the EGFX channel-closed warning on an active client.
- **EGFX:** V8 client support and a handler-state race (#4); uncompressed fallback, buffer-tier selection, and virgl flip; `gfx_server_handle` preserved in `updates()` with retry under contention; `egfx_needs_init` reset on reconnection; OpenH264 `CONSTANT_ID` corrected from 1 to 0; SPS/PPS prepending removed on P-frames; and degenerate metablock rects rejected so strict RDP clients no longer disconnect.
- **Clipboard:** Mutter D-Bus `as` (array of strings) MIME parsing, double-request caching, poll-based FD reads, and FD close after `selection_write_done`; FUSE access/getxattr/listxattr operations implemented; all pending serials answered in Windows-to-Linux file paste; stale-format and idempotent-disconnect edge cases; and `file://` URIs percent-encoded with three duplicate implementations de-duplicated.
- **EIS:** pointer-absolute device separation, a RefCell panic, event timeouts, deferred activation, `start_emulating`, the DMA-BUF-to-MemFd fallback on virtual GPUs, a keycode offset, and capture-device regions for coordinate mapping.
- **Portal input injection** recovers when the ScreenCast stream pauses (#30); virtual GPUs are detected and forced to MemFd over DMA-BUF, which was returning zero data (#43, #47).
- **Protocol and compatibility:** IPv6 dual-stack listen; FreeRDP 3.x TLS negotiation (#40); `auth_method=none` no longer rejects clients that send credentials (#35); FUSE clipboard stale-mount cleanup on restart (#46); Hyper-V Enhanced Session Mode via AF_VSOCK (#52); and `cliprdr` file transfer aligned with the new auto Lock/Unlock contract.

### Security

- **Startup exposure warning** when `auth_method=none` is combined with a non-loopback `listen_addr`, i.e. an unauthenticated RDP listener reachable on the network. The Portal still gates screen capture interactively, so this warns rather than refuses.
- `unsafe_code` lints migrated to `#[expect(reason = "...")]` with documented justification.
- Eliminated undefined behavior in `server_process`.

---

## [1.4.2] - 2026-03-10

### Added

**DirectChannel Capture and Protocol Routing** — new capture topology option for direct channel deployments.

**PAM Authentication**

- PAM auth method with rate limiting.
- PAM service configuration files for distribution packaging.
- Auto-disabled in Flatpak sandbox.

**Config Loading Overhaul**

- figment-based config loading with `--generate-config` flag.

**Compositor-Aware Input Protocol Auto-Detection** — picks libei vs wlr based on detected compositor.

**PTS-Based Frame Timing** in display pipeline.

**libei Default Input** — touch and relative-pointer support; extracted `eis_common` module.

**VA-API Hardening**

- Reference frame management, rate control, triple-buffered output, SIMD NV12 conversion.

**Video Frame Stall Detection** in the health subsystem.

**EGFX Improvements**

- Gate timeout for clients that don't open a DVC channel.
- Per-connection gate timer (was per-server-uptime).
- Bitmap fallback for V8 EGFX clients without AVC support.

**Clipboard Eager-Fetch (Option D Hybrid)** for data-control providers.

### Changed

- **Dependency upgrades**: zbus 5, pipewire 0.9, lamco-pipewire 0.3 (bundled with DMA-BUF zero-data detection), rcgen 0.14 (with x509-parser and zeroize), xkbcommon 0.9, criterion 0.8, rfd 0.17, sysinfo 0.38.
- **xdg-desktop-portal-generic 0.2.0** support.
- **Removed** mockall dependency.
- **Audio**: PCM 44100Hz fallback for broader client compatibility.

### Fixed

- **#34** — EGFX display pipeline drops all frames for V8 clients (bitmap fallback added).
- **#36** — Server 100% CPU at idle from spin loops (sleep added to bare-continue paths).
- **#37** — Server silently fails to capture when `WAYLAND_DISPLAY` unset (warning added).
- **#39** — FUSE clipboard mount failure message improved with common causes.
- **PortalGeneric** Drop panic.
- **BitmapConverter** resets on client reconnection.
- **`egfx_needs_init`** cleared for all clients, not just AVC.
- **Standalone ScreenCast acquisition** extended to libei strategy.
- **Mutter clipboard**: `SelectionOwnerChanged` tuple-wrapped MIME parsing; prevent empty `FormatList` from stealing Wayland clipboard ownership; skip duplicate `EnableClipboard`; provide eager-fetched data under both bare and charset MIME keys.
- **Display**: defer resize to actual PipeWire negotiated resolution; ignore resize in direct channel mode.
- **Resize degradation**, audio teardown race, systemd sandbox interaction.
- **`auth_method=none`** path: pass `None` credentials.
- **Accept loop** exits only when Portal session is destroyed.
- **Clipboard manager and portal backend detection** improvements.
- **Unicode keyboard events** mapped to evdev keycodes (Bug-O foundation).

---

## [1.4.1] - 2026-03-03

### Changed

- Packaging maintenance release. Distribution channel fixes: cros-libva quilt patch refresh, systemd hardening, and libfuse3 runtime dependency. No application code changes from 1.4.0.

---

## [1.4.0] - 2026-02-24

### Added

**Session Health Monitoring**
- Real-time health monitor tracking PipeWire stream state, Portal session validity, and EIS input streams
- D-Bus signal relay on `io.lamco.rdp_server.Health` for external monitoring tools
- Health states: Healthy, Degraded (with reasons), Failed
- Compositor crash detection and automatic recovery transitions
- SubsystemNotAvailable state for absent subsystems

**Clipboard Provider Architecture**
- ext-data-control-v1 and wlr-data-control-v1 as first-class clipboard backends
- WlClipboardProvider for wlroots compositors (tested on Hyprland via AUR)
- Persistent data-control monitor with text MIME aliases
- Automatic upgrade from Portal clipboard to data-control when detected in native mode
- portal-generic strategy with clipboard wiring for wlr-direct sessions

**View-Only Mode**
- ScreenCast-only strategy for monitoring without input injection
- `--view-only` flag or GUI toggle
- Health reporter integration for ScreenCastOnly sessions

**OpenH264 Dynamic Loading**
- Runtime loading of Cisco's pre-built OpenH264 binary (patent-compliant)
- Dual ABI support: ABI 7 (OpenH264 2.3.x) and ABI 8 (OpenH264 2.5.x)
- Graceful degradation when no codec found (skip EGFX surface creation)

**Community Edition**
- Flatpak and Snap distributions designated as Community Edition (free to use)
- Full sandbox philosophy: Portal-only APIs, no escape hatches
- Snap build with GUI and libei features

**D-Bus Management Interface**
- `session_type` property exposed via D-Bus
- Stopped status emitted on shutdown

### Changed

- MSRV raised to 1.88 (iced 0.14, edition 2024 features)
- SIGTERM handler for graceful shutdown alongside existing SIGINT
- wlr-direct pointer coordinate handling improved
- Cursor mode selection: best available mode for wlr-direct ScreenCast
- Real Wayland global enumeration with strategy fallback
- Portal session validity guards on clipboard and input paths

### Fixed

- AVC444 aux stream SPS/PPS no longer stripped (fixes chroma rendering)
- Health reporter ordering corrected (SessionInvalidated cascade)
- MutterDirect closed listeners no longer capture prematurely
- Portal session invalidity correctly propagates to clipboard subsystem
- 324 clippy warnings resolved across codebase
- 10 test-build warnings resolved
- Compiler warnings in wlr-direct and selector modules suppressed

---

## [1.3.1] - 2026-02-13

### Changed

- Flathub packaging: desktop file, MetaInfo, and icons ship with source tarball
- Clippy pedantic linting pass (deny-level pedantic warnings)
- iced 0.14 downgraded to 0.13 for OBS distro Rust compatibility
- Codebase reformatted with new rustfmt and editorconfig configuration
- Portal protocol compliance audit and roadmap documented
- OBS build procedure and dependency version constraints documented

---

## [1.3.0] - 2026-02-07

### Added

- KDE Klipper clipboard cooperation mode via direct D-Bus integration
- Session factory with automatic platform quirk detection
- KDE Portal Clipboard threading bug detection (Bug 515465, versions 6.3.90-6.5.5)
- Async task shutdown for clipboard processor and event streams
- Portal session and clipboard cleanup on disconnect

### Fixed

- EGFX black screen on reconnection (damage detection state not reset)
- Clipboard actually disabled on KDE when quirk detected (was being ignored)
- Clipboard cleared on reconnect, not just shutdown
- Input handler state reset on client reconnection
- Graceful log file creation fallback for sandboxed environments
- Explicit PipeWire shutdown for clean session teardown
- Rdp server run() raced against shutdown broadcast to prevent Quit event consumption

### Changed

- GUI reorganized with wired settings and server detach mode
- Clipboard naming standardized (Manager to Orchestrator)
- Module headers added with execution path documentation

---

## [1.2.2] - 2026-01-21

### Added

- D-Bus management interface for GUI-server IPC
- GUI D-Bus client for server management
- Authentication services in service registry
- Dynamic auth methods from service registry in GUI
- Flatpak support in GUI with multi-monitor tab
- SessionFactory pattern with compositor-specific session creation
- Portal clipboard working in Flatpak on GNOME 46

### Fixed

- GUI startup on systems without GPU passthrough (software rendering fallback)
- PAM auth auto-disabled in Flatpak sandbox environment
- Clipboard manager passed to Portal session creation
- App ID corrected to io.lamco.rdp-server for Flatpak

### Changed

- lamco-portal moved to published crate (v0.3.1) from bundled dependency

---

## [1.0.0] - 2026-01-19

### Added

**Full-Featured Configuration GUI**
- Professional dark theme with Lamco branding
- 10-tab interface covering all 85+ configuration parameters:
  - Server: Listen address, connections, timeouts, XDG portals
  - Security: TLS certificates, authentication, NLA
  - Video: Codec selection, FPS, quality, latency modes
  - Input: Keyboard layout, mouse behavior, touch support
  - Clipboard: Synchronization, rate limiting, MIME filtering
  - Logging: Log levels, output destinations, rotation
  - Performance: Buffer sizes, threading, damage detection
  - EGFX: H.264 encoding, IDR keyframes, chroma subsampling
  - Advanced: Service registry, experimental features
  - Status: Server control, live logs, system info
- TLS certificate generation wizard
- Server process management (start/stop/restart from GUI)
- Live log viewer with filtering
- Real-time configuration validation
- Import/Export configuration files
- Hardware detection and capability display

**GUI Framework**
- Built with iced 0.14 (pure Rust, cross-platform)
- Optional feature (`--features gui`) - server works without GUI
- Separate binary: `lamco-rdp-server-gui`
- Professional enterprise aesthetic (dark theme like Grafana/DataDog)

### Changed

- Version bump to 1.0.0 (stable release)

### Upgrade Notes

To run the GUI:
```bash
# Build with GUI feature
cargo build --release --features gui

# Run GUI
./target/release/lamco-rdp-server-gui
```

Or via Flatpak (when available):
```bash
flatpak run io.lamco.rdp-server-gui
```

---

## [0.9.0] - 2026-01-18

### Added

**Multi-Strategy Session Persistence**
- Mutter Direct API strategy (GNOME, zero dialogs)
- wlr-direct strategy (wlroots native protocols, zero dialogs)
- Portal + libei/EIS strategy (Flatpak-compatible wlroots)
- Portal + Restore Tokens strategy (universal, Portal v4+)
- Basic Portal fallback strategy
- Automatic strategy selection based on compositor detection
- Encrypted credential storage (Secret Service, TPM 2.0, encrypted file)

**Service Advertisement Registry**
- 18 advertised services with 4-level guarantees (Guaranteed, BestEffort, Degraded, Unavailable)
- Runtime feature detection and translation (Wayland capabilities → RDP features)
- Compositor-specific profiles (GNOME, KDE, wlroots, COSMIC)
- Service-based decision making for codec selection, FPS tuning, cursor mode

**Video & Graphics**
- H.264 video encoding via EGFX graphics pipeline
- AVC420 (4:2:0 chroma) and AVC444 (4:4:4 chroma) codec support
- Hardware-accelerated encoding (VA-API for Intel/AMD, NVENC for NVIDIA)
- Damage region detection with SIMD optimization (90%+ bandwidth savings)
- Adaptive FPS (5-60 FPS based on screen activity)
- Latency governor (interactive/balanced/quality modes)
- Periodic IDR keyframe generation for artifact clearing

**Input & Interaction**
- Complete keyboard and mouse support (200+ key mappings)
- Multi-monitor coordinate transformation
- Predictive cursor with physics-based latency compensation
- Touch input support (experimental)

**Clipboard**
- Bidirectional clipboard synchronization
- Text, image, and file transfer support
- Loop detection and prevention
- FUSE-based on-demand file transfer
- Format conversion (15+ clipboard formats)
- Rate limiting for Portal compatibility

**Deployment & Compatibility**
- Flatpak packaging with sandbox permissions
- systemd user and system service files
- RPM and DEB package specifications
- Automatic compositor detection (GNOME, KDE, wlroots, COSMIC)
- Portal capability probing
- Deployment context detection (Flatpak, systemd, native)

**Configuration & Management**
- Comprehensive TOML configuration with all options
- Environment variable support
- CLI diagnostic commands (--show-capabilities, --persistence-status, --diagnose)
- User-friendly error messages with troubleshooting hints
- TLS 1.3 with automatic or manual certificate management

### Tested Platforms

- ✅ Ubuntu 24.04 LTS (GNOME 46, Portal v5) - Full RDP functionality
- ✅ RHEL 9.7 (GNOME 40, Portal v4) - Video and input working (no clipboard)
- ⚠️ Pop!_OS 24.04 COSMIC - Limited support (Portal RemoteDesktop not implemented)

See `docs/DISTRO-TESTING-MATRIX.md` for complete compatibility matrix.

### Known Issues

**GNOME Session Persistence**
- GNOME portal backend rejects persistence for RemoteDesktop sessions (policy decision)
- Mutter Direct API strategy bypasses this limitation on GNOME 42+
- Impact: Permission dialog required on each server restart with Portal strategy

**COSMIC Desktop**
- Portal RemoteDesktop interface not implemented in COSMIC
- Waiting on Smithay PR #1388 (Ei protocol support)
- Impact: No input injection available on COSMIC in Flatpak

**Portal Clipboard (Ubuntu 24.04)**
- xdg-desktop-portal-gnome may crash on complex Excel paste operations
- Impact: Session becomes unusable after crash
- Workaround: Avoid pasting Excel with 15+ formats

### Dependencies

**Published Lamco Crates:**
- lamco-wayland 0.2.3
- lamco-rdp 0.5.0
- lamco-portal 0.3.0
- lamco-pipewire 0.1.4
- lamco-video 0.1.2
- lamco-rdp-input 0.1.1

**Bundled Crates:**
- lamco-clipboard-core 0.5.0 (local path dependency)
- lamco-rdp-clipboard 0.2.2 (local path dependency)

**Forked Dependencies:**
- IronRDP fork (github.com/lamco-admin/IronRDP)
  - Includes: MS-RDPEGFX support (PR #1057 pending upstream)
  - Clipboard file transfer methods (PRs #1063-1066 merged upstream)

### License

Business Source License 1.1 (BUSL-1.1)
- Free for non-profits and small businesses (<3 employees, <$1M revenue)
- Commercial license required for larger organizations ($49.99/year or $99 perpetual)
- Automatically converts to Apache License 2.0 on December 31, 2028

### Build Requirements

- Rust 1.77+
- PipeWire 0.3.77+
- XDG Desktop Portal
- OpenSSL (for TLS)
- Optional: libva 1.20+ (VA-API hardware encoding)
- Optional: NVIDIA driver + CUDA (NVENC hardware encoding)

### Runtime Requirements

- Linux with Wayland compositor (GNOME 42+, KDE 6+, wlroots-based)
- XDG Desktop Portal with ScreenCast and RemoteDesktop support
- PipeWire for video capture
- D-Bus session bus

---

## Versioning

lamco-rdp-server follows Semantic Versioning (semver):
- MAJOR version for incompatible API changes
- MINOR version for backwards-compatible functionality additions
- PATCH version for backwards-compatible bug fixes

**Current:** v1.4.4
**Previous:** v1.4.2, v1.4.1, v1.4.0, v1.3.1, v1.3.0, v1.2.2, v1.0.0, v0.9.0
