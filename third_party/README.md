# Patched third-party crates

## zbus 6.5.0 (`zbus/`)

The crate as published on crates.io (`cargo package` output), with one change:
`zbus-6.5.0-flatpak-proxy-compat.patch`, applied to the zbus-6.5.0 tag of
https://github.com/z-galaxy/zbus. Cargo.toml's `[patch.crates-io]` puts it in place of the
registry copy for every crate in the build that uses zbus (ashpd, secret-service, lamco-portal,
xdg-desktop-portal-generic and the server itself).

**Why:** A Flatpak reaches the session bus through the host's xdg-dbus-proxy. Releases before
0.1.6 drop a client that sends the handshake's BEGIN before the bus has answered every earlier
command, and one whose message serials arrive out of order
(https://github.com/flatpak/xdg-dbus-proxy/issues/21 and issues/46). zbus 5 worked around both in
a Flatpak; zbus 6.0 removed that (https://github.com/z-galaxy/zbus/issues/781) and sends the whole
handshake in one write. Hosts that ship such a proxy include Ubuntu 22.04 (0.1.3) and 24.04
(0.1.5), Debian 12 (0.1.4), RHEL 9 (0.1.3) and 10 (0.1.5), and RHEL 8, whose Flatpak bundles one.
Without the patch the Flatpak on those hosts has no portals, no Secret portal and no
notifications.

**What it changes:** Only inside a Flatpak (`FLATPAK_ID` set or `/.flatpak-info` present), the
client sends each handshake command alone and waits for its answer, then BEGIN and Hello, and
message creation and sending are serialized at the five call sites zbus 5 covered. Elsewhere
zbus behaves exactly as released.

**Tested:** A multi-threaded Tokio client (32 tasks of 200 calls) through xdg-dbus-proxy 0.1.2,
0.1.3, 0.1.4, 0.1.5 and 0.1.6, all connections and calls succeeding; the unpatched crate can't
connect through any release before 0.1.6.

**Rebased onto 6.5.0 (2026-11-22):** The patch applied without change. The stress client (connect,
fds both ways, 300 signals, properties, 24 concurrent connections, 2000 calls on one connection and
3200 calls into a service behind the proxy) passed through 0.1.2 to 0.1.6 as it did on 6.2.1, and
stock 6.5.0 still can't connect through 0.1.5. One case fails on both: 32 tasks sending
prebuilt messages with `Connection::send` at once through a proxy before 0.1.6, which drops the
connection on the first serial out of order. zbus 5's workaround didn't cover that either, and
nothing in the server sends that way.

**Updating zbus:** Rebase the patch onto the new tag, `cargo package -p zbus`, and replace
`zbus/` with the unpacked crate. Drop it once the oldest host we support ships xdg-dbus-proxy
0.1.6 or zbus offers the behaviour itself.
