# Gentoo

`lamco-rdp-server.ebuild` builds lamco-rdp-server from its release tarball. The
package isn't in the Gentoo repository or in GURU. Each release publishes an
overlay, `lamco-rdp-server-gentoo-overlay-VERSION.tar.gz`, on the GitHub
release and on lamco.ai. It holds this ebuild under its versioned name, its
`Manifest` for that release's tarball, the PAM file, `metadata.xml` and the
license text.

## Install

```
mkdir -p /var/db/repos/lamco
tar -xzf lamco-rdp-server-gentoo-overlay-VERSION.tar.gz -C /var/db/repos/lamco --strip-components=1

cat > /etc/portage/repos.conf/lamco.conf <<'CONF'
[lamco]
location = /var/db/repos/lamco
CONF

mkdir -p /etc/portage/package.license /etc/portage/package.accept_keywords
echo "net-misc/lamco-rdp-server BUSL-1.1" > /etc/portage/package.license/lamco-rdp-server
echo "net-misc/lamco-rdp-server ~amd64" > /etc/portage/package.accept_keywords/lamco-rdp-server

emerge --ask net-misc/lamco-rdp-server
```

Portage accepts `package.license` and `package.accept_keywords` as a file or as a
directory. The lines above are for directories; where yours is a single file,
append the line to it instead.

## USE flags

| Flag | Default | Effect |
|---|---|---|
| `gui` | on | The configuration GUI (needs a Vulkan loader) |
| `pam` | on | PAM sign-in, and the PAM service file |
| `vaapi` | on | VA-API hardware H.264 encoding |

## After installing

On a systemd profile, start the server with the desktop session:
`systemctl --user enable --now app-io.lamco.rdp-server.service`. The unit has no
OpenRC counterpart; there, start `lamco-rdp-server` from the desktop's own
autostart.

The build compiles about 940 vendored crates offline and needs Rust 1.95 or
newer and about 4 GB of memory at the link.

## What the overlay is made from

| Here | In the overlay |
|---|---|
| `lamco-rdp-server.ebuild` | `net-misc/lamco-rdp-server/lamco-rdp-server-VERSION.ebuild` |
| `lamco-rdp-server.pamd` | `net-misc/lamco-rdp-server/files/lamco-rdp-server.pamd` |
| `metadata.xml` | `net-misc/lamco-rdp-server/metadata.xml` |
| `LICENSE` at the repository root | `licenses/BUSL-1.1` |
| written at release | `net-misc/lamco-rdp-server/Manifest`, `metadata/layout.conf`, `profiles/repo_name` |
