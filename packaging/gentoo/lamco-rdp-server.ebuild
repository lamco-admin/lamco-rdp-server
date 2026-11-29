# Copyright 2026 Lamco Development LLC
# Distributed under the terms of the GNU General Public License v2

EAPI=8

RUST_MIN_VER="1.95.0"

inherit cargo desktop pam systemd xdg

DESCRIPTION="Native Wayland RDP server for GNOME, KDE, Sway and Hyprland (H.264, VA-API)"
HOMEPAGE="https://lamco.ai/ https://github.com/lamco-admin/lamco-rdp-server"
SRC_URI="https://github.com/lamco-admin/${PN}/releases/download/v${PV}/${P}.tar.xz"

# Business Source License 1.1 (source-available; converts to Apache-2.0 on the
# change date). The release tarball vendors every crate under vendor/ with a
# .cargo/config.toml, so the build is fully offline and CRATES is unused.
LICENSE="BUSL-1.1"
SLOT="0"
KEYWORDS="~amd64 ~arm64"
IUSE="+gui +nvenc +pam +vaapi +vulkan"

RDEPEND="
	dev-libs/libei
	media-video/pipewire
	sys-apps/dbus
	sys-apps/xdg-desktop-portal
	sys-fs/fuse:3
	x11-libs/libxkbcommon
	pam? ( sys-libs/pam )
	vaapi? ( media-libs/libva )
	gui? ( media-libs/vulkan-loader )
	vulkan? ( media-libs/vulkan-loader )
"
# libgbm is only linked against, and the linker drops it as unused.
DEPEND="${RDEPEND}
	media-libs/mesa
"
BDEPEND="
	llvm-core/clang
	dev-build/cmake
	dev-lang/nasm
	virtual/pkgconfig
"
# Software H.264 loads OpenH264 at run time.
PDEPEND="
	media-libs/openh264
"

src_unpack() {
	# The tarball already carries vendor/ and .cargo/config.toml, so use a plain
	# unpack rather than cargo_src_unpack (which is for CRATES-fetched builds).
	default
}

src_compile() {
	local features="h264,wayland,libei,wl-clipboard,portal-generic,opus-libopus,metrics-server"
	use gui && features+=",gui"
	use pam && features+=",pam-auth"
	use vaapi && features+=",vaapi"
	use nvenc && features+=",nvenc"
	use vulkan && features+=",vulkan-video"

	# rust-lld (Rust >= 1.93 default) can't link the bundled native C libraries
	# (aws-lc-sys, ring, opus); force the system cc linker. Thin LTO + 4 codegen
	# units keep peak memory near 4GB (fat LTO peaks 8-10GB over ~940 crates).
	# The release profile strips its binaries; Portage does that itself, and
	# splitdebug needs them unstripped.
	CARGO_HOME="${T}/cargo" \
	CARGO_PROFILE_RELEASE_STRIP=false \
	RUSTFLAGS="-C linker=cc ${RUSTFLAGS}" \
	CARGO_PROFILE_RELEASE_LTO=thin \
	CARGO_PROFILE_RELEASE_CODEGEN_UNITS=4 \
	cargo build --release --frozen --offline \
		--no-default-features --features "${features}" || die "cargo build failed"
}

src_install() {
	dobin target/release/lamco-rdp-server
	use gui && dobin target/release/lamco-rdp-server-gui

	# The service, and the socket for a server started when a client connects.
	# Neither is enabled here; a user enables one of them.
	systemd_douserunit packaging/systemd/app-io.lamco.rdp-server.service
	systemd_douserunit packaging/systemd/app-io.lamco.rdp-server.socket

	# auth_method = "pam" is the default; without a service file PAM applies
	# /etc/pam.d/other, which denies every login.
	use pam && newpamd "${FILESDIR}/${PN}.pamd" ${PN}

	insinto /usr/share/dbus-1/services
	doins packaging/dbus/io.lamco.RdpServer.service
	insinto /etc/dbus-1/system.d
	doins packaging/dbus/io.lamco.RdpServer.System.conf
	insinto /usr/share/polkit-1/actions
	doins packaging/polkit/io.lamco.RdpServer.policy

	domenu data/io.lamco.rdp-server.desktop
	insinto /usr/share/metainfo
	doins data/io.lamco.rdp-server.metainfo.xml

	doicon -s scalable data/icons/io.lamco.rdp-server.svg
	local s
	for s in 32 48 64 128 256; do
		newicon -s "${s}" "data/icons/io.lamco.rdp-server-${s}.png" io.lamco.rdp-server.png
	done
}
